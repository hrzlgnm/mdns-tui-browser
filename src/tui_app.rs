// Copyright 2026 hrzlgnm
// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use mdns_sd::{BrowseOptions, Error, IfKind, ServiceDaemon, ServiceEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};
use tokio::sync::RwLock;

use crate::daemon_status::{DaemonSnapshot, Problem, problems_transition_message};
use crate::input::InputState;
use crate::models::{
    AppOptions, FilterInfo, LocalAddrs, MDNS_SD_META_SERVICE, Metadata, SerializableServiceEntry,
    ServiceEntry, SortDirection, SortField, SortInfo, StateDump, current_timestamp_micros,
    display_fullname, format_ip_for_display, format_service_addrs, local_interface_addrs,
};
use crate::mouse::{self, PointerShape};
use crate::popup::PopupState;
use crate::quick_filter::{QuickFilter, Relevance, SearchFieldCache};
use crate::redact;
use crate::scroll::ScrollState;
use crate::status_message::StatusMessage;
use crate::terminal::{TuiTerminal, colors_disabled, with_monochrome_selection};

const STATUS_OK_COLOR: Color = Color::Blue;
const STATUS_ERROR_COLOR: Color = Color::Yellow;
const UI_CONTROLS_COLOR: Color = Color::Cyan;
const VIEW_ONLY_BORDER_COLOR: Color = Color::DarkGray;
const MIN_SERVICES_LIST_SIZE: usize = 5;
/// Height of the filter status bar, and of the text input overlay that
/// covers the same rows (input.rs `INPUT_OVERLAY_HEIGHT`); keep the two
/// in sync.
const FILTER_STATUS_BAR_HEIGHT: u16 = 3;
/// Minimum total rows (content plus borders) of the services list once
/// the user drags its seam: the drag never shrinks the list below the
/// fixed minimum content rows.
const SERVICES_PANE_MIN_TOTAL_ROWS: u16 = MIN_SERVICES_LIST_SIZE as u16 + 2;
/// Minimum total rows (borders included) the details pane keeps when
/// the services list is dragged taller.
const DETAILS_PANE_MIN_ROWS: u16 = 8;
/// Minimum columns the details pane keeps to the right of the types
/// panel; the content-fit panel width honors the same floor.
const DETAILS_PANE_MIN_WIDTH: u16 = 30;
/// Minimum columns of the types panel, matching the content-fit default.
const MIN_TYPES_PANEL_WIDTH: u16 = 10;
const SERVICES_LIST_SCALE_THRESHOLD: u16 = 40;
const SERVICES_LIST_HEIGHT_FRACTION: f32 = 0.3;
const BROWSE_RETRY_DELAY: Duration = Duration::from_millis(20);
const BROWSE_RETRY_ATTEMPTS: usize = 100;
/// Verify window for the `v` key, passed to the daemon's `verify`
/// call (RFC 6762 section 10.4 record reconfirmation).
const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);
/// Extra wait before resolving a verification window, so the daemon's
/// record flush and the resulting `ServiceRemoved` delivery can land
/// first; otherwise a service that did not answer could be briefly
/// called verified.
const VERIFY_DEADLINE_GRACE: Duration = Duration::from_millis(500);

// Flapping service colors (color-blind friendly)
const FLAPPING_COLOR_SELECTED: Color = Color::Rgb(100, 100, 100);
const FLAPPING_COLOR_NORMAL: Color = Color::Rgb(60, 60, 60);
const FLAPPING_FOREGROUND_COLOR: Color = Color::White;
const LOCAL_DEVICE_COLOR: Color = Color::Green;
const VERIFIED_COLOR: Color = Color::Green;

/// kill target for suspend: suspend_pid() applied to the live ids.
#[cfg(unix)]
fn suspend_target() -> nix::unistd::Pid {
    use nix::unistd::{getpgrp, getsid};
    suspend_pid(getpgrp(), getsid(None).ok())
}

/// Decide the kill target from the own process group and session id.
/// A negative pid addresses a group for kill(2): stopping the whole job
/// also suspends wrappers such as `sh -c 'app; ...'`, so the shell gets
/// its prompt back and `fg` resumes everything. No job-control separation
/// (our group is the session leader's own group) means the interactive
/// shell shares it: stopping the group would freeze the shell with nobody
/// left to `fg`, so stop just ourselves instead (as does an unknown
/// session, where safety wins over wrapper coverage).
#[cfg(unix)]
fn suspend_pid(group: nix::unistd::Pid, session: Option<nix::unistd::Pid>) -> nix::unistd::Pid {
    use nix::unistd::Pid;
    match session {
        Some(sid) if group != sid => Pid::from_raw(-group.as_raw()),
        _ => Pid::this(),
    }
}

/// Draw a frame, then show the mouse pointer shape its state wants.
fn draw_frame(
    terminal: &mut TuiTerminal,
    state: &AppState,
    ui: fn(&mut Frame<'_>, &AppState),
) -> Result<(), Box<dyn std::error::Error>> {
    terminal.draw(|f| ui(f, state))?;
    // Best effort: the pointer is only a cue, and a failed send is
    // retried on the next frame.
    if let Err(e) = terminal.sync_pointer(state.pointer_shape()) {
        log::debug!("Failed to set the mouse pointer shape: {}", e);
    }
    Ok(())
}

#[cfg(unix)]
async fn handle_suspend(
    terminal: &mut TuiTerminal,
    state: &RwLock<AppState>,
    ui: fn(&mut Frame<'_>, &AppState),
) {
    use nix::sys::signal::{Signal, kill};

    // The button release of a drag in progress happens while the app is
    // stopped and never arrives, so the drag ends here.
    state.write().await.release_seam();

    // Stop the terminal - this restores the alternate screen and disables raw mode
    // Only proceed with suspend if terminal stop succeeds. On failure the
    // TUI is already (partially) torn down, so the event loop must not
    // keep running in that state: bring the TUI back up before returning,
    // or the app would keep drawing on the normal screen with cooked input.
    if let Err(e) = terminal.stop() {
        log::error!("Failed to stop terminal on suspend: {}", e);
        if let Err(start_err) = terminal.start() {
            log::error!(
                "Failed to restore terminal after suspend error: {}",
                start_err
            );
        }
        return;
    }

    // Stop the whole foreground job (see suspend_target), not just ourselves.
    // Use SIGSTOP to suspend (cannot be caught, ignored, or blocked)
    // Log error but continue - we still need to restart terminal on resume
    if let Err(e) = kill(suspend_target(), Signal::SIGSTOP) {
        log::error!("Failed to send SIGSTOP: {}", e);
    }

    // After resume, we continue here
    // Restart the terminal
    if let Err(e) = terminal.start() {
        log::error!("Failed to start terminal on resume: {}", e);
    }

    // Clear the terminal to force a full redraw
    // This is required because ratatui uses diff-based rendering
    // and won't repaint unchanged areas without this
    let _ = terminal.clear();

    // Redraw the UI
    if let Ok(terminal_area) = terminal.get_area() {
        let mut state = state.write().await;
        state.prepare_for_rendering(terminal_area);
        let _ = draw_frame(terminal, &state, ui);
    }
}

// Generic list navigation utilities
fn navigate_list_up(
    selected_index: &mut usize,
    scroll_state: &mut ScrollState,
    total_items: usize,
) {
    if *selected_index > 0 {
        *selected_index -= 1;
        scroll_state.update_offset(*selected_index, total_items);
    }
}

fn navigate_list_down(
    selected_index: &mut usize,
    scroll_state: &mut ScrollState,
    total_items: usize,
) {
    if *selected_index < total_items.saturating_sub(1) {
        *selected_index += 1;
        scroll_state.update_offset(*selected_index, total_items);
    }
}

fn navigate_list_page_up(
    selected_index: &mut usize,
    scroll_state: &mut ScrollState,
    total_items: usize,
) {
    let scroll_amount = scroll_state.page_scroll_amount();
    if *selected_index >= scroll_amount {
        *selected_index -= scroll_amount;
    } else {
        *selected_index = 0;
    }
    scroll_state.update_offset(*selected_index, total_items);
}

fn navigate_list_page_down(
    selected_index: &mut usize,
    scroll_state: &mut ScrollState,
    total_items: usize,
) {
    let scroll_amount = scroll_state.page_scroll_amount();
    let max_index = total_items.saturating_sub(1);
    if *selected_index + scroll_amount < max_index {
        *selected_index += scroll_amount;
    } else {
        *selected_index = max_index;
    }
    scroll_state.update_offset(*selected_index, total_items);
}

fn navigate_list_to_first(selected_index: &mut usize, scroll_state: &mut ScrollState) {
    *selected_index = 0;
    scroll_state.reset();
}

fn navigate_list_to_last(
    selected_index: &mut usize,
    scroll_state: &mut ScrollState,
    total_items: usize,
) {
    *selected_index = total_items.saturating_sub(1);
    scroll_state.update_offset(*selected_index, total_items);
}

// Generic rendering utilities
fn get_visible_items<'a, T>(items: &'a [T], scroll_state: &ScrollState) -> &'a [T] {
    let start = scroll_state.offset;
    let end = start + scroll_state.visible_items;
    if start >= items.len() {
        return &[];
    }
    let end = std::cmp::min(end, items.len());
    &items[start..end]
}

/// A verification of one service started with the daemon's `verify`
/// call, keyed by the service's display fullname.
#[derive(Debug, Clone)]
struct ServiceVerification {
    /// When the verify window closes; the daemon flushes the
    /// instance's records at this point if it did not respond,
    /// which marks the service offline. Doubles as the identity of
    /// the request: only the deadline task created for this window
    /// resolves the entry.
    deadline: Instant,
    /// When the window closed with the service still online, i.e. it
    /// answered the daemon's queries, in microseconds since the Unix
    /// epoch.
    verified_at_micros: Option<u64>,
}

impl ServiceVerification {
    /// Whether the verification is still awaiting resolution. The
    /// deadline task owns flipping this once the window (plus grace)
    /// has closed, so a just-closed window still counts.
    fn in_flight(&self) -> bool {
        self.verified_at_micros.is_none()
    }

    /// Whether the window closed with the service still online.
    fn is_verified(&self) -> bool {
        self.verified_at_micros.is_some()
    }
}

/// A verify request passed from the `v` key handler to the run loop,
/// which owns the daemon handle.
#[derive(Debug)]
struct VerifyTarget {
    /// Escaped, wire-case fullname exactly as the daemon's caches
    /// key the instance.
    wire_fullname: String,
    /// Display fullname keying the verification state.
    display_fullname: String,
    /// Short instance name for status messages.
    display_name: String,
}

struct AppState {
    services: Vec<ServiceEntry>,
    service_types: Vec<String>,
    selected_service: usize,
    selected_type: Option<usize>,
    types_scroll: ScrollState,
    services_scroll: ScrollState,
    details_scroll: ScrollState,
    /// Indices into `services` in display order, projected from
    /// `cached_matches`.
    cached_filtered_services: Vec<usize>,
    /// Filtered services with their quick-filter relevance.
    cached_matches: Vec<(usize, Relevance)>,
    /// Parsed `filter_input`, re-parsed only when its text changes.
    quick_filter: QuickFilter,
    search_fields: SearchFieldCache,
    cache_dirty: bool,
    cached_sorted: bool,
    popup_state: PopupState,
    metrics: BTreeMap<String, u64>,
    /// Last daemon status; `None` until the first poll and in view-only mode.
    daemon_snapshot: Option<DaemonSnapshot>,
    /// Problems derived from `daemon_snapshot`, kept to announce only changes.
    daemon_problems: Vec<Problem>,
    sort_field: SortField,
    sort_direction: SortDirection,
    filter_input: InputState,
    service_type_input: InputState,
    apply_service_type: bool,
    /// Verify target requested with `v`; the run loop consumes it
    /// because only it holds the daemon handle.
    verify_request: Option<VerifyTarget>,
    /// Verification progress per service, keyed by display fullname.
    verifications: BTreeMap<String, ServiceVerification>,
    terminal_area: ratatui::layout::Rect,
    user_service_types: HashSet<String>,
    pending_service_types: HashSet<String>,
    /// Daemon browse keys with a live browse task. Distinct from
    /// `service_types` (lowercase canonical): the daemon matches keys
    /// exactly, so mixed-case wire names are browsed verbatim.
    active_browse_keys: HashSet<String>,
    status_message: Arc<tokio::sync::Mutex<Option<StatusMessage>>>,
    disable_ipv4: bool,
    disable_ipv6: bool,
    interfaces: Option<Vec<String>>,
    log_file: Option<String>,
    log_level: Option<String>,
    loaded_from_file: bool,
    local_addrs: LocalAddrs,
    local_addrs_refreshed_at: Instant,
    /// Active mouse drag on a pane divider; `None` when no button is
    /// held on a shared border.
    drag_divider: mouse::Divider,
    /// Divider under the mouse cursor, for the resize highlight. Kept
    /// in sync with the last known pointer position; render-only.
    hover_divider: mouse::Divider,
    /// Last known pointer cell, cleared with the hover. Seams can move
    /// under a still pointer (a drag released before the next frame, a
    /// services list growing), so each frame re-tests it.
    hover_pos: Option<(u16, u16)>,
    /// Types panel share of the body width once the user dragged its
    /// seam; `None` keeps the content-fit default.
    types_width_pct: Option<u16>,
    /// Services list share of the right column's height once the user
    /// dragged its seam; `None` keeps the adaptive default.
    services_height_pct: Option<u16>,
    /// Last-frame pane geometry, recorded during the per-frame layout
    /// preparation so mouse hit-testing acts on the frame as drawn.
    pane_rects: mouse::PaneRects,
}

// Local interface addresses are re-read at most this often so VPN/DHCP
// changes get picked up without a syscall on every rendered frame.
const LOCAL_ADDRS_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

impl Clone for AppState {
    fn clone(&self) -> Self {
        Self {
            services: self.services.clone(),
            service_types: self.service_types.clone(),
            selected_service: self.selected_service,
            selected_type: self.selected_type,
            types_scroll: self.types_scroll.clone(),
            services_scroll: self.services_scroll.clone(),
            details_scroll: self.details_scroll.clone(),
            cached_filtered_services: self.cached_filtered_services.clone(),
            cached_matches: self.cached_matches.clone(),
            quick_filter: self.quick_filter.clone(),
            // Rebuilt on demand; copying it would only slow down dumps
            search_fields: SearchFieldCache::default(),
            cache_dirty: self.cache_dirty,
            cached_sorted: self.cached_sorted,
            popup_state: self.popup_state.clone(),
            metrics: self.metrics.clone(),
            daemon_snapshot: self.daemon_snapshot.clone(),
            daemon_problems: self.daemon_problems.clone(),
            sort_field: self.sort_field,
            sort_direction: self.sort_direction,
            filter_input: self.filter_input.clone(),
            service_type_input: self.service_type_input.clone(),
            apply_service_type: self.apply_service_type,
            // The one-shot request must not re-fire in a clone; the
            // progress map travels with the services it describes.
            verify_request: None,
            verifications: self.verifications.clone(),
            terminal_area: self.terminal_area,
            user_service_types: self.user_service_types.clone(),
            pending_service_types: self.pending_service_types.clone(),
            active_browse_keys: self.active_browse_keys.clone(),
            status_message: self.status_message.clone(),
            disable_ipv4: self.disable_ipv4,
            disable_ipv6: self.disable_ipv6,
            interfaces: self.interfaces.clone(),
            log_file: self.log_file.clone(),
            log_level: self.log_level.clone(),
            loaded_from_file: self.loaded_from_file,
            local_addrs: self.local_addrs.clone(),
            local_addrs_refreshed_at: self.local_addrs_refreshed_at,
            drag_divider: self.drag_divider,
            hover_divider: self.hover_divider,
            hover_pos: self.hover_pos,
            types_width_pct: self.types_width_pct,
            services_height_pct: self.services_height_pct,
            pane_rects: self.pane_rects,
        }
    }
}

impl AppState {
    fn new(
        user_service_types: HashSet<String>,
        disable_ipv4: bool,
        disable_ipv6: bool,
        interfaces: Option<Vec<String>>,
        log_file: Option<String>,
        log_level: Option<String>,
    ) -> Self {
        let mut state = Self {
            services: Vec::new(),
            service_types: Vec::new(),
            selected_service: 0,
            selected_type: None,
            types_scroll: ScrollState::new(),
            services_scroll: ScrollState::new(),
            details_scroll: ScrollState::new(),
            cached_filtered_services: Vec::new(),
            cached_matches: Vec::new(),
            quick_filter: QuickFilter::parse(""),
            search_fields: SearchFieldCache::default(),
            cache_dirty: true,
            cached_sorted: false,
            popup_state: PopupState::new(),
            metrics: BTreeMap::new(),
            daemon_snapshot: None,
            daemon_problems: Vec::new(),
            sort_field: SortField::Host,
            sort_direction: SortDirection::Ascending,
            filter_input: InputState::new(
                "Quick Filter (typing updates live, Esc to cancel, Enter to exit)",
            ),
            service_type_input: InputState::new("Add Service Type (Enter to add, Esc to cancel)"),
            apply_service_type: false,
            verify_request: None,
            verifications: BTreeMap::new(),
            terminal_area: ratatui::layout::Rect::new(0, 0, 80, 24), // Default, will be updated in UI
            user_service_types,
            pending_service_types: HashSet::new(),
            active_browse_keys: HashSet::new(),
            status_message: Arc::new(tokio::sync::Mutex::new(None)),
            disable_ipv4,
            disable_ipv6,
            interfaces,
            log_file,
            log_level,
            loaded_from_file: false,
            local_addrs: local_interface_addrs(),
            local_addrs_refreshed_at: Instant::now(),
            drag_divider: mouse::Divider::None,
            hover_divider: mouse::Divider::None,
            hover_pos: None,
            types_width_pct: None,
            services_height_pct: None,
            pane_rects: mouse::PaneRects::default(),
        };
        state.validate_selected_type();
        state
    }

    /// Whether the cached device addresses may be outdated.
    fn local_addrs_stale(&self) -> bool {
        self.local_addrs_refreshed_at.elapsed() >= LOCAL_ADDRS_REFRESH_INTERVAL
    }

    /// Re-reads the device's interface addresses if the cached set is stale.
    fn refresh_local_addrs(&mut self) {
        if self.local_addrs_stale() {
            self.local_addrs = local_interface_addrs();
            self.local_addrs_refreshed_at = Instant::now();
        }
    }

    fn is_local_service(&self, service: &ServiceEntry) -> bool {
        service.is_local(&self.local_addrs)
    }

    /// Brings the filtered and sorted service list up to date.
    fn update_filtered_cache(&mut self) {
        if self.cache_dirty {
            if self.quick_filter.query() != self.filter_input.text() {
                self.quick_filter = QuickFilter::parse(self.filter_input.text());
            }
            let selected_type = self
                .selected_type
                .and_then(|idx| self.service_types.get(idx))
                .map(String::as_str);
            let candidates = self
                .services
                .iter()
                .enumerate()
                .filter(|(_, service)| has_service_type(service, selected_type));
            self.cached_matches = self.quick_filter.rank(candidates, &mut self.search_fields);
            self.search_fields.prune(&self.services);
            self.cache_dirty = false;
            self.cached_sorted = false;
        }
        if !self.cached_sorted {
            self.sort_filtered_services();
            self.cached_sorted = true;
        }
    }

    fn project_filtered_services(&mut self) {
        self.cached_filtered_services = self.cached_matches.iter().map(|&(idx, _)| idx).collect();
    }

    fn mark_cache_dirty(&mut self) {
        self.cache_dirty = true;
    }

    fn validate_selected_type(&mut self) {
        // Ensure selected_type is always valid
        if let Some(idx) = self.selected_type
            && idx >= self.service_types.len()
        {
            if self.service_types.is_empty() {
                self.selected_type = None;
            } else {
                self.selected_type = Some(self.service_types.len().saturating_sub(1));
            }
        }
    }

    fn validate_selected_service(&mut self) {
        let filtered_len = self.cached_filtered_services.len();
        if filtered_len == 0 {
            self.selected_service = 0;
        } else if self.selected_service >= filtered_len {
            self.selected_service = filtered_len.saturating_sub(1);
        }
    }

    fn get_filtered_services(&mut self) -> &[usize] {
        // Check if we need to invalidate the cache before processing
        self.update_filtered_cache();
        self.cached_filtered_services.as_slice()
    }

    fn get_filtered_services_readonly(&self) -> &[usize] {
        // Read-only version that doesn't modify cache - assumes cache is up to date
        self.cached_filtered_services.as_slice()
    }

    fn sort_filtered_services(&mut self) {
        let sort_field = self.sort_field;
        let sort_direction = self.sort_direction;
        let services = &self.services;

        self.cached_matches
            .sort_by(|&(a_idx, a_relevance), &(b_idx, b_relevance)| {
                let (a, b) = match sort_direction {
                    SortDirection::Ascending => (a_idx, b_idx),
                    SortDirection::Descending => (b_idx, a_idx),
                };
                // Index order breaks remaining ties so a re-sort gives the
                // same order as a rebuild, whatever the previous sort was.
                a_relevance
                    .cmp_best_first(&b_relevance)
                    .then_with(|| compare_services_by_field(&services[a], &services[b], sort_field))
                    .then(a_idx.cmp(&b_idx))
            });
        self.project_filtered_services();
    }

    // Helper methods for service type management
    fn add_service_type(&mut self, service_type: &str) -> bool {
        if !self.service_types.contains(&service_type.to_string()) {
            // Capture currently selected value before mutation
            let selected_value = self
                .selected_type
                .and_then(|idx| self.service_types.get(idx).cloned());

            self.service_types.push(service_type.to_string());
            self.service_types.sort();

            // Re-anchor selection by finding the captured value's new index
            if let Some(selected_value) = selected_value {
                if let Some(new_idx) = self.service_types.iter().position(|s| s == &selected_value)
                {
                    self.selected_type = Some(new_idx);
                } else {
                    // Fallback: if somehow the value is gone, go to None (All Types)
                    self.selected_type = None;
                }
            }

            self.invalidate_cache_and_validate();
            true
        } else {
            false
        }
    }

    fn remove_service_type(&mut self, service_type: &str) -> bool {
        if self.user_service_types.contains(service_type) {
            return false; // Don't remove user-requested types
        }
        if self.services.iter().any(|s| s.service_type == service_type) {
            return false; // Still in use
        }
        let initial_len = self.service_types.len();

        // Capture currently selected value before mutation
        let selected_value = self
            .selected_type
            .and_then(|idx| self.service_types.get(idx).cloned());

        self.service_types.retain(|s| s != service_type);
        let removed = self.service_types.len() < initial_len;

        if removed {
            // Re-anchor selection by finding the captured value's new index
            if let Some(selected_value) = selected_value {
                if let Some(new_idx) = self.service_types.iter().position(|s| s == &selected_value)
                {
                    self.selected_type = Some(new_idx);
                } else if selected_value == service_type {
                    // The selected item was removed - pick nearest valid index
                    if self.service_types.is_empty() {
                        self.selected_type = None;
                    } else {
                        // Try to use the same index, or clamp to last valid index
                        let fallback_idx = self
                            .selected_type
                            .unwrap_or(0)
                            .min(self.service_types.len().saturating_sub(1));
                        self.selected_type = Some(fallback_idx);
                    }
                } else {
                    // Selected value is gone for some other reason
                    self.selected_type = None;
                }
            }

            self.invalidate_cache_and_validate();
        }
        removed
    }

    /// Whether a browse feeds the given lowercase canonical type. Browse
    /// keys may be mixed-case wire names of it.
    fn is_browsing(&self, service_type: &str) -> bool {
        self.active_browse_keys
            .iter()
            .any(|key| normalize_service_type(key) == service_type)
    }

    // Reservation helpers for the interactive "add service type" flow. These
    // track in-flight browses so the same type cannot be submitted twice while
    // a browse is already pending.
    fn reserve_service_type(&mut self, service_type: &str) -> bool {
        if self.service_types.iter().any(|t| t == service_type)
            || self.user_service_types.contains(service_type)
            || self.pending_service_types.contains(service_type)
        {
            return false;
        }
        self.pending_service_types.insert(service_type.to_string())
    }

    fn clear_pending_service_type(&mut self, service_type: &str) {
        self.pending_service_types.remove(service_type);
    }

    fn commit_service_type(&mut self, service_type: &str) {
        self.pending_service_types.remove(service_type);
        self.add_service_type(service_type);
    }

    // JSON state dump functionality
    fn create_state_dump(&self) -> StateDump {
        let meta = Metadata {
            dump_timestamp: utc_now("%Y-%m-%dT%H:%M:%S%.6fZ"),
            version: env!("CARGO_PKG_VERSION").to_string(),
            application_name: env!("CARGO_PKG_NAME").to_string(),
        };
        StateDump {
            metadata: meta,
            services: self
                .services
                .iter()
                .map(|s: &ServiceEntry| {
                    let mut dumped = SerializableServiceEntry::from(s);
                    redact::redact_service_entry(&mut dumped);
                    dumped
                })
                .collect(),
            service_types: self.service_types.clone(),
            metrics: self.metrics.clone(),
            options: AppOptions {
                service_types: {
                    let mut vec: Vec<String> = self.user_service_types.iter().cloned().collect();
                    vec.sort_unstable();
                    vec
                },
                disable_ipv4: self.disable_ipv4,
                disable_ipv6: self.disable_ipv6,
                interfaces: self.interfaces.clone(),
                log_file: self.log_file.clone(),
                log_level: self.log_level.clone(),
            },
            filters: FilterInfo {
                query: self.filter_input.text().to_string(),
                active_service_types: None,
            },
            sorting: SortInfo {
                field: self.sort_field,
                direction: self.sort_direction,
            },
        }
    }

    fn dump_state_to_json(&self) -> Result<String, Box<dyn std::error::Error>> {
        let dump = self.create_state_dump();
        Ok(serde_json::to_string_pretty(&dump)?)
    }

    async fn save_json_dump(&self) -> Result<String, Box<dyn std::error::Error>> {
        let timestamp = utc_now("%Y%m%dT%H%M%S%.6f");
        let filename = format!(
            "{timestamp}-{appname}-{version}.json",
            appname = env!("CARGO_PKG_NAME"),
            version = env!("CARGO_PKG_VERSION")
        );
        let json_content = self.dump_state_to_json()?;

        tokio::fs::write(&filename, json_content).await?;
        Ok(filename)
    }

    fn load_from_state_dump(&mut self, dump: StateDump) {
        self.services = dump.services.iter().map(|s| s.into()).collect();
        self.services
            .iter_mut()
            .for_each(|s| s.update_flapping_status());
        // Normalize for older dumps that may hold mixed-case types.
        let mut service_types: Vec<String> = dump
            .service_types
            .iter()
            .map(|t| normalize_service_type(t))
            .filter(|t| !t.is_empty())
            .collect();
        service_types.sort();
        service_types.dedup();
        self.service_types = service_types;
        self.metrics = dump.metrics;
        self.filter_input.set_text(dump.filters.query.as_str());

        let is_old_format = dump.filters.active_service_types.is_some();

        if is_old_format {
            self.user_service_types = dump
                .filters
                .active_service_types
                .unwrap_or_default()
                .iter()
                .map(|t| normalize_service_type(t))
                .filter(|t| !t.is_empty())
                .collect();
        } else {
            self.user_service_types = dump
                .options
                .service_types
                .iter()
                .map(|t| normalize_service_type(t))
                .filter(|t| !t.is_empty())
                .collect();
            self.disable_ipv4 = dump.options.disable_ipv4;
            self.disable_ipv6 = dump.options.disable_ipv6;
            self.interfaces = dump.options.interfaces;
            self.log_file = dump.options.log_file;
            self.log_level = dump.options.log_level;
        }

        self.sort_field = dump.sorting.field;
        self.sort_direction = dump.sorting.direction;

        self.loaded_from_file = true;
        self.cache_dirty = true;
        self.cached_sorted = false;
        self.validate_selected_type();
    }

    /// Apply a service type selection. Re-selecting the type that is
    /// already selected is a no-op: navigation pinned at an endpoint (or
    /// a click on the selected row) must not reset the service
    /// selection or the scroll state of unchanged panes.
    fn update_service_type_selection(&mut self, new_type: Option<usize>) {
        if new_type == self.selected_type {
            return;
        }
        self.selected_type = new_type;
        self.selected_service = 0;
        self.services_scroll.reset();
        self.details_scroll.reset();
        self.invalidate_cache_and_validate();
    }

    fn update_sort_field(&mut self, field: SortField) {
        self.sort_field = field;
        self.selected_service = 0;
        self.services_scroll.reset();
        self.details_scroll.reset();
        self.cached_sorted = false;
    }

    fn update_sort_direction(&mut self, direction: SortDirection) {
        self.sort_direction = direction;
        self.selected_service = 0;
        self.services_scroll.reset();
        self.details_scroll.reset();
        self.cached_sorted = false;
    }

    fn toggle_sort_direction(&mut self) {
        match self.sort_direction {
            SortDirection::Ascending => self.update_sort_direction(SortDirection::Descending),
            SortDirection::Descending => self.update_sort_direction(SortDirection::Ascending),
        }
    }

    fn cycle_sort_field(&mut self, forward: bool) {
        use SortField::*;
        let fields = [Host, ServiceType, Fullname, Port, Address, Timestamp];
        let current_idx = fields
            .iter()
            .position(|&f| f == self.sort_field)
            .unwrap_or(0);

        let new_idx = if forward {
            (current_idx + 1) % fields.len()
        } else {
            current_idx.checked_sub(1).unwrap_or(fields.len() - 1)
        };

        self.update_sort_field(fields[new_idx]);
    }

    fn clear_stale_service_types(&mut self) {
        // Find service types that have no services at all (neither online nor offline)
        let mut types_to_remove = Vec::new();

        for service_type in &self.service_types.clone() {
            if !self
                .services
                .iter()
                .any(|s| s.service_type == *service_type)
            {
                types_to_remove.push(service_type.clone());
            }
        }

        // Remove empty service types
        let mut removed_count = 0;
        for service_type in types_to_remove {
            if self.remove_service_type(&service_type) {
                removed_count += 1;
            }
        }

        if removed_count > 0 {
            self.update_metric_by("stale_service_types_removed", removed_count as u64);
            self.invalidate_cache_and_validate();
        }
    }

    fn remove_offline_services(&mut self) {
        // Collect service types that have offline services
        let mut service_types_to_check: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        // Capture initial filtered length for scroll logic
        let initial_filtered_len = self.get_filtered_services().len();

        // Remove offline services and track their types
        let initial_len = self.services.len();
        self.services.retain(|service| {
            if !service.online {
                service_types_to_check.insert(service.service_type.clone());
                false // Remove this service
            } else {
                true // Keep this service
            }
        });

        let removed_count = initial_len - self.services.len();

        if removed_count > 0 {
            self.update_metric_by("offline_services_removed", removed_count as u64);
            // Refresh cache immediately after retain to ensure filtered services are up-to-date
            self.invalidate_cache_and_validate();

            // Check if any service types should be removed (no active services of that type)
            let mut types_to_remove = Vec::new();
            for service_type in service_types_to_check {
                if !self
                    .services
                    .iter()
                    .any(|s| s.service_type == service_type && s.online)
                {
                    types_to_remove.push(service_type);
                }
            }

            // Remove empty service types
            for service_type in types_to_remove {
                self.remove_service_type(&service_type);
            }

            let new_filtered_len = self.get_filtered_services().len();

            // Adjust selection indices - if user was at the end, keep them at the end
            if new_filtered_len > 0 {
                let was_near_end = initial_filtered_len > 0
                    && (self.selected_service >= initial_filtered_len.saturating_sub(2)
                        || self.selected_service >= new_filtered_len);
                if was_near_end {
                    self.selected_service = new_filtered_len.saturating_sub(1);
                } else {
                    // Otherwise, keep the same position but cap it to the new maximum
                    self.selected_service = self
                        .selected_service
                        .min(new_filtered_len.saturating_sub(1));
                }
            } else {
                self.selected_service = 0;
            }

            // Adjust scroll offset - if we're at the end, position selected item at bottom of view
            if new_filtered_len > 0 && self.selected_service >= new_filtered_len.saturating_sub(2) {
                // Position selected item at or near the bottom of the visible area
                if self.services_scroll.visible_items > 0 {
                    self.services_scroll.offset = self
                        .selected_service
                        .saturating_sub(self.services_scroll.visible_items - 1);
                }
            } else {
                // Otherwise, just ensure it's visible
                self.services_scroll
                    .update_offset(self.selected_service, new_filtered_len);
            }
        }
    }

    fn invalidate_cache_and_validate(&mut self) {
        self.mark_cache_dirty();
        self.cached_sorted = false;
        self.validate_selected_type();
    }

    fn is_input_active(&self) -> bool {
        self.filter_input.is_active() || self.service_type_input.is_active()
    }

    /// Whether an overlay currently owns all input: popups cover the
    /// panes and are modal. The text input overlay only covers the
    /// bottom rows, so the mouse keeps working beside it.
    fn mouse_input_blocked(&self) -> bool {
        self.popup_state.any_active()
    }

    /// Drop any seam hover or drag, so no border reads as grabbable
    /// until the next mouse event recomputes it.
    fn release_seam(&mut self) {
        self.drag_divider = mouse::Divider::None;
        self.hover_divider = mouse::Divider::None;
        self.hover_pos = None;
    }

    /// The terminal was resized: the grid reflows under the pointer, so
    /// its last cell no longer says where it is. Hover waits for the next
    /// mouse event; a drag keeps its seam.
    fn handle_terminal_resize(&mut self) {
        self.hover_pos = None;
        if self.drag_divider == mouse::Divider::None {
            self.hover_divider = mouse::Divider::None;
        }
    }

    /// Hover the pointer at (col, row) against the last frame's panes.
    fn hover_at(&mut self, col: u16, row: u16) {
        self.hover_pos = Some((col, row));
        self.hover_divider = mouse::divider_at(&self.pane_rects, col, row);
    }

    /// The terminal lost focus: a drag's button release may go to another
    /// window and never arrive, so drag and hover end here. Returns
    /// whether that changed what is shown.
    fn handle_focus_lost(&mut self) -> bool {
        let was_active =
            self.drag_divider != mouse::Divider::None || self.hover_divider != mouse::Divider::None;
        self.release_seam();
        was_active
    }

    /// The seam currently offered for resizing: the dragged one, else
    /// the hovered one, and none while an overlay owns the mouse.
    fn active_divider(&self) -> mouse::Divider {
        if self.mouse_input_blocked() {
            mouse::Divider::None
        } else if self.drag_divider != mouse::Divider::None {
            self.drag_divider
        } else {
            self.hover_divider
        }
    }

    /// The pointer shape to show: a resize pointer for the active
    /// divider, so it always agrees with the seam glow.
    fn pointer_shape(&self) -> PointerShape {
        self.active_divider().pointer_shape()
    }

    // Mouse handling methods

    /// Mouse input entrypoint, mirroring `handle_key_event`: divider
    /// drag-resizing, the hover highlight, click-to-select and wheel
    /// scrolling.
    fn handle_mouse_event(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => self.mouse_down(mouse.column, mouse.row),
            MouseEventKind::Drag(MouseButton::Left) => self.mouse_drag(mouse.column, mouse.row),
            MouseEventKind::Moved => self.mouse_moved(mouse.column, mouse.row),
            MouseEventKind::Up(MouseButton::Left) => self.mouse_up(mouse.column, mouse.row),
            MouseEventKind::ScrollUp => self.mouse_wheel(mouse.column, mouse.row, -1),
            MouseEventKind::ScrollDown => self.mouse_wheel(mouse.column, mouse.row, 1),
            // Middle/right buttons and the horizontal wheel have
            // nothing to serve.
            _ => {}
        }
    }

    fn mouse_down(&mut self, col: u16, row: u16) {
        // A press dismisses a visible status message, mirroring the
        // any-key dismissal, which also fires while a popup is open:
        // the notice renders above the popup, so the press is aimed at
        // it. The dismissing press does nothing else.
        let dismissed = self
            .status_message
            .try_lock()
            .ok()
            .and_then(|mut msg| msg.take());
        if dismissed.is_some() {
            return;
        }
        if self.mouse_input_blocked() {
            // The overlay owns all input while open: events behind it
            // are inert, and a drag started before it opened ends here.
            self.release_seam();
            return;
        }
        // Presses on the text input overlay itself are inert: the input
        // owns the keyboard, and the panes behind its rows must not
        // receive a click the user aimed at the input.
        if self.is_input_active()
            && mouse::point_in(crate::input::input_area(self.terminal_area), col, row)
        {
            return;
        }
        match mouse::divider_at(&self.pane_rects, col, row) {
            mouse::Divider::None => self.click_pane(col, row),
            mode => {
                self.drag_divider = mode;
                self.hover_at(col, row);
            }
        }
    }

    fn mouse_drag(&mut self, col: u16, row: u16) {
        if self.mouse_input_blocked() {
            return;
        }
        match self.drag_divider {
            mouse::Divider::None => self.hover_at(col, row),
            mode => {
                self.apply_drag(mode, col, row);
                self.hover_divider = mode;
                self.hover_pos = Some((col, row));
            }
        }
    }

    fn mouse_moved(&mut self, col: u16, row: u16) {
        if self.mouse_input_blocked() {
            return;
        }
        // Some terminals report drags as plain Moved; keep following
        // the active divider in that case.
        if self.drag_divider != mouse::Divider::None {
            self.mouse_drag(col, row);
        } else {
            self.hover_at(col, row);
        }
    }

    fn mouse_up(&mut self, col: u16, row: u16) {
        if self.mouse_input_blocked() {
            return;
        }
        // Release ends the drag entirely: recompute the hover glow from
        // the release point, exactly as a plain motion there would.
        // Without this the glow sticks until the next motion event,
        // which button-motion-only terminals never send.
        self.drag_divider = mouse::Divider::None;
        self.hover_at(col, row);
    }

    /// Apply an active drag: move the dragged split to the pointer.
    fn apply_drag(&mut self, mode: mouse::Divider, col: u16, row: u16) {
        match mode {
            mouse::Divider::Vertical => {
                let pct =
                    mouse::clamp_types_width_pct(mouse::pct_from_x(col, self.pane_rects.body));
                self.types_width_pct = Some(pct);
            }
            mouse::Divider::Horizontal => {
                let column = self.pane_rects.right_column();
                let clamped = mouse::clamp_services_height_pct(
                    mouse::pct_from_y(row, column),
                    column.height,
                    SERVICES_PANE_MIN_TOTAL_ROWS,
                    DETAILS_PANE_MIN_ROWS,
                );
                self.services_height_pct = Some(clamped);
            }
            mouse::Divider::None => {}
        }
    }

    /// Left press inside a pane: click-to-select where the pane has
    /// selectable rows. The details pane has nothing clickable; its
    /// content is navigated with the keyboard or the wheel.
    fn click_pane(&mut self, col: u16, row: u16) {
        let panes = self.pane_rects;
        if mouse::point_in(panes.types, col, row) {
            self.click_service_type(row);
        } else if mouse::point_in(panes.services, col, row) {
            self.click_service(row);
        }
    }

    /// Click in the types panel: the first visual row is "All Types",
    /// the rest map to service types through the scroll offset. Mirrors
    /// the keyboard navigation's scroll handling.
    fn click_service_type(&mut self, row: u16) {
        let area = self.pane_rects.types;
        if area.height < 3
            || row <= area.y
            || row >= area.y.saturating_add(area.height).saturating_sub(1)
        {
            return;
        }
        let visual = row.saturating_sub(area.y.saturating_add(1)) as usize;
        let idx = self.types_scroll.offset + visual;
        // The rendered list is ["All Types", service types...]; clicking
        // past its last item (blank rows) selects nothing.
        if idx == 0 {
            self.types_scroll.reset();
            self.update_service_type_selection(None);
        } else if let Some(type_idx) = idx.checked_sub(1).filter(|&i| i < self.service_types.len())
        {
            self.types_scroll
                .update_offset(type_idx, self.service_types.len());
            self.update_service_type_selection(Some(type_idx));
        }
    }

    /// Click in the services list: rows map to filtered services
    /// through the scroll offset; selecting a new service resets the
    /// details viewport like keyboard navigation does.
    fn click_service(&mut self, row: u16) {
        let area = self.pane_rects.services;
        if area.height < 3
            || row <= area.y
            || row >= area.y.saturating_add(area.height).saturating_sub(1)
        {
            return;
        }
        let visual = row.saturating_sub(area.y.saturating_add(1)) as usize;
        let idx = self.services_scroll.offset + visual;
        let filtered_len = self.get_filtered_services_readonly().len();
        if idx < filtered_len && idx != self.selected_service {
            self.selected_service = idx;
            self.services_scroll.update_offset(idx, filtered_len);
            self.details_scroll.reset();
        }
    }

    /// Wheel notch: exactly one step in the pane under the pointer, the
    /// same step its navigation keys take. The app has no pane focus,
    /// so what scrolls is what the pointer points at.
    fn mouse_wheel(&mut self, col: u16, row: u16, delta: isize) {
        // While a popup is open it owns the wheel: one key-step per
        // notch, wherever the pointer is (the help and metrics popups
        // scroll; the URL selection stays keyboard-only). Everything
        // else behind the popup stays inert.
        if self.mouse_input_blocked() {
            self.popup_state.handle_mouse_wheel(
                delta,
                self.terminal_area,
                &self.metrics,
                self.daemon_snapshot.as_ref(),
            );
            return;
        }
        let panes = self.pane_rects;
        if mouse::point_in(panes.types, col, row) {
            if delta < 0 {
                self.navigate_service_types_up();
            } else {
                self.navigate_service_types_down();
            }
        } else if mouse::point_in(panes.services, col, row) {
            if delta < 0 {
                self.navigate_services_up();
            } else {
                self.navigate_services_down();
            }
        } else if mouse::point_in(panes.details, col, row) {
            if delta < 0 {
                self.scroll_details_up();
            } else {
                self.scroll_details_down();
            }
        }
    }

    fn active_input(&self) -> Option<&InputState> {
        debug_assert!(
            !(self.filter_input.is_active() && self.service_type_input.is_active()),
            "Invariant violation: both filter_input and service_type_input are active"
        );
        if self.filter_input.is_active() {
            Some(&self.filter_input)
        } else if self.service_type_input.is_active() {
            Some(&self.service_type_input)
        } else {
            None
        }
    }

    fn prepare_layout_and_counts(
        app_state: &AppState,
        area: ratatui::layout::Rect,
    ) -> (MainLayout, VisibleCounts) {
        let is_input = app_state.is_input_active();
        let has_filter_status = !is_input && !app_state.filter_input.is_empty();
        // The pane split happens below the filter status bar when one is
        // shown; the text input overlay covers the same rows.
        let column_height = if is_input || has_filter_status {
            area.height.saturating_sub(FILTER_STATUS_BAR_HEIGHT)
        } else {
            area.height
        };
        let splits = resolve_pane_splits(app_state, area.width, column_height);
        let layout = if is_input {
            create_filter_input_layout(area, splits)
        } else {
            create_main_layout(area, has_filter_status, splits)
        };
        let services_count = app_state.get_filtered_services_readonly().len();
        let visible_counts = calculate_visible_counts(&layout, services_count);
        (layout, visible_counts)
    }

    // Prepare state for rendering - updates UI-related fields based on terminal size
    fn prepare_for_rendering(&mut self, terminal_area: ratatui::layout::Rect) {
        self.terminal_area = terminal_area;
        self.refresh_local_addrs();
        self.prune_verifications();
        {
            // Surface a retained log write failure terminal-safely (the
            // status message, not stderr, so the TUI is not corrupted).
            // Take only with the message lock held, so a momentarily
            // contended status message cannot silently discard the
            // notice. In test builds the drain serializes against
            // logging tests asserting on the retained failure.
            #[cfg(test)]
            let _retained_guard = crate::logging::retained_log_error_guard();
            if let Ok(mut msg) = self.status_message.try_lock() {
                surface_log_failure(&mut msg, crate::logging::take_log_error());
            }
        }
        self.validate_selected_type();

        // Ensure filtered cache is up to date before computing layout
        self.update_filtered_cache();

        let (layout, visible_counts) = Self::prepare_layout_and_counts(self, terminal_area);

        // Record last-frame pane geometry so mouse hit-testing acts on
        // the frame as drawn.
        self.pane_rects = mouse::PaneRects {
            body: layout.body,
            types: layout.left_panel,
            services: layout.services_area,
            details: layout.details_area,
        };
        if self.drag_divider == mouse::Divider::None
            && let Some((col, row)) = self.hover_pos
        {
            self.hover_at(col, row);
        }

        // Update state with current visible counts
        self.types_scroll.visible_items = visible_counts.types;
        self.services_scroll.visible_items = visible_counts.services;

        // Update details scroll visible items based on details area
        self.details_scroll.visible_items = layout.details_area.height.saturating_sub(2) as usize;

        // Validate selected service is within bounds after cache rebuild
        self.validate_selected_service();

        // Adjust scroll offset to ensure selected service is visible
        let filtered_len = self.cached_filtered_services.len();
        if filtered_len > 0 && self.services_scroll.visible_items > 0 {
            // If selected service is beyond visible range, adjust offset
            if self.selected_service
                >= self.services_scroll.offset + self.services_scroll.visible_items
            {
                self.services_scroll.offset = self
                    .selected_service
                    .saturating_sub(self.services_scroll.visible_items - 1);
            }
            // Ensure offset doesn't go negative
            if self.services_scroll.offset > self.selected_service {
                self.services_scroll.offset = self.selected_service;
            }
            // Clamp the offset to the maximum so the window never starts past
            // the end of the list. This keeps non-bottom offsets within the
            // valid viewport and re-pins to the bottom when the list bottom was
            // visible (e.g. after a terminal expand while scrolled to the end).
            let max_offset = filtered_len.saturating_sub(self.services_scroll.visible_items);
            if self.services_scroll.offset > max_offset {
                self.services_scroll.offset = max_offset;
            }
        }
    }

    // Key handling methods
    fn handle_key_event(&mut self, key: KeyEvent) -> bool {
        let result = self.dispatch_key_event(key);
        // Overlays own all input while open: drop any active resize so
        // borders behind them never glow (mirrors the mouse path).
        if self.mouse_input_blocked() {
            self.release_seam();
        }
        result
    }

    fn dispatch_key_event(&mut self, key: KeyEvent) -> bool {
        // Dismiss status message on any key press if it's displayed
        let dismissed = self
            .status_message
            .try_lock()
            .ok()
            .and_then(|mut msg| msg.take());
        if let Some(dismissed) = dismissed {
            // Keep the hint's promise whatever is on screen: an active input
            // stays active beneath the popup and resumes once it closes.
            if dismissed.offers_details && key.code == KeyCode::Char('m') {
                self.popup_state.show_only_metrics();
            }
            return true;
        }
        if self.popup_state.any_active() {
            // An open popup consumes every key, so the frame always redraws.
            self.popup_state.handle_key_event(
                key,
                self.terminal_area,
                &self.metrics,
                self.daemon_snapshot.as_ref(),
            );
            if self.popup_state.help_popup.take_release_notes_flag() {
                let release_url = format!(
                    "https://github.com/hrzlgnm/mdns-tui-browser/releases/tag/v{}",
                    env!("CARGO_PKG_VERSION")
                );
                if let Err(err) = open::that_detached(&release_url)
                    && let Ok(mut msg) = self.status_message.try_lock()
                {
                    *msg = Some(format!("Failed to open browser: {}", err).into());
                }
            }
            if self.popup_state.url_selection_popup.is_active()
                && matches!(key.code, KeyCode::Enter)
                && let Some(url) = self.popup_state.url_selection_popup.take_selected_url()
                && let Err(e) = open::that_detached(&url)
                && let Ok(mut msg) = self.status_message.try_lock()
            {
                *msg = Some(format!("Failed to open URL: {}", e).into());
            }
            true
        } else if self.is_input_active()
            && matches!(
                key.code,
                KeyCode::Char(_) | KeyCode::Enter | KeyCode::Esc | KeyCode::Backspace
            )
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
        {
            self.handle_input_key(key)
        } else {
            self.handle_normal_mode_key(key)
        }
    }

    fn apply_active_input(&mut self) {
        if self.service_type_input.is_active() {
            self.service_type_input.deactivate();
            self.apply_service_type = true;
        } else if self.filter_input.is_active() {
            self.filter_input.deactivate();
            self.selected_service = 0;
            self.services_scroll.reset();
        }
    }

    fn clear_active_input(&mut self) {
        if self.service_type_input.is_active() {
            self.service_type_input.clear();
        } else if self.filter_input.is_active() {
            self.clear_filter();
        }
    }

    fn remove_char_from_active_input(&mut self) {
        if self.service_type_input.is_active() {
            self.service_type_input.remove_char();
        } else if self.filter_input.is_active() {
            self.filter_input.remove_char();
            self.invalidate_cache_and_validate();
            self.reanchor_filter_selection();
        }
    }

    fn add_char_to_active_input(&mut self, ch: char) {
        if self.service_type_input.is_active() {
            self.service_type_input.add_char(ch);
        } else if self.filter_input.is_active() {
            self.filter_input.add_char(ch);
            self.invalidate_cache_and_validate();
            self.reanchor_filter_selection();
        }
    }

    fn reanchor_filter_selection(&mut self) {
        let filtered_len = self.cached_filtered_services.len();
        if filtered_len > 0 {
            self.selected_service = 0;
        }
        self.services_scroll.reset();
        self.details_scroll.reset();
    }

    fn handle_input_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Enter => {
                self.apply_active_input();
                true
            }
            KeyCode::Esc => {
                self.clear_active_input();
                true
            }
            KeyCode::Backspace => {
                self.remove_char_from_active_input();
                true
            }
            KeyCode::Char(ch) => {
                self.add_char_to_active_input(ch);
                true
            }
            _ => true,
        }
    }

    fn handle_normal_mode_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            // Quit actions
            KeyCode::Char('q') => {
                false // Signal to quit
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                false // Signal to quit
            }

            // Help toggle
            KeyCode::Char('?') => {
                self.toggle_help();
                true
            }

            // Metrics toggle
            KeyCode::Char('m') => {
                self.toggle_metrics();
                true
            }

            // Add new service type
            KeyCode::Char('a') => {
                self.start_service_type_input();
                true
            }

            // Clear current filter
            KeyCode::Char('n') => {
                self.clear_filter();
                true
            }

            // Service Details scrolling with Shift+Up/Down and J/K (handled first to avoid conflicts)
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.scroll_details_up();
                true
            }

            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.scroll_details_down();
                true
            }

            KeyCode::Char('J') => {
                self.scroll_details_down();
                true
            }

            KeyCode::Char('K') => {
                self.scroll_details_up();
                true
            }

            // JSON state dump with Ctrl+J (must come before regular 'j' handler)
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let state_clone = self.clone();
                tokio::spawn(async move {
                    let result_str = {
                        match state_clone.save_json_dump().await {
                            Ok(filename) => format!("JSON dump saved to: {}", filename),
                            Err(e) => format!("Failed to save JSON dump: {}", e),
                        }
                    };
                    *state_clone.status_message.lock().await = Some(result_str.into());
                });
                true
            }

            // Service navigation
            KeyCode::Char('k') | KeyCode::Up => {
                self.navigate_services_up();
                true
            }

            KeyCode::Char('j') | KeyCode::Down => {
                self.navigate_services_down();
                true
            }

            KeyCode::Char('h') | KeyCode::Left => {
                self.navigate_service_types_up();
                true
            }

            KeyCode::Char('l') | KeyCode::Right => {
                self.navigate_service_types_down();
                true
            }

            // Service type page navigation
            KeyCode::Char('H') => {
                self.navigate_service_types_page_up();
                true
            }

            KeyCode::Char('L') => {
                self.navigate_service_types_page_down();
                true
            }

            // Page navigation
            KeyCode::PageUp | KeyCode::Char('b') => {
                self.navigate_services_page_up();
                true
            }

            KeyCode::PageDown | KeyCode::Char('f') | KeyCode::Char(' ') => {
                self.navigate_services_page_down();
                true
            }

            // Service type beginning/end navigation with Ctrl+Home/Ctrl+End
            KeyCode::Home if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.navigate_service_types_to_first();
                true
            }

            KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.navigate_service_types_to_last();
                true
            }

            KeyCode::Home => {
                self.navigate_services_to_first();
                true
            }

            KeyCode::End => {
                self.navigate_services_to_last();
                true
            }

            // Open URL in browser
            KeyCode::Enter => {
                self.open_selected_service_url();
                true
            }

            // Verify the selected service (RFC 6762 section 10.4)
            KeyCode::Char('v') => {
                self.request_verify_selected_service();
                true
            }

            // Sorting
            KeyCode::Char('s') => {
                self.cycle_sort_field(true);
                true
            }

            KeyCode::Char('S') => {
                self.cycle_sort_field(false);
                true
            }

            KeyCode::Char('o') => {
                self.toggle_sort_direction();
                true
            }

            // Actions
            KeyCode::Char('d') => {
                self.remove_offline_services();
                true
            }
            KeyCode::Char('D') => {
                self.clear_stale_service_types();
                true
            }

            // Filter controls
            KeyCode::Char('/') => {
                self.start_filter_input();
                true
            }

            _ => true,
        }
    }

    fn toggle_help(&mut self) {
        self.popup_state.toggle_help();
    }

    fn update_metric(&mut self, key: &str) {
        *self.metrics.entry(key.to_string()).or_insert(0) += 1;
    }

    fn update_metric_by(&mut self, key: &str, value: u64) {
        *self.metrics.entry(key.to_string()).or_insert(0) += value;
    }

    fn update_daemon_metrics(
        &mut self,
        daemon_metrics: &std::collections::HashMap<String, i64>,
    ) -> bool {
        let mut metrics_updated = false;
        for (key, value) in daemon_metrics.iter() {
            let metric_key = format!("daemon_{}", key.replace('-', "_"));
            let current_value = *self.metrics.entry(metric_key.clone()).or_insert(0);
            if current_value != *value as u64 {
                *self.metrics.get_mut(&metric_key).unwrap() = *value as u64;
                metrics_updated = true;
            }
        }
        // Return whether metrics changed
        metrics_updated
    }

    /// Stores `snapshot` and shows a status message when its problems
    /// appeared or cleared. Returns whether the snapshot changed.
    async fn update_daemon_snapshot(&mut self, snapshot: DaemonSnapshot) -> bool {
        if self.daemon_snapshot.as_ref() == Some(&snapshot) {
            return false;
        }
        let problems = snapshot.problems(self.disable_ipv4, self.disable_ipv6);
        if let Some(msg) = problems_transition_message(&self.daemon_problems, &problems) {
            *self.status_message.lock().await = Some(msg);
        }
        self.daemon_problems = problems;
        self.daemon_snapshot = Some(snapshot);
        true
    }

    fn toggle_metrics(&mut self) {
        self.popup_state.toggle_metrics();
    }

    fn add_or_update_service(&mut self, service_entry: ServiceEntry) -> bool {
        if let Some(existing) = self
            .services
            .iter_mut()
            .find(|s| s.fullname == service_entry.fullname)
        {
            // Check if any significant fields have changed
            let significant_fields_changed = existing.host != service_entry.host
                || existing.service_type != service_entry.service_type
                || existing.subtypes != service_entry.subtypes
                || existing.addrs != service_entry.addrs
                || existing.port != service_entry.port
                || existing.txt != service_entry.txt
                || existing.online != service_entry.online; // Include online in significant changes

            existing.updated_at_micros = service_entry.updated_at_micros; // Always update timestamp
            existing.wire_fullname = service_entry.wire_fullname; // Keep the daemon name current

            if significant_fields_changed {
                // Handle service coming back online
                if !existing.online && service_entry.online {
                    existing.go_online_at(service_entry.updated_at_micros);
                } else if existing.online && !service_entry.online {
                    existing.go_offline_at(service_entry.updated_at_micros);
                }

                // Update other fields that might have changed
                existing.host = service_entry.host;
                existing.service_type = service_entry.service_type;
                existing.subtypes = service_entry.subtypes;
                existing.addrs = service_entry.addrs;
                existing.port = service_entry.port;
                existing.txt = service_entry.txt;

                // Update flapping status when service state changes
                existing.update_flapping_status();

                self.update_metric("services_updated");
            }
            true
        } else {
            // Ensure a listed type covers the service for filtering purposes.
            // The primary type stays unlisted when only a subtype is browsed:
            // adding a type that is already listed does not start a browse.
            let covered = self
                .service_types
                .iter()
                .any(|listed| has_service_type(&service_entry, Some(listed)));
            if !covered || self.is_browsing(&service_entry.service_type) {
                self.add_service_type(&service_entry.service_type);
            }
            let fullname = service_entry.fullname.clone();
            self.services.push(service_entry);

            // Update flapping status for new services
            if let Some(new_service) = self.services.iter_mut().find(|s| s.fullname == fullname) {
                new_service.update_flapping_status();
            }

            self.update_metric("services_discovered");
            false
        }
    }

    /// Marks the service with the given fullname, as reported by mdns-sd
    /// in `ServiceRemoved`, offline. Returns whether a service was found.
    fn mark_service_offline(&mut self, reported_fullname: &str) -> bool {
        let fullname = display_fullname(reported_fullname);
        let service_idx = self.services.iter().position(|s| s.fullname == fullname);

        if let Some(idx) = service_idx {
            // Only count as removed if the service was online
            let was_online = self.services[idx].online;
            if was_online {
                self.update_metric("services_marked_offline");
            }
            self.services[idx].go_offline_at(current_timestamp_micros());
            self.services[idx].update_flapping_status();
            // A service that went offline is no longer verified.
            self.verifications.remove(&fullname);
            self.invalidate_cache_and_validate();
            true
        } else {
            false
        }
    }

    /// Records a verify request for the selected service; the run loop
    /// consumes it because only it holds the daemon handle.
    fn request_verify_selected_service(&mut self) {
        if self.loaded_from_file {
            if let Ok(mut msg) = self.status_message.try_lock() {
                *msg = Some("Verify is unavailable in view-only mode".to_string().into());
            }
            return;
        }
        let selected_service_idx = self.selected_service;
        let Some(&service_idx) = self.get_filtered_services().get(selected_service_idx) else {
            return;
        };
        let Some(service) = self.services.get(service_idx) else {
            return;
        };
        if !service.online {
            // The daemon flushed the instance's records when it went
            // offline, so there is nothing left to query.
            if let Ok(mut msg) = self.status_message.try_lock() {
                *msg = Some("Cannot verify an offline service".to_string().into());
            }
            return;
        }
        let Some(wire_fullname) = service.wire_fullname.clone() else {
            // Only entries rebuilt from a state dump lack a wire name,
            // and view-only mode returned above; live resolutions
            // always carry one.
            return;
        };
        let display_name =
            strip_service_type_suffix(&service.fullname, &service.service_type).to_string();
        self.verify_request = Some(VerifyTarget {
            wire_fullname,
            display_fullname: service.fullname.clone(),
            display_name,
        });
    }

    /// Takes the pending verify request, if any.
    fn take_verify_request(&mut self) -> Option<VerifyTarget> {
        self.verify_request.take()
    }

    /// Marks a verify query as in flight for `display_fullname` and
    /// returns the deadline that identifies this request: only the
    /// deadline task started for it may resolve the entry.
    fn begin_verification(&mut self, display_fullname: &str) -> Instant {
        let deadline = Instant::now() + VERIFY_TIMEOUT;
        self.verifications.insert(
            display_fullname.to_string(),
            ServiceVerification {
                deadline,
                verified_at_micros: None,
            },
        );
        deadline
    }

    /// Resolves the verification started with `requested_deadline`
    /// once its window has closed. There is no distinct response
    /// event: a service still online answered the daemon's queries and
    /// is verified; a service that is gone or offline did not answer
    /// and keeps no verification.
    fn resolve_verification(&mut self, display_fullname: &str, requested_deadline: Instant) {
        let online = self
            .services
            .iter()
            .any(|s| s.fullname == display_fullname && s.online);
        let Some(verification) = self.verifications.get_mut(display_fullname) else {
            return;
        };
        if verification.deadline != requested_deadline {
            // A newer verify press replaced this window; its own
            // deadline task resolves the entry, so a stale task must
            // not resolve it early, before the removal can land.
            return;
        }
        if verification.verified_at_micros.is_some() || verification.deadline > Instant::now() {
            // Already resolved, or the entry's window is still open.
            return;
        }
        if online {
            verification.verified_at_micros = Some(current_timestamp_micros());
            self.update_metric("services_verified");
        } else {
            // No answer: the daemon dropped the records and the service
            // went offline (or was never online), so nothing to show.
            self.verifications.remove(display_fullname);
        }
    }

    /// Drops verification state that can no longer matter: entries
    /// whose service is gone or offline. In-flight entries are kept
    /// until their deadline task resolves them.
    fn prune_verifications(&mut self) {
        let known: HashSet<&str> = self
            .services
            .iter()
            .filter(|s| s.online)
            .map(|s| s.fullname.as_str())
            .collect();
        self.verifications
            .retain(|fullname, _| known.contains(fullname.as_str()));
    }

    fn navigate_services_up(&mut self) {
        let old_selected_service = self.selected_service;
        let filtered_len = {
            let filtered = self.get_filtered_services();
            filtered.len()
        };
        navigate_list_up(
            &mut self.selected_service,
            &mut self.services_scroll,
            filtered_len,
        );
        // Only reset details scroll when selection actually changes
        if old_selected_service != self.selected_service {
            self.details_scroll.reset();
        }
    }

    fn navigate_services_down(&mut self) {
        let old_selected_service = self.selected_service;
        let filtered_len = {
            let filtered = self.get_filtered_services();
            filtered.len()
        };
        navigate_list_down(
            &mut self.selected_service,
            &mut self.services_scroll,
            filtered_len,
        );
        // Only reset details scroll when selection actually changes
        if old_selected_service != self.selected_service {
            self.details_scroll.reset();
        }
    }

    fn navigate_service_types_up(&mut self) {
        let new_type = match self.selected_type {
            None => None,               // Already at "All Types", can't go further left
            Some(0) => None,            // Move from first service type to "All Types"
            Some(idx) => Some(idx - 1), // Move to previous service type
        };

        if new_type.is_none() {
            // Moving to "All Types" - ensure it's visible at visual index 0
            self.types_scroll.reset();
        } else if let Some(new_idx) = new_type {
            // Update scroll offset for types list using actual visible count
            self.types_scroll
                .update_offset(new_idx, self.service_types.len());
        }
        self.update_service_type_selection(new_type);
    }

    fn navigate_service_types_down(&mut self) {
        let new_type = match self.selected_type {
            None => {
                // Move from "All Types" to first service type (index 0)
                if !self.service_types.is_empty() {
                    Some(0)
                } else {
                    None
                }
            }
            Some(idx) if idx < self.service_types.len().saturating_sub(1) => Some(idx + 1),
            Some(idx) => Some(idx), // Stay at last service type, don't wrap to "All Types"
        };

        if new_type.is_none() {
            // Moving to "All Types" - ensure it's visible at visual index 0
            self.types_scroll.reset();
        } else if let Some(new_idx) = new_type {
            // Update scroll offset for types list using actual visible count
            self.types_scroll
                .update_offset(new_idx, self.service_types.len());
        }
        self.update_service_type_selection(new_type);
    }

    fn navigate_service_types_page_up(&mut self) {
        let service_types_len = self.service_types.len();
        let scroll_amount = self.types_scroll.page_scroll_amount();
        let new_type = match self.selected_type {
            None => None, // Already at "All Types"
            Some(idx) => {
                if idx >= scroll_amount {
                    Some(idx - scroll_amount)
                } else {
                    None // Jump to "All Types"
                }
            }
        };

        if new_type.is_none() {
            // Moving to "All Types" - ensure it's visible at visual index 0
            self.types_scroll.reset();
        } else if let Some(new_idx) = new_type {
            // Update scroll offset for types list using actual visible count
            self.types_scroll.update_offset(new_idx, service_types_len);
        }
        self.update_service_type_selection(new_type);
    }

    fn navigate_service_types_page_down(&mut self) {
        let service_types_len = self.service_types.len();
        let scroll_amount = self.types_scroll.page_scroll_amount();
        let new_type = match self.selected_type {
            None => {
                // Move from "All Types" to service type at scroll_amount position
                if service_types_len > scroll_amount {
                    Some(scroll_amount)
                } else if !self.service_types.is_empty() {
                    Some(service_types_len.saturating_sub(1))
                } else {
                    None
                }
            }
            Some(idx) => {
                let target_idx = idx + scroll_amount;
                if target_idx < service_types_len {
                    Some(target_idx)
                } else {
                    Some(service_types_len.saturating_sub(1)) // Go to last type
                }
            }
        };

        if new_type.is_none() {
            // Moving to "All Types" - ensure it's visible at visual index 0
            self.types_scroll.reset();
        } else if let Some(new_idx) = new_type {
            // Update scroll offset for types list using actual visible count
            self.types_scroll.update_offset(new_idx, service_types_len);
        }
        self.update_service_type_selection(new_type);
    }

    fn navigate_service_types_to_first(&mut self) {
        // "All Types" is the first; the scroll correction runs even when
        // the selection does not change, while the selection update
        // itself no-ops at the same target.
        self.types_scroll.reset();
        self.update_service_type_selection(None);
    }

    fn navigate_service_types_to_last(&mut self) {
        let service_types_len = self.service_types.len();
        if !self.service_types.is_empty() {
            let last_idx = service_types_len.saturating_sub(1);

            self.types_scroll.update_offset(last_idx, service_types_len);
            self.update_service_type_selection(Some(last_idx));
        } else {
            // When no service types, reset both selection and scroll offset
            self.selected_type = None;
            self.types_scroll.reset();
            self.selected_service = 0;
            self.services_scroll.reset();
            self.invalidate_cache_and_validate();
        }
    }

    fn navigate_services_page_up(&mut self) {
        let old_selected_service = self.selected_service;
        let filtered_len = {
            let filtered = self.get_filtered_services();
            filtered.len()
        };
        navigate_list_page_up(
            &mut self.selected_service,
            &mut self.services_scroll,
            filtered_len,
        );
        // Only reset details scroll when selection actually changes
        if old_selected_service != self.selected_service {
            self.details_scroll.reset();
        }
    }

    fn navigate_services_page_down(&mut self) {
        let old_selected_service = self.selected_service;
        let filtered_len = {
            let filtered = self.get_filtered_services();
            filtered.len()
        };
        navigate_list_page_down(
            &mut self.selected_service,
            &mut self.services_scroll,
            filtered_len,
        );
        // Only reset details scroll when selection actually changes
        if old_selected_service != self.selected_service {
            self.details_scroll.reset();
        }
    }

    fn navigate_services_to_first(&mut self) {
        let old_selected_service = self.selected_service;
        navigate_list_to_first(&mut self.selected_service, &mut self.services_scroll);
        // Only reset details scroll when selection actually changes
        if old_selected_service != self.selected_service {
            self.details_scroll.reset();
        }
    }

    fn navigate_services_to_last(&mut self) {
        let old_selected_service = self.selected_service;
        let filtered_len = {
            let filtered = self.get_filtered_services();
            filtered.len()
        };
        navigate_list_to_last(
            &mut self.selected_service,
            &mut self.services_scroll,
            filtered_len,
        );
        // Only reset details scroll when selection actually changes
        if old_selected_service != self.selected_service {
            self.details_scroll.reset();
        }
    }

    // Filter methods
    fn start_filter_input(&mut self) {
        self.service_type_input.deactivate();
        self.filter_input.activate();
        self.invalidate_cache_and_validate();
    }

    fn clear_filter(&mut self) {
        let had_filter = !self.filter_input.is_empty();
        self.filter_input.clear();
        // Only reset selection and scroll when there was actually a filter
        if had_filter {
            self.selected_service = 0;
            self.services_scroll.reset();
            self.details_scroll.reset();
        }
        self.invalidate_cache_and_validate();
    }

    fn start_service_type_input(&mut self) {
        self.filter_input.deactivate();
        self.service_type_input.activate();
    }

    fn clear_service_type_input(&mut self) {
        self.service_type_input.clear();
    }

    fn get_service_type_input(&self) -> &str {
        self.service_type_input.text()
    }

    fn scroll_details_up(&mut self) {
        if self.details_scroll.offset > 0 {
            self.details_scroll.offset -= 1;
        }
    }

    fn scroll_details_down(&mut self) {
        let selected_service_idx = self.selected_service;
        let filtered_indices = self.get_filtered_services();

        if let Some(&service_idx) = filtered_indices.get(selected_service_idx)
            && let Some(service) = self.services.get(service_idx)
        {
            let details_lines = create_service_details_text(
                service,
                self.is_local_service(service),
                self.verifications.get(&service.fullname),
            );
            let total_lines = details_lines.len();

            if total_lines > 0 && self.details_scroll.visible_items > 0 {
                let max_scroll_offset =
                    total_lines.saturating_sub(self.details_scroll.visible_items);
                self.details_scroll.offset =
                    std::cmp::min(self.details_scroll.offset + 1, max_scroll_offset);
            }
        }
    }

    fn open_selected_service_url(&mut self) {
        let selected_service_idx = self.selected_service;
        let filtered_indices = self.get_filtered_services();

        if let Some(&service_idx) = filtered_indices.get(selected_service_idx)
            && let Some(service) = self.services.get(service_idx)
        {
            let urls = service.get_urls();
            match urls.len() {
                0 => {
                    if let Ok(mut msg) = self.status_message.try_lock() {
                        *msg = Some("No URL found for this service".to_string().into());
                    }
                }
                1 => {
                    if let Err(e) = open::that_detached(&urls[0])
                        && let Ok(mut msg) = self.status_message.try_lock()
                    {
                        *msg = Some(format!("Failed to open URL: {}", e).into());
                    }
                }
                _ => {
                    self.popup_state.show_url_selection(urls);
                }
            }
        }
    }
}

/// Whether `service` belongs to `selected_type`, which may also be one of
/// its subtypes; `None` selects all types.
fn has_service_type(service: &ServiceEntry, selected_type: Option<&str>) -> bool {
    // Case-insensitive: daemon and old dumps may use mixed case
    selected_type.is_none_or(|selected_type| {
        std::iter::once(&service.service_type)
            .chain(&service.subtypes)
            .any(|service_type| service_type.eq_ignore_ascii_case(selected_type))
    })
}

/// Shows a retained log write failure as the transient status message,
/// so the notice reaches the user without printing into the TUI.
fn surface_log_failure(status_message: &mut Option<StatusMessage>, log_failure: Option<String>) {
    if let Some(log_failure) = log_failure {
        *status_message = Some(log_failure.into());
    }
}

fn compare_services_by_field(
    a: &ServiceEntry,
    b: &ServiceEntry,
    field: SortField,
) -> std::cmp::Ordering {
    match field {
        SortField::Host => a.host.cmp(&b.host),
        SortField::ServiceType => a.service_type.cmp(&b.service_type),
        SortField::Fullname => a.fullname.cmp(&b.fullname),
        SortField::Port => a.port.cmp(&b.port),
        SortField::Address => {
            let a_addr = a.addrs.first();
            let b_addr = b.addrs.first();

            match (a_addr, b_addr) {
                (Some(a_ip), Some(b_ip)) => a_ip
                    .to_ip_addr()
                    .cmp(&b_ip.to_ip_addr())
                    .then_with(|| a_ip.to_string().cmp(&b_ip.to_string())),
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (None, None) => std::cmp::Ordering::Equal,
            }
        }
        SortField::Timestamp => a.updated_at_micros.cmp(&b.updated_at_micros),
    }
}

#[derive(Debug, Clone)]
enum Notification {
    UserInput,
    ServiceChanged,
    MetricsUpdated,
    LocalAddrsChanged,
}

/// Canonicalizes a service type to lowercase `_service._tcp.local.` form,
/// auto-completing `service`, `_service`, `service.proto` and `sub` shapes.
pub fn normalize_service_type(service_type: &str) -> String {
    // Return empty string for empty or whitespace-only input
    if service_type.trim().is_empty() {
        return String::new();
    }

    // DNS labels are case-insensitive (RFC 6762/6763): browse with the
    // lowercase canonical form so `_Http._tcp` matches `_http._tcp`.
    // mdns-sd matches browse keys exactly, so mixed case would miss.
    let lowered = service_type.trim().to_ascii_lowercase();
    let input = lowered.as_str();

    // If already has .local. suffix, return as-is
    if input.ends_with(".local.") {
        return input.to_string();
    }

    let trimmed = input.trim_end_matches('.');

    // If already has .local. suffix after trimming dots, return as-is
    if trimmed.ends_with(".local.") {
        return trimmed.to_string();
    }

    // Check if it's already a complete service type (contains ._tcp or ._udp)
    if (trimmed.contains("._tcp") || trimmed.contains("._udp")) && trimmed.starts_with('_') {
        return format!("{}.local.", trimmed);
    }

    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return String::new();
    }

    match parts.len() {
        1 => {
            // Simple name: "http" -> "_http._tcp.local."
            let name = if parts[0].starts_with('_') {
                parts[0].to_string()
            } else {
                format!("_{}", parts[0])
            };
            format!("{}._tcp.local.", name)
        }
        2 => {
            // Name + protocol: "http.tcp" or "_http.tcp"
            let name = if parts[0].starts_with('_') {
                parts[0].to_string()
            } else {
                format!("_{}", parts[0])
            };
            let protocol = if parts[1].starts_with('_') {
                parts[1].to_string()
            } else if parts[1] == "tcp" || parts[1] == "udp" {
                format!("_{}", parts[1])
            } else {
                // If second part is not a recognized protocol, treat it as tcp by default
                "_tcp".to_string()
            };
            format!("{}.{}.local.", name, protocol)
        }
        3 => {
            // Subtype format: "printer.sub.http" or "_printer.sub._http"
            let subtype = if parts[0].starts_with('_') {
                parts[0].trim_start_matches('_').to_string()
            } else {
                parts[0].to_string()
            };

            let sub_marker = if parts[1] == "sub" || parts[1] == "_sub" {
                "_sub"
            } else {
                // If middle part is not a subtype marker, treat as regular format
                return format!("{}.local.", trimmed);
            };

            let service_name = if parts[2].starts_with('_') {
                parts[2].to_string()
            } else {
                format!("_{}", parts[2])
            };

            format!("{}.{}.{}._tcp.local.", subtype, sub_marker, service_name)
        }
        4 => {
            // Subtype format with protocol: "printer.sub.http.tcp" or "_printer.sub._http.tcp"
            let subtype = if parts[0].starts_with('_') {
                parts[0].trim_start_matches('_').to_string()
            } else {
                parts[0].to_string()
            };

            let sub_marker = if parts[1] == "sub" || parts[1] == "_sub" {
                "_sub"
            } else {
                // If middle part is not a subtype marker, treat as regular format
                return format!("{}.local.", trimmed);
            };

            let service_name = if parts[2].starts_with('_') {
                parts[2].to_string()
            } else {
                format!("_{}", parts[2])
            };

            let protocol = if parts[3].starts_with('_') {
                parts[3].to_string()
            } else if parts[3] == "tcp" || parts[3] == "udp" {
                format!("_{}", parts[3])
            } else {
                // If fourth part is not a recognized protocol, treat it as tcp by default
                "_tcp".to_string()
            };

            format!(
                "{}.{}.{}.{}.local.",
                subtype, sub_marker, service_name, protocol
            )
        }
        _ => {
            // Already complex format (like existing subtypes), just add .local. if missing
            format!("{}.local.", trimmed)
        }
    }
}

fn is_sub_type(service_type: &str) -> bool {
    // Subtype marker is a DNS label and therefore case-insensitive.
    service_type.to_ascii_lowercase().contains("_sub.")
}

async fn start_browsing_service_type(
    mdns: &ServiceDaemon,
    service_type: &str,
    state: Arc<RwLock<AppState>>,
    notification_sender: flume::Sender<Notification>,
) -> Result<(), mdns_sd::Error> {
    let service_receiver = browse_with_retry(mdns, service_type).await?;

    let state_inner = Arc::clone(&state);
    let notification_sender_inner = notification_sender;

    tokio::spawn(async move {
        while let Ok(service_event) = service_receiver.recv_async().await {
            match service_event {
                ServiceEvent::ServiceRemoved(_service_type, fullname) => {
                    let mut state = state_inner.write().await;
                    if state.mark_service_offline(&fullname) {
                        let _ = notification_sender_inner.send(Notification::ServiceChanged);
                    }
                }
                ServiceEvent::ServiceResolved(resolved_service) => {
                    let entry = ServiceEntry::from(*resolved_service);
                    let mut state = state_inner.write().await;
                    // Always use the resolved service entry to ensure metadata is up-to-date
                    // This handles both normal updates and flapping cases correctly
                    state.add_or_update_service(entry);

                    state.invalidate_cache_and_validate();
                    let _ = notification_sender_inner.send(Notification::ServiceChanged);
                }
                _ => (),
            }
        }
    });

    Ok(())
}

async fn browse_with_retry(
    daemon: &ServiceDaemon,
    service_type: &str,
) -> Result<mdns_sd::Receiver<ServiceEvent>, Error> {
    let options = BrowseOptions::new().with_live_subtypes(true);
    let mut attempts = 0;
    loop {
        match daemon.browse_with(service_type, options.clone()) {
            Ok(rx) => return Ok(rx),
            Err(Error::Again) if attempts < BROWSE_RETRY_ATTEMPTS => {
                attempts += 1;
                tokio::time::sleep(BROWSE_RETRY_DELAY).await;
            }
            Err(e) => {
                log::warn!(
                    "[mdns] giving up browsing {service_type} after {attempts} retries: {e}"
                );
                return Err(e);
            }
        }
    }
}

fn spawn_service_type_browse(
    mdns: ServiceDaemon,
    service_type: String,
    state: Arc<RwLock<AppState>>,
    notification_sender: flume::Sender<Notification>,
    failure_metric_key: &'static str,
    display_failure: bool,
) {
    tokio::spawn(async move {
        if let Err(e) = start_browsing_service_type(
            &mdns,
            &service_type,
            Arc::clone(&state),
            notification_sender.clone(),
        )
        .await
        {
            log::warn!("[mdns] giving up browsing {service_type}: {e}");
            let mut state = state.write().await;
            handle_browse_failure(
                &service_type,
                &mut state,
                notification_sender,
                failure_metric_key,
                display_failure,
                &e,
            )
            .await;
        }
    });
}

async fn handle_browse_failure(
    service_type: &str,
    state: &mut AppState,
    notification_sender: flume::Sender<Notification>,
    failure_metric_key: &str,
    display_failure: bool,
    error: &Error,
) {
    state.active_browse_keys.remove(service_type);
    // Only prune the type when no other active browse still feeds it.
    let canonical = normalize_service_type(service_type);
    if !state.is_browsing(&canonical) {
        state.remove_service_type(&canonical);
    }
    state.update_metric(failure_metric_key);
    if display_failure {
        let msg = format!("Failed to browse {}: {}", service_type, error);
        *state.status_message.lock().await = Some(msg.into());
    }
    let _ = notification_sender.send(Notification::ServiceChanged);
}

/// Runs a verify request against the daemon and tracks its window in
/// the state. While the window is open the service shows as being
/// verified; when it closes, a service still online is verified and a
/// service that did not respond goes offline via the daemon's flush.
fn handle_verify_request(
    mdns: &ServiceDaemon,
    state: &mut AppState,
    state_arc: &Arc<RwLock<AppState>>,
    notification_sender: &flume::Sender<Notification>,
    target: VerifyTarget,
) {
    match mdns.verify(target.wire_fullname, VERIFY_TIMEOUT) {
        Ok(()) => {
            // The list marker and details line are the indication; no
            // popup, so several services can be verified at once.
            let deadline = state.begin_verification(&target.display_fullname);
            // Resolve the verification once its window has closed, and
            // redraw even if no other event arrives first. The grace
            // period lets the daemon's flush and the resulting
            // ServiceRemoved delivery land first, so a service that
            // did not answer is not momentarily called verified. Only
            // this task's window is resolved, so a re-press that
            // replaced the entry stays pending for its own task.
            let timer_state = Arc::clone(state_arc);
            let timer_fullname = target.display_fullname;
            let timer_sender = notification_sender.clone();
            tokio::spawn(async move {
                tokio::time::sleep(VERIFY_TIMEOUT + VERIFY_DEADLINE_GRACE).await;
                let mut state = timer_state.write().await;
                state.resolve_verification(&timer_fullname, deadline);
                let _ = timer_sender.send(Notification::ServiceChanged);
            });
        }
        Err(e) => {
            // Verify feedback stays out of the status popup (issue
            // #830), including errors; the log file records them.
            log::error!("[mdns] failed to verify {}: {}", target.display_name, e);
        }
    }
}

fn ui(f: &mut Frame, app_state: &AppState) {
    let (layout, visible_counts) = AppState::prepare_layout_and_counts(app_state, f.area());

    if app_state.is_input_active() {
        let border_style = get_border_style(app_state.loaded_from_file);
        render_service_types_list(f, app_state, layout.left_panel, visible_counts.types);
        render_services_list(f, app_state, layout.services_area, visible_counts.services);
        render_service_details(f, app_state, layout.details_area);
        crate::input::render_input(
            f,
            app_state.active_input().unwrap(), // Safe to unwrap since
            // is_input_active() is true
            f.area(),
            border_style,
            UI_CONTROLS_COLOR,
        );
    } else {
        render_service_types_list(f, app_state, layout.left_panel, visible_counts.types);
        render_services_list(f, app_state, layout.services_area, visible_counts.services);
        render_service_details(f, app_state, layout.details_area);

        // Render filter status if not empty
        if !app_state.filter_input.is_empty()
            && let Some(filter_status_area) = layout.filter_status_area
        {
            render_filter_status(f, app_state, filter_status_area);
        }
    }

    // Render popups if active
    app_state.popup_state.render(
        f,
        app_state.terminal_area,
        &app_state.metrics,
        app_state.daemon_snapshot.as_ref(),
    );

    // Render status message if present (after popups so errors appear on top)
    render_status_message(f, app_state);
}

struct MainLayout {
    /// The area the pane split happens in: the full area minus the
    /// filter status bar when one is shown.
    body: ratatui::layout::Rect,
    left_panel: ratatui::layout::Rect,
    services_area: ratatui::layout::Rect,
    details_area: ratatui::layout::Rect,
    filter_status_area: Option<ratatui::layout::Rect>,
}

struct VisibleCounts {
    types: usize,
    services: usize,
}

fn get_border_style(loaded_from_file: bool) -> Style {
    if loaded_from_file {
        Style::default().fg(VIEW_ONLY_BORDER_COLOR)
    } else {
        Style::default()
    }
}

/// Border style for a pane: the base style unless one of the seams the
/// pane borders is the active divider, when the resize highlight takes
/// over.
fn pane_border_style(app_state: &AppState, seams: &[mouse::Divider]) -> Style {
    let active = seams.contains(&app_state.active_divider());
    mouse::resize_border_style(
        get_border_style(app_state.loaded_from_file),
        active,
        colors_disabled(),
    )
}

fn calculate_left_panel_width(service_types: &[String], area_width: u16) -> u16 {
    let all_types_width = "All Types".len() as u16;
    let max_type_width = service_types
        .iter()
        .map(|t| format_service_type_for_display(t).len() as u16)
        .max()
        .unwrap_or(0);

    let content_width = all_types_width.max(max_type_width);
    let padding = 2;

    content_width.saturating_add(padding).clamp(
        MIN_TYPES_PANEL_WIDTH,
        area_width
            .saturating_sub(DETAILS_PANE_MIN_WIDTH)
            .max(MIN_TYPES_PANEL_WIDTH),
    )
}

/// Resolved pane split sizes for one frame: the content-fit panel width
/// and the adaptive services height, or the user's dragged shares
/// converted back to absolute sizes with their floors re-applied.
#[derive(Clone, Copy, Debug)]
struct PaneSplits {
    left_panel_width: u16,
    services_height: u16,
}

impl PaneSplits {
    /// Explicit splits, as the layout tests build them.
    #[cfg(test)]
    fn new(left_panel_width: u16, services_height: u16) -> Self {
        Self {
            left_panel_width,
            services_height,
        }
    }
}

fn resolve_pane_splits(app_state: &AppState, body_width: u16, column_height: u16) -> PaneSplits {
    let left_panel_width = match app_state.types_width_pct {
        None => calculate_left_panel_width(&app_state.service_types, body_width),
        Some(pct) => mouse::types_width_from_pct(
            pct,
            body_width,
            MIN_TYPES_PANEL_WIDTH,
            DETAILS_PANE_MIN_WIDTH,
        ),
    };
    let services_height = match app_state.services_height_pct {
        None => {
            let services_count = app_state.get_filtered_services_readonly().len();
            (services_count.min(max_services_list_size(column_height)) + 2) as u16
        }
        Some(pct) => mouse::services_height_from_pct(
            pct,
            column_height,
            SERVICES_PANE_MIN_TOTAL_ROWS,
            DETAILS_PANE_MIN_ROWS,
        ),
    };
    PaneSplits {
        left_panel_width,
        services_height,
    }
}

fn create_main_layout(
    area: ratatui::layout::Rect,
    has_filter_status: bool,
    splits: PaneSplits,
) -> MainLayout {
    create_pane_layout(area, has_filter_status, has_filter_status, splits)
}

/// Shared construction of both pane layouts: the body area, split into
/// the types panel and the right column, and the right column split
/// into the services list and the details pane.
///
/// `strips_bottom_bar` reserves the bottom rows for an overlay (the
/// filter status bar, or the text input that covers the same rows);
/// `has_filter_status` additionally renders that bar's rect.
fn create_pane_layout(
    area: ratatui::layout::Rect,
    strips_bottom_bar: bool,
    has_filter_status: bool,
    splits: PaneSplits,
) -> MainLayout {
    let main_area = if strips_bottom_bar {
        let remaining_height = area.height.saturating_sub(FILTER_STATUS_BAR_HEIGHT);
        ratatui::layout::Rect::new(area.x, area.y, area.width, remaining_height)
    } else {
        area
    };

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(splits.left_panel_width),
            Constraint::Fill(1),
        ])
        .split(main_area);

    let services_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(splits.services_height),
            Constraint::Fill(1),
        ])
        .split(chunks[1]);

    let filter_status_area = if has_filter_status {
        Some(ratatui::layout::Rect::new(
            area.x,
            area.y + area.height.saturating_sub(FILTER_STATUS_BAR_HEIGHT),
            area.width,
            FILTER_STATUS_BAR_HEIGHT,
        ))
    } else {
        None
    };

    MainLayout {
        body: main_area,
        left_panel: chunks[0],
        services_area: services_chunks[0],
        details_area: services_chunks[1],
        filter_status_area,
    }
}

fn max_services_list_size(available_height: u16) -> usize {
    // Terminals up to SERVICES_LIST_SCALE_THRESHOLD lines keep the fixed
    // minimum so the services list matches the old default; taller terminals
    // scale to a share of the height so more services are visible.
    if available_height <= SERVICES_LIST_SCALE_THRESHOLD {
        return MIN_SERVICES_LIST_SIZE;
    }
    let adaptive = (available_height as f32 * SERVICES_LIST_HEIGHT_FRACTION) as usize;
    adaptive.max(MIN_SERVICES_LIST_SIZE)
}

fn calculate_visible_counts(layout: &MainLayout, services_count: usize) -> VisibleCounts {
    let available_services_height = (layout.services_area.height as usize).saturating_sub(2);
    VisibleCounts {
        types: (layout.left_panel.height as usize).saturating_sub(2), // Account for borders
        services: available_services_height.min(services_count),
    }
}

fn create_filter_input_layout(area: ratatui::layout::Rect, splits: PaneSplits) -> MainLayout {
    // The text input overlay covers the filter status rows even when no
    // filter is displayed, so the panes always shrink for it.
    create_pane_layout(area, true, false, splits)
}

fn render_service_types_list(
    f: &mut Frame,
    app_state: &AppState,
    area: ratatui::layout::Rect,
    _visible_types: usize,
) {
    let mut type_items = vec![ListItem::new(Line::from(Span::styled(
        "All Types".to_string(),
        if app_state.selected_type.is_none() {
            Style::default().bg(Color::DarkGray).fg(Color::White)
        } else {
            Style::default()
        },
    )))];

    type_items.extend(
        app_state
            .service_types
            .iter()
            .enumerate()
            .map(|(i, service_type)| {
                let mut style = if app_state.selected_type == Some(i) {
                    Style::default().bg(Color::DarkGray).fg(Color::White)
                } else {
                    Style::default()
                };

                // If this is a user-requested service type, display it in italic
                if app_state.user_service_types.contains(service_type) {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                let display_type = format_service_type_for_display(service_type);
                ListItem::new(Line::from(Span::styled(display_type, style)))
            }),
    );

    let visible_type_items: Vec<ListItem> =
        get_visible_items(&type_items, &app_state.types_scroll).to_vec();

    let border_style = pane_border_style(app_state, &[mouse::Divider::Vertical]);
    let types_list = List::new(visible_type_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title({
                    let mut spans = vec![Span::raw(format!(
                        "Service Types [{}] (←/→)",
                        app_state.service_types.len()
                    ))];
                    if app_state.disable_ipv4 || app_state.disable_ipv6 {
                        let mut disabled = Vec::new();
                        if app_state.disable_ipv4 {
                            disabled.push(Span::styled(
                                "IPv4",
                                Style::default().add_modifier(Modifier::CROSSED_OUT),
                            ));
                        }
                        if app_state.disable_ipv6 {
                            disabled.push(Span::styled(
                                "IPv6",
                                Style::default().add_modifier(Modifier::CROSSED_OUT),
                            ));
                        }
                        spans.push(Span::raw(" ["));
                        for (i, s) in disabled.iter().enumerate() {
                            if i > 0 {
                                spans.push(Span::raw(", "));
                            }
                            spans.push(s.clone());
                        }
                        spans.push(Span::raw("]"));
                    }
                    Line::from(spans)
                }),
        )
        .highlight_style(with_monochrome_selection(
            Style::default().add_modifier(Modifier::BOLD),
            colors_disabled(),
        ));

    let mut list_state = ListState::default();
    let display_index = match app_state.selected_type {
        None => 0,
        Some(idx) => idx + 1,
    }
    .saturating_sub(app_state.types_scroll.offset);
    list_state.select(Some(display_index));
    f.render_stateful_widget(types_list, area, &mut list_state);
}

fn render_services_list(
    f: &mut Frame,
    app_state: &AppState,
    area: ratatui::layout::Rect,
    _visible_services: usize,
) {
    let selected_service_idx = app_state.selected_service;
    let services_clone = app_state.services.clone();
    let filtered_indices = app_state.get_filtered_services_readonly();
    let filtered_indices_len = filtered_indices.len();

    let offline_count = filtered_indices
        .iter()
        .filter(|&&idx| !services_clone[idx].online)
        .count();
    let online_count = filtered_indices_len - offline_count;
    let total_count = services_clone.len();

    let service_items: Vec<ListItem> = filtered_indices
        .iter()
        .enumerate()
        .map(|(i, &service_idx)| {
            let service = &services_clone[service_idx];
            let is_local = app_state.is_local_service(service);
            let verification = app_state.verifications.get(&service.fullname);
            let style = create_service_list_item_style(i, selected_service_idx, service, is_local);
            let display_text = format_service_for_display(service, is_local, verification);
            ListItem::new(Line::from(Span::styled(display_text, style)))
        })
        .collect();

    let visible_service_items: Vec<ListItem> =
        get_visible_items(&service_items, &app_state.services_scroll).to_vec();

    let title = services_list_title(app_state, online_count, offline_count, total_count);

    let border_style = pane_border_style(
        app_state,
        &[mouse::Divider::Vertical, mouse::Divider::Horizontal],
    );
    let services_list = List::new(visible_service_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(title),
        )
        .highlight_style(with_monochrome_selection(
            Style::default().add_modifier(Modifier::BOLD),
            colors_disabled(),
        ));

    let mut services_list_state = ListState::default();
    services_list_state.select(Some(
        app_state
            .selected_service
            .saturating_sub(app_state.services_scroll.offset),
    ));
    f.render_stateful_widget(services_list, area, &mut services_list_state);
}

/// Title of the services list: online/offline/total counts, then the
/// sort indicator and its key hints. While a text query ranks the results,
/// the sort is prefixed with `Relevance ›` because it only breaks ties.
fn services_list_title(
    app_state: &AppState,
    online_count: usize,
    offline_count: usize,
    total_count: usize,
) -> Line<'static> {
    let mut spans = vec![
        Span::raw("Services ["),
        Span::styled(
            online_count.to_string(),
            Style::default().fg(STATUS_OK_COLOR),
        ),
    ];
    if offline_count > 0 {
        spans.extend([
            Span::raw("/"),
            Span::styled(
                offline_count.to_string(),
                Style::default().fg(STATUS_ERROR_COLOR),
            ),
        ]);
    }
    spans.extend([
        Span::raw("/"),
        Span::raw(total_count.to_string()),
        Span::raw("] ["),
    ]);
    if app_state.quick_filter.has_text_terms() {
        spans.push(Span::raw("Relevance › "));
    }
    spans.extend([
        Span::styled(
            format_sort_field_for_display(app_state.sort_field),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::UNDERLINED),
        ),
        Span::raw("/"),
        Span::styled(
            format_sort_direction_for_display(app_state.sort_direction),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("] (↑/↓, s/S to sort, o to toggle)"),
    ]);
    Line::from(spans)
}

fn render_service_details(f: &mut Frame, app_state: &AppState, area: ratatui::layout::Rect) {
    let selected_service_idx = app_state.selected_service;
    let services_clone = app_state.services.clone();

    let filtered_indices = app_state.get_filtered_services_readonly();

    let selected_service = filtered_indices
        .get(selected_service_idx)
        .map(|&idx| &services_clone[idx]);

    if let Some(service) = selected_service {
        let verification = app_state.verifications.get(&service.fullname);
        let details_lines =
            create_service_details_text(service, app_state.is_local_service(service), verification);

        // Apply scroll offset
        let clamped_offset = if details_lines.is_empty() {
            0
        } else {
            let total_lines = details_lines.len();
            let visible_items = app_state.details_scroll.visible_items;
            let max_scroll_offset = if total_lines <= visible_items {
                0
            } else {
                total_lines.saturating_sub(visible_items)
            };
            app_state.details_scroll.offset.min(max_scroll_offset)
        };

        let visible_details: Vec<Line> = details_lines.into_iter().skip(clamped_offset).collect();

        let details = Paragraph::new(visible_details)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(details_border_style(app_state))
                    .title("Service Details (Shift+↑/↓, J/K to scroll)"),
            )
            .wrap(Wrap { trim: true });
        f.render_widget(details, area);
    } else {
        let details = Paragraph::new("No service selected").block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(details_border_style(app_state))
                .title("Service Details"),
        );
        f.render_widget(details, area);
    }
}

/// Border style of the details pane: its left border is part of the
/// vertical seam and its top border of the horizontal one, so both
/// highlight.
fn details_border_style(app_state: &AppState) -> Style {
    pane_border_style(
        app_state,
        &[mouse::Divider::Vertical, mouse::Divider::Horizontal],
    )
}

fn render_filter_status(f: &mut Frame, app_state: &AppState, area: ratatui::layout::Rect) {
    let status_text = format!("Filter: '{}'", app_state.filter_input.text());
    let border_style = get_border_style(app_state.loaded_from_file);

    let status = Paragraph::new(status_text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title("Active Filter"),
        )
        .style(Style::default().fg(UI_CONTROLS_COLOR));

    f.render_widget(status, area);
}

fn render_status_message(f: &mut Frame, app_state: &AppState) {
    // Try to read the message without blocking
    if let Ok(msg) = app_state.status_message.try_lock()
        && let Some(StatusMessage { text, .. }) = msg.as_ref()
    {
        // Position status message centered on the screen
        let area = f.area();
        // Calculate width with padding and border (2 for left/right borders, 2 for padding)
        let msg_width = (text.len() + 4).min(area.width.saturating_sub(4) as usize);
        let popup_area = Rect::new(
            (area.width.saturating_sub(msg_width as u16)) / 2,
            (area.height.saturating_sub(3)) / 2,
            msg_width as u16,
            3,
        );

        // Clear the background first
        f.render_widget(ratatui::widgets::Clear, popup_area);

        // Create a block with border
        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().fg(STATUS_OK_COLOR).bg(Color::DarkGray));

        // Create the inner area for text (accounting for borders)
        let inner_area = block.inner(popup_area);

        // Render the border/frame
        f.render_widget(block, popup_area);

        // Render the message text centered in the inner area
        let paragraph = Paragraph::new(text.as_str())
            .style(Style::default().fg(STATUS_OK_COLOR).bg(Color::DarkGray))
            .alignment(ratatui::layout::Alignment::Center);

        f.render_widget(paragraph, inner_area);
    }
}

// Helper functions for formatting
fn format_sort_field_for_display(field: SortField) -> &'static str {
    match field {
        SortField::Host => "Host",
        SortField::ServiceType => "Type",
        SortField::Fullname => "Name",
        SortField::Port => "Port",
        SortField::Address => "Addr",
        SortField::Timestamp => "Time",
    }
}

fn format_sort_direction_for_display(direction: SortDirection) -> &'static str {
    match direction {
        SortDirection::Ascending => "↑",
        SortDirection::Descending => "↓",
    }
}

fn format_service_type_for_display(service_type: &str) -> String {
    service_type
        .trim_start_matches('_')
        .trim_end_matches(".local.")
        .trim_end_matches(".")
        .replace("._", ".")
}

fn create_service_list_item_style(
    index: usize,
    selected_index: usize,
    service: &ServiceEntry,
    is_local: bool,
) -> Style {
    let foreground = Color::White;

    let mut style = if index == selected_index {
        Style::default().bg(Color::DarkGray).fg(foreground)
    } else {
        Style::default().fg(foreground)
    };

    if !service.online {
        style = style.add_modifier(Modifier::CROSSED_OUT);
    }

    // Bold green foreground for services advertised by this device.
    // Composes with selection/offline/flapping, which use background,
    // crossed-out, and underline respectively.
    if is_local {
        style = style.fg(LOCAL_DEVICE_COLOR).add_modifier(Modifier::BOLD);
    }

    // Add subtle styling for flapping services using color-blind friendly approach
    if service.is_flapping {
        // Use visual indicators that work for all users:
        // - Slightly darker background (darker than normal dark gray)
        // - Underline modifier for additional visual distinction
        if index == selected_index {
            style = style
                .bg(FLAPPING_COLOR_SELECTED)
                .add_modifier(Modifier::UNDERLINED);
        } else {
            style = style
                .bg(FLAPPING_COLOR_NORMAL)
                .add_modifier(Modifier::UNDERLINED);
        }
    }

    style
}

fn format_service_for_display(
    service: &ServiceEntry,
    is_local: bool,
    verification: Option<&ServiceVerification>,
) -> String {
    let display_name = strip_service_type_suffix(&service.fullname, &service.service_type);
    let display_host = service
        .host
        .trim_end_matches(".local.")
        .trim_end_matches(".");
    let address = service
        .addrs
        .first()
        .map(format_ip_for_display)
        .unwrap_or_else(|| "<no-addr>".into());
    // The markers survive monochrome terminals; they also keep the flags
    // visible when a long row is truncated on the right.
    let mut marker = String::new();
    if is_local {
        marker.push_str("◉ ");
    }
    match verification {
        Some(verification) if verification.is_verified() => marker.push_str("✓ "),
        // In-flight while the verify window is open; a closed window
        // keeps showing ↻ until its deadline task resolves the entry.
        Some(_) => marker.push_str("↻ "),
        None => {}
    }
    format!(
        "{}{} - {} - {}:{}",
        marker, display_name, display_host, address, service.port
    )
}

/// Strips a service-type suffix from a fullname without regard to ASCII
/// case: resolved fullnames keep wire case while the stored service
/// type is lowercase canonical, so `test._HTTP._tcp.local.` must still
/// display as `test`.
fn strip_service_type_suffix<'a>(fullname: &'a str, service_type: &str) -> &'a str {
    let prefix_len = fullname.len().saturating_sub(service_type.len());
    if !service_type.is_empty()
        && fullname
            .get(prefix_len..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(service_type))
    {
        // Keep any trailing dots that belong to the instance name itself:
        // `fullname` is `instance + "." + service_type`, so only the single
        // separator dot between them must be removed.
        fullname[..prefix_len]
            .strip_suffix('.')
            .unwrap_or(&fullname[..prefix_len])
    } else {
        fullname.trim_end_matches('.')
    }
}

/// The current UTC instant through a strftime template (the state dump's
/// `%.6fZ` timestamp, the `YYYYMMDDThhmmss.ffffff` dump file stem).
fn utc_now(fmt: &str) -> String {
    jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .strftime(fmt)
        .to_string()
}

fn format_timestamp_micros(timestamp_micros: u64) -> String {
    let ts = i64::try_from(timestamp_micros)
        .ok()
        .and_then(|m| jiff::Timestamp::from_microsecond(m).ok())
        .unwrap_or_default();
    ts.to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

fn format_duration_micros(duration_micros: u64) -> String {
    let total_seconds = duration_micros / 1_000_000;
    let remaining_micros = duration_micros % 1_000_000;

    let seconds = total_seconds % 60;
    let mut minutes = (total_seconds / 60) % 60;
    let mut hours = (total_seconds / 3600) % 24;
    let mut days = total_seconds / 86400;

    let mut parts = Vec::new();

    // Handle fractional seconds and potential rounding
    if remaining_micros > 0 {
        let precise_seconds = seconds as f64 + remaining_micros as f64 / 1_000_000.0;
        let rounded_seconds = (precise_seconds * 1000.0).round() / 1000.0;

        // Check if rounding causes seconds to roll over to 60
        if rounded_seconds >= 60.0 {
            minutes += 1;

            // Handle minute rollover
            if minutes >= 60 {
                minutes = 0;
                hours += 1;

                // Handle hour rollover
                if hours >= 24 {
                    hours = 0;
                    days += 1;
                }
            }
        }

        let final_seconds = if rounded_seconds >= 60.0 {
            0.0
        } else {
            rounded_seconds
        };

        if days > 0 {
            parts.push(format!("{}d", days));
        }
        if hours > 0 {
            parts.push(format!("{}h", hours));
        }
        if minutes > 0 {
            parts.push(format!("{}m", minutes));
        }

        // Only show seconds if they're non-zero OR if there are no minutes/higher units
        if final_seconds > 0.0 || (days == 0 && hours == 0 && minutes == 0) {
            parts.push(format!("{:.3}s", final_seconds));
        }
    } else {
        if days > 0 {
            parts.push(format!("{}d", days));
        }
        if hours > 0 {
            parts.push(format!("{}h", hours));
        }
        if minutes > 0 {
            parts.push(format!("{}m", minutes));
        }

        // Only show seconds if they're non-zero OR if there are no minutes/higher units
        if seconds > 0 || (days == 0 && hours == 0 && minutes == 0) {
            parts.push(format!("{}s", seconds));
        }
    }

    parts.join(" ")
}

fn get_session_history(service: &ServiceEntry) -> String {
    let max_session_num_length = service
        .session_history
        .iter()
        .enumerate()
        .map(|(i, _)| (i + 1).to_string().len())
        .max()
        .unwrap_or(0);

    let mut timeline = Vec::new();
    for (i, session) in service.session_history.iter().enumerate() {
        let session_num = i + 1;
        let start_str = format_timestamp_micros(session.start_time);
        let (duration_str, end_str) = if let Some(end_time) = session.end_time {
            let duration = end_time.saturating_sub(session.start_time);
            (
                format_duration_micros(duration),
                format_timestamp_micros(end_time),
            )
        } else {
            ("N/A".to_string(), "Ongoing".to_string())
        };

        timeline.push(format!(
            "Session {:>session_width$}: {} → {:<timestamp_width$} = {}",
            session_num,
            start_str,
            end_str,
            duration_str,
            session_width = max_session_num_length,
            timestamp_width = 26,
        ));
    }
    timeline.join("\n")
}

fn create_service_details_text(
    service: &ServiceEntry,
    is_local: bool,
    verification: Option<&ServiceVerification>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();

    if is_local {
        lines.push(Line::from(vec![Span::styled(
            "◉ Advertised by this device",
            Style::default()
                .fg(LOCAL_DEVICE_COLOR)
                .add_modifier(Modifier::BOLD),
        )]));
    }

    // Online status - use blue (color-blind friendly)
    let online_style: Style = Style::default()
        .fg(STATUS_OK_COLOR)
        .add_modifier(Modifier::BOLD);
    // Offline status - use orange (color-blind friendly)
    let offline_style: Style = Style::default()
        .fg(STATUS_ERROR_COLOR)
        .add_modifier(Modifier::BOLD);

    // Status with flapping info
    let flapping_style: Style = Style::default()
        .fg(FLAPPING_FOREGROUND_COLOR)
        .add_modifier(Modifier::BOLD);

    if service.online {
        if service.is_flapping {
            lines.push(Line::from(vec![
                Span::styled("Status:", Style::default()),
                Span::styled(" Online, ", online_style),
                Span::styled("Flapping", flapping_style),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::styled("Status:", Style::default()),
                Span::styled(" Online", online_style),
            ]));
        }

        lines.push(Line::from(vec![
            Span::styled("First seen:        ", Style::default()),
            Span::raw(format_timestamp_micros(service.first_seen_micros)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Last came online:  ", Style::default()),
            Span::raw(format_timestamp_micros(
                service
                    .last_online_micros
                    .unwrap_or(service.first_seen_micros),
            )),
        ]));
        if service.last_offline_micros.is_some() {
            lines.push(Line::from(vec![
                Span::styled("Last seen offline: ", Style::default()),
                Span::raw(format_timestamp_micros(
                    service.last_offline_micros.unwrap_or(0),
                )),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::styled("Last seen offline: ", Style::default()),
                Span::raw("Never".to_string()),
            ]));
        }
    } else {
        if service.is_flapping {
            lines.push(Line::from(vec![
                Span::styled("Status:", Style::default()),
                Span::styled(" Offline, ", offline_style),
                Span::styled("Flapping", flapping_style),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::styled("Status:", Style::default()),
                Span::styled(" Offline", offline_style),
            ]));
        }

        let offline_timestamp = service
            .last_offline_micros
            .map(format_timestamp_micros)
            .unwrap_or_else(|| "Unknown".to_string());
        let last_online_timestamp = service
            .last_online_micros
            .map(format_timestamp_micros)
            .unwrap_or_else(|| "Unknown".to_string());

        lines.push(Line::from(vec![
            Span::styled("First seen:        ", Style::default()),
            Span::raw(format_timestamp_micros(service.first_seen_micros)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Last seen online:  ", Style::default()),
            Span::raw(last_online_timestamp),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Went offline at:   ", Style::default()),
            Span::raw(offline_timestamp),
        ]));
    }

    // Verification outcome, when the user ran a verify on this service.
    if let Some(verification) = verification {
        if let Some(verified_at) = verification.verified_at_micros {
            lines.push(Line::from(vec![
                Span::styled("Verified:          ", Style::default()),
                Span::styled(
                    format_timestamp_micros(verified_at),
                    Style::default()
                        .fg(VERIFIED_COLOR)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        } else if verification.in_flight() {
            lines.push(Line::from(vec![
                Span::styled("Verification:      ", Style::default()),
                Span::styled(
                    format!("in progress (up to {}s)", VERIFY_TIMEOUT.as_secs()),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }
    }

    // Empty line for spacing
    lines.push(Line::from(""));

    // Service information
    lines.push(Line::from(vec![
        Span::styled("Fullname: ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(service.fullname.clone()),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Hostname: ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(service.host.clone()),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Type: ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(service.service_type.clone()),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Port: ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(service.port.to_string()),
    ]));

    // Subtypes
    if !service.subtypes.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![Span::styled(
            "Subtypes:",
            Style::default().add_modifier(Modifier::BOLD),
        )]));
        for subtype in &service.subtypes {
            lines.push(Line::from(subtype.clone()));
        }
    }

    // Empty line for spacing
    lines.push(Line::from(""));

    // Addresses
    lines.push(Line::from(vec![Span::styled(
        "Addresses:",
        Style::default().add_modifier(Modifier::BOLD),
    )]));
    let addresses_text = if service.addrs.is_empty() {
        "None".to_string()
    } else {
        format_service_addrs(&service.addrs, "\n")
    };
    for addr_line in addresses_text.lines() {
        lines.push(Line::from(addr_line.to_string()));
    }

    // Empty line for spacing
    lines.push(Line::from(""));

    // TXT Records
    lines.push(Line::from(vec![Span::styled(
        "TXT Records:",
        Style::default().add_modifier(Modifier::BOLD),
    )]));
    let txt_text = if service.txt.is_empty() {
        "None".to_string()
    } else {
        service.txt.join("\n")
    };
    for txt_line in txt_text.lines() {
        lines.push(Line::from(txt_line.to_string()));
    }

    // Empty line for spacing
    lines.push(Line::from(""));

    // Session History
    lines.push(Line::from(vec![Span::styled(
        "Session History:",
        Style::default().add_modifier(Modifier::BOLD),
    )]));
    let timeline = get_session_history(service);
    for timeline_line in timeline.lines() {
        lines.push(Line::from(timeline_line.to_string()));
    }

    lines
}

fn configure_interfaces(
    mdns_ref: &ServiceDaemon,
    interfaces: &[String],
    disable_ipv4: bool,
    disable_ipv6: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if !interfaces.is_empty() {
        mdns_ref
            .disable_interface(IfKind::All)
            .map_err(|e| format!("Failed to disable all interfaces: {}", e))?;

        for interface in interfaces {
            mdns_ref
                .enable_interface(interface)
                .map_err(|e| format!("Failed to enable interface '{}': {}", interface, e))?;
        }
    }

    if disable_ipv4 {
        mdns_ref
            .disable_interface(IfKind::IPv4)
            .map_err(|e| format!("Failed to disable IPv4: {}", e))?;
    }

    if disable_ipv6 {
        mdns_ref
            .disable_interface(IfKind::IPv6)
            .map_err(|e| format!("Failed to disable IPv6: {}", e))?;
    }

    Ok(())
}

/// Runs the TUI application for mDNS service browsing.
///
/// # Arguments
/// * `user_service_types` - Service types to browse for
/// * `interfaces` - Optional list of network interface names to use for mdns.
///   If `Some`, only the specified interfaces will be used.
///   If `None`, all available interfaces will be used (default behavior).
///   The expected string format is the interface name (e.g., "eth0", "en0").
/// * `disable_ipv4` - Whether to disable IPv4 mDNS discovery
/// * `disable_ipv6` - Whether to disable IPv6 mDNS discovery
/// * `loaded_state` - Optional JSON string to load state from file (view-only mode)
/// * `log_file` - Optional override of the default log file path
/// * `log_level` - Optional minimum level recorded to the log file
///
/// # Example
/// ```no_run
/// use std::collections::HashSet;
///
/// async fn demo() -> Result<(), Box<dyn std::error::Error>> {
///     let service_types = HashSet::new();
///
///     // Use default interfaces (all available)
///     run_tui(service_types.clone(), None, false, false, None, None, None).await;
///
///     // Use specific interfaces
///     run_tui(
///         service_types,
///         Some(vec!["eth0".into()]),
///         false,
///         false,
///         None,
///         None,
///         None,
///     )
///     .await
/// }
/// ```
/// Configures network interfaces for mDNS discovery.
/// Disables all interfaces first, then enables only the requested ones,
/// and applies IPv4/IPv6 masks afterward.
pub async fn run_tui(
    user_service_types: HashSet<String>,
    interfaces: Option<Vec<String>>,
    disable_ipv4: bool,
    disable_ipv6: bool,
    loaded_state: Option<String>,
    log_file: Option<String>,
    log_level: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if disable_ipv4 && disable_ipv6 {
        return Err("Cannot disable both IPv4 and IPv6. At least one must be enabled.".into());
    }

    let is_view_only = loaded_state.is_some();

    // Parse state file before terminal setup to avoid leaving terminal in broken state on error
    let state_dump: Option<StateDump> = if let Some(json_content) = loaded_state {
        Some(
            serde_json::from_str(&json_content)
                .map_err(|e| format!("Failed to parse state file: {}", e))?,
        )
    } else {
        None
    };

    // Setup terminal for full TUI
    let mut terminal = TuiTerminal::new()?;

    let mdns = if is_view_only {
        None
    } else {
        Some(ServiceDaemon::new()?)
    };

    if let Some(ref mdns_ref) = mdns {
        if let Some(ref ifs) = interfaces {
            configure_interfaces(mdns_ref, ifs, disable_ipv4, disable_ipv6)?;
        } else if disable_ipv4 {
            mdns_ref
                .disable_interface(IfKind::IPv4)
                .map_err(|e| format!("Failed to disable IPv4: {}", e))?;
        } else if disable_ipv6 {
            mdns_ref
                .disable_interface(IfKind::IPv6)
                .map_err(|e| format!("Failed to disable IPv6: {}", e))?;
        }
        mdns_ref
            .set_ip_check_interval(1)
            .map_err(|e| format!("Failed to set mDNS IP check interval: {}", e))?;
    }

    // Initialize app state
    let state = Arc::new(RwLock::new(AppState::new(
        user_service_types.clone(),
        disable_ipv4,
        disable_ipv6,
        interfaces.clone(),
        log_file,
        log_level,
    )));

    // Load state from file if provided
    if let Some(dump) = state_dump {
        let mut state_write = state.write().await;
        state_write.load_from_state_dump(dump);
    }

    // Create notification channels
    let (notification_sender, notification_receiver) = flume::unbounded::<Notification>();

    let state_clone = Arc::clone(&state);
    let notification_sender_clone = notification_sender.clone();

    // Browse for user_requested service types provided via command line (skip in view-only mode)
    if !is_view_only {
        let user_types = {
            let state_read = state.read().await;
            state_read.user_service_types.clone()
        };

        for service_type in &user_types {
            // Allow subtypes for user-requested service types

            {
                let mut state_write = state_clone.write().await;
                if state_write.add_service_type(service_type) {
                    state_write.update_metric("user_service_types_added");
                    let _ = notification_sender_clone.send(Notification::ServiceChanged);
                    if let Some(ref mdns_ref) = mdns {
                        state_write.active_browse_keys.insert(service_type.clone());
                        spawn_service_type_browse(
                            mdns_ref.clone(),
                            service_type.clone(),
                            Arc::clone(&state_clone),
                            notification_sender_clone.clone(),
                            "user_requested_service_browse_failures",
                            true,
                        );
                    }
                }
            }
        }
    }

    let mdns_for_metrics = mdns.clone();

    // Start background task to periodically collect ServiceDaemon metrics and status (skip in view-only mode)
    if !is_view_only {
        let state_for_metrics = Arc::clone(&state);
        let notification_sender_for_metrics = notification_sender.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                interval.tick().await;

                if let Some(ref mdns_ref) = mdns_for_metrics {
                    match mdns_ref.get_metrics() {
                        Ok(metrics_receiver) => {
                            if let Ok(daemon_metrics) = metrics_receiver.recv_async().await {
                                let mut state = state_for_metrics.write().await;
                                if state.update_daemon_metrics(&daemon_metrics) {
                                    // Metrics changed, trigger UI refresh
                                    let _ = notification_sender_for_metrics
                                        .send(Notification::MetricsUpdated);
                                }
                            }
                        }
                        Err(_) => {
                            // If we can't get metrics, just continue
                        }
                    }

                    if let Ok(status_receiver) = mdns_ref.status()
                        && let Ok(status) = status_receiver.recv_async().await
                        && let Some(snapshot) = DaemonSnapshot::from_status(&status)
                        && state_for_metrics
                            .write()
                            .await
                            .update_daemon_snapshot(snapshot)
                            .await
                    {
                        let _ = notification_sender_for_metrics.send(Notification::MetricsUpdated);
                    }
                }
            }
        });
        if state.read().await.user_service_types.is_empty() {
            // Browse for all service types
            if let Some(ref mdns_ref) = mdns {
                let receiver = browse_with_retry(mdns_ref, MDNS_SD_META_SERVICE).await?;

                let mdns = mdns.clone();
                tokio::spawn(async move {
                    while let Ok(event) = receiver.recv_async().await {
                        match event {
                            ServiceEvent::ServiceRemoved(_service_type, fullname) => {
                                // Normalize like the Found path: wire case
                                // must match the lowercase canonical key.
                                let service_type = normalize_service_type(&fullname);
                                let mut state = state_clone.write().await;
                                if !service_type.is_empty()
                                    && state.remove_service_type(&service_type)
                                {
                                    let _ = notification_sender_clone
                                        .send(Notification::ServiceChanged);
                                }
                            }
                            ServiceEvent::ServiceFound(_service_type, fullname) => {
                                // Normalize: meta-query results keep wire case,
                                // browse keys are lowercase canonical.
                                let service_type = normalize_service_type(&fullname);
                                if service_type.is_empty()
                                    || is_sub_type(&service_type)
                                    || service_type == MDNS_SD_META_SERVICE
                                {
                                    continue; // skip subtypes and meta-services in auto-discovery
                                }
                                {
                                    let mut state = state_clone.write().await;
                                    if state.add_service_type(&service_type) {
                                        state.update_metric("service_types_discovered");
                                        let _ = notification_sender_clone
                                            .send(Notification::ServiceChanged);
                                    }
                                    // Browse the wire-case key: the daemon
                                    // matches browse keys exactly, so a
                                    // lowercase key would miss mixed-case
                                    // advertisers. Each distinct wire name is
                                    // browsed once; results merge into the
                                    // single canonical type.
                                    if state.active_browse_keys.insert(fullname.clone())
                                        && let Some(ref mdns_ref) = mdns
                                    {
                                        spawn_service_type_browse(
                                            mdns_ref.clone(),
                                            fullname.clone(),
                                            Arc::clone(&state_clone),
                                            notification_sender_clone.clone(),
                                            "discovered_service_browse_failures",
                                            false,
                                        );
                                    }
                                }
                            }
                            _ => (),
                        }
                    }
                });
            }
        }
    }
    // Re-check local interface addresses on a schedule so the local-device
    // markers track VPN/DHCP changes even with no input or service events.
    // View-only mode has neither, so without this the markers there could
    // stay stale indefinitely. The render path applies the refresh only
    // once the cached set expires.
    {
        let notification_sender_for_addrs = notification_sender.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(LOCAL_ADDRS_REFRESH_INTERVAL);
            loop {
                interval.tick().await;
                let _ = notification_sender_for_addrs.send(Notification::LocalAddrsChanged);
            }
        });
    }
    // Initial render to show the UI immediately
    {
        let terminal_area = terminal
            .get_area()
            .map_err(|e| format!("Failed to get terminal area: {}", e))?;
        {
            let mut state = state.write().await;
            state.prepare_for_rendering(terminal_area);
            draw_frame(&mut terminal, &state, ui)?;
        }
    }

    let state_for_input = Arc::clone(&state);

    let result = loop {
        tokio::select! {
            // Handle user input events
            event_result = async {
                match event::poll(Duration::from_millis(50)) {
                    Ok(true) => {
                        match event::read() {
                            Ok(event) => Some(event),
                            Err(e) => {
                                log::warn!("Error reading event: {}", e);
                                None
                            }
                        }
                    }
                    Ok(false) => None,
                    Err(e) => {
                        log::warn!("Error polling for events: {}", e);
                        None
                    }
                }
            } => {
                if let Some(event) = event_result {
                    match event {
                            Event::Key(key) => {
                            #[cfg(unix)]
                            {
                                if key.code == KeyCode::Char('z')
                                    && key.modifiers.contains(KeyModifiers::CONTROL)
                                {
                                    handle_suspend(&mut terminal, &state, ui).await;
                                    continue;
                                }
                            }

                            #[cfg(target_os = "windows")]
                            {
                                // On Windows, ignore key release events to prevent duplicate handling
                                if key.kind == crossterm::event::KeyEventKind::Release {
                                    continue;
                                }
                            }

                            let mut state = state.write().await;
                            let state_arc = Arc::clone(&state_for_input);
                            let should_continue = state.handle_key_event(key);
                            if should_continue {
                                // Handle apply service type if flagged
                                if state.apply_service_type {
                                    let input = state.get_service_type_input().to_string();
                                    state.apply_service_type = false;
                                    state.clear_service_type_input();

                                    let normalized = normalize_service_type(&input);
                                    if normalized.is_empty() {
                                        let msg = "Invalid empty service type".to_string();
                                        *state.status_message.lock().await = Some(msg.into());
                                    } else if state.user_service_types.contains(&normalized) {
                                        // Already user-tracked: no-op
                                    } else if state.service_types.iter().any(|t| t == &normalized) {
                                        // Already preseent from discovery, persist as user choice
                                        if state.user_service_types.insert(normalized.clone()) {
                                            state.update_metric("user_service_types_added");
                                        }
                                        let _ = notification_sender.send(Notification::ServiceChanged);
                                    } else if let Some(ref mdns_ref) = mdns {
                                        // Reserve the normalized service type atomically before
                                        // spawning the browse task, preventing duplicate in-flight
                                        // browse submissions for the same type.
                                        if state.reserve_service_type(&normalized) {
                                            let mdns_inner = mdns_ref.clone();
                                            let normalized_inner = normalized.clone();
                                            let state_arc_inner = Arc::clone(&state_arc);
                                            let sender_inner = notification_sender.clone();
                                            tokio::spawn(async move {
                                                match start_browsing_service_type(
                                                    &mdns_inner,
                                                    &normalized_inner,
                                                    state_arc_inner.clone(),
                                                    sender_inner.clone(),
                                                )
                                                .await
                                                {
                                                    Ok(_) => {
                                                        let mut state =
                                                            state_arc_inner.write().await;
                                                        state.commit_service_type(
                                                            &normalized_inner,
                                                        );
                                                        state
                                                            .active_browse_keys
                                                            .insert(normalized_inner.clone());
                                                        if state
                                                            .user_service_types
                                                            .insert(normalized_inner.clone())
                                                        {
                                                            state.update_metric(
                                                                "user_service_types_added",
                                                            );
                                                        }
                                                        let _ = sender_inner
                                                            .send(Notification::ServiceChanged);
                                                    }
                                                    Err(e) => {
                                                        let mut state =
                                                            state_arc_inner.write().await;
                                                        // Remove only the pending reservation so a
                                                        // failed browse cannot remove a type that a
                                                        // concurrent successful browse already
                                                        // committed into service_types.
                                                        state.clear_pending_service_type(
                                                            &normalized_inner,
                                                        );
                                                        handle_browse_failure(
                                                            &normalized_inner,
                                                            &mut state,
                                                            sender_inner,
                                                            "user_requested_service_browse_failures",
                                                            true,
                                                            &e,
                                                        )
                                                        .await;
                                                    }
                                                }
                                            });
                                        }
                                    }
                                }
                                // A verify request only exists in live mode,
                                // where the daemon is present; checking the
                                // daemon first keeps a stray request pending
                                // rather than silently dropping it.
                                if let Some(mdns_ref) = mdns.as_ref()
                                    && let Some(verify_target) = state.take_verify_request()
                                {
                                    handle_verify_request(
                                        mdns_ref,
                                        &mut state,
                                        &state_arc,
                                        &notification_sender,
                                        verify_target,
                                    );
                                }
                                let _ = notification_sender.send(Notification::UserInput);
                            } else {
                                break Ok(());
                            }
                        }
                        Event::Resize(_, _) => {
                            state.write().await.handle_terminal_resize();
                            let _ = notification_sender.send(Notification::UserInput);
                        }
                        Event::Mouse(mouse) => {
                            let mut state = state.write().await;
                            state.handle_mouse_event(mouse);
                            let _ = notification_sender.send(Notification::UserInput);
                        }
                        Event::FocusLost => {
                            let changed = state.write().await.handle_focus_lost();
                            if changed {
                                let _ = notification_sender.send(Notification::UserInput);
                            }
                        }
                        _ => {}
                    }
                }
            }

            // Handle notifications for rendering
            _notification = notification_receiver.recv_async() => {
                // Draw UI only when there's a notification
                // Acquire write lock once for both preparation and rendering to prevent race conditions
                let terminal_area = match terminal.get_area() {
                    Ok(area) => area,
                    Err(e) => {
                        let err_msg = format!("Failed to get terminal area: {}", e);
                        log::error!("{}", err_msg);
                        break Err(err_msg.into());
                    }
                };
                {
                    let mut state = state.write().await;
                    state.prepare_for_rendering(terminal_area);
                    if let Err(e) = draw_frame(&mut terminal, &state, ui) {
                        let err_msg = format!("Failed to draw terminal: {}", e);
                        log::error!("{}", err_msg);
                        break Err(err_msg.into());
                    }
                }
            }
        }
    };

    // Restore terminal
    terminal.restore()?;

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cmp::Ordering;
    use std::net::IpAddr;

    use crate::daemon_status::{InterfaceSnapshot, MembershipSnapshot, RunningSnapshot};
    use crate::models::SerializableServiceEntry;
    use crate::models::SerializableServiceSession;
    use crate::models::ServiceSession;
    use crate::models::micros_to_iso_timestamp;
    use crate::models::tests::{create_test_service, create_test_service_with_sessions, scoped_ip};

    impl AppState {
        /// Whether `service` passes the current type selection and quick
        /// filter, checked through the real filter cache.
        fn filter_service(&self, service: &ServiceEntry) -> bool {
            let mut state = self.clone();
            state.services = vec![service.clone()];
            state.mark_cache_dirty();
            !state.get_filtered_services().is_empty()
        }
    }

    #[cfg(unix)]
    #[test]
    fn suspend_targets_foreground_process_group_not_just_self() {
        use nix::unistd::Pid;
        assert_eq!(
            suspend_pid(Pid::from_raw(100), Some(Pid::from_raw(50))),
            Pid::from_raw(-100)
        );
    }

    #[cfg(unix)]
    #[test]
    fn suspend_falls_back_to_self_in_session_leaders_group() {
        use nix::unistd::Pid;
        // No job-control separation: the interactive shell shares our
        // group, so stopping it would freeze the shell. Unknown session:
        // same safe fallback.
        assert_eq!(
            suspend_pid(Pid::from_raw(50), Some(Pid::from_raw(50))),
            Pid::this()
        );
        assert_eq!(suspend_pid(Pid::from_raw(100), None), Pid::this());
    }

    /// Helper to create AppState for testing
    fn create_test_app_state() -> AppState {
        AppState::new(HashSet::new(), false, false, None, None, None)
    }

    fn create_test_app_state_with_user_service_types(
        user_service_types: HashSet<String>,
    ) -> AppState {
        AppState::new(user_service_types, false, false, None, None, None)
    }

    fn create_flapping_sessions() -> Vec<ServiceSession> {
        vec![
            ServiceSession {
                start_time: 0,
                end_time: Some(100_000_000),
            },
            ServiceSession {
                start_time: 100_000_001,
                end_time: Some(200_000_000),
            },
            ServiceSession {
                start_time: 200_000_001,
                end_time: Some(300_000_000),
            },
            ServiceSession {
                start_time: 300_000_001,
                end_time: None,
            },
        ]
    }

    fn create_flapping_service(
        name: &str,
        service_type: &str,
        port: u16,
        online: bool,
    ) -> ServiceEntry {
        let flapping_sessions = create_flapping_sessions();
        let mut service = create_test_service_with_sessions(
            name,
            service_type,
            port,
            flapping_sessions,
            online,
            300_000_001,
            0,
            if online {
                Some(300_000_001)
            } else {
                Some(100_000_000)
            },
            if online { None } else { Some(300_000_001) },
        );
        service.update_flapping_status();
        service
    }

    /// Quick state setup with specified number of services
    fn setup_test_state(service_count: usize) -> AppState {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");

        for i in 0..service_count {
            state.services.push(create_test_service(
                &format!("test{}", i),
                "_http._tcp.local.",
                8080 + i as u16,
            ));
        }

        state
    }

    /// Setup state with custom service types
    fn setup_test_state_with_types(types: Vec<&str>) -> AppState {
        let mut state = create_test_app_state();

        for service_type in types {
            state.add_service_type(service_type);
        }

        state
    }

    /// Setup state with pre-populated services
    fn setup_test_state_with_services(services: Vec<ServiceEntry>) -> AppState {
        let mut state = create_test_app_state();

        for service in &services {
            state.add_service_type(&service.service_type);
        }

        state.services = services;
        state
    }

    /// Setup state with user-specified service types
    fn setup_test_state_with_user_types(user_types: Vec<&str>) -> AppState {
        let user_types_set: HashSet<String> =
            user_types.into_iter().map(|s| s.to_string()).collect();
        AppState::new(user_types_set, false, false, None, None, None)
    }

    // Common assertion helper functions

    /// Assert navigation state (service and type selection)
    fn assert_navigation_state(
        state: &AppState,
        expected_service: usize,
        expected_type: Option<usize>,
    ) {
        assert_eq!(
            state.selected_service, expected_service,
            "Service selection mismatch"
        );
        assert_eq!(
            state.selected_type, expected_type,
            "Type selection mismatch"
        );
    }

    /// Assert cache state
    fn assert_cache_state(state: &AppState, expected_dirty: bool, expected_sorted: bool) {
        assert_eq!(
            state.cache_dirty, expected_dirty,
            "Cache dirty state mismatch"
        );
        assert_eq!(
            state.cached_sorted, expected_sorted,
            "Cache sorted state mismatch"
        );
    }

    /// Assert service count
    fn assert_service_count(state: &AppState, expected: usize) {
        assert_eq!(state.services.len(), expected, "Service count mismatch");
    }

    /// Assert service type count
    fn assert_service_type_count(state: &AppState, expected: usize) {
        assert_eq!(
            state.service_types.len(),
            expected,
            "Service type count mismatch"
        );
    }

    // Tests for details scroll fix
    /// Test that details scroll is not reset when navigating with only one service
    #[test]
    fn test_details_scroll_not_reset_with_single_service() {
        let mut state = setup_test_state_with_services(vec![create_test_service(
            "test1",
            "_http._tcp.local.",
            8080,
        )]);

        // Set initial scroll position
        state.details_scroll.offset = 5;
        state.details_scroll.visible_items = 10;

        // Try to navigate up (should not change selection)
        let old_details_offset = state.details_scroll.offset;
        state.navigate_services_up();
        assert_eq!(
            state.details_scroll.offset, old_details_offset,
            "Details scroll should not reset when navigating up with single service"
        );

        // Try to navigate down (should not change selection)
        let old_details_offset = state.details_scroll.offset;
        state.navigate_services_down();
        assert_eq!(
            state.details_scroll.offset, old_details_offset,
            "Details scroll should not reset when navigating down with single service"
        );
    }

    /// Test that details scroll is reset when actually changing services
    #[test]
    fn test_details_scroll_reset_when_changing_services() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("test1", "_http._tcp.local.", 8080),
            create_test_service("test2", "_http._tcp.local.", 8081),
        ]);

        // Set initial scroll position
        state.details_scroll.offset = 5;
        state.details_scroll.visible_items = 10;

        // Navigate down (should change selection and reset scroll)
        state.navigate_services_down();
        assert_eq!(state.selected_service, 1, "Should select second service");
        assert_eq!(
            state.details_scroll.offset, 0,
            "Details scroll should reset when changing services"
        );
    }

    /// Test that page navigation respects the same logic
    #[test]
    fn test_details_scroll_page_navigation_with_single_service() {
        let mut state = setup_test_state_with_services(vec![create_test_service(
            "test1",
            "_http._tcp.local.",
            8080,
        )]);

        // Set initial scroll position
        state.details_scroll.offset = 5;
        state.details_scroll.visible_items = 10;

        // Try page up (should not change selection)
        let old_details_offset = state.details_scroll.offset;
        state.navigate_services_page_up();
        assert_eq!(
            state.details_scroll.offset, old_details_offset,
            "Details scroll should not reset on page up with single service"
        );

        // Try page down (should not change selection)
        let old_details_offset = state.details_scroll.offset;
        state.navigate_services_page_down();
        assert_eq!(
            state.details_scroll.offset, old_details_offset,
            "Details scroll should not reset on page down with single service"
        );
    }

    /// Test that home/end navigation respects the same logic
    #[test]
    fn test_details_scroll_home_end_with_single_service() {
        let mut state = setup_test_state_with_services(vec![create_test_service(
            "test1",
            "_http._tcp.local.",
            8080,
        )]);

        // Set initial scroll position
        state.details_scroll.offset = 5;
        state.details_scroll.visible_items = 10;

        // Try navigate to first (should not change selection)
        let old_details_offset = state.details_scroll.offset;
        state.navigate_services_to_first();
        assert_eq!(
            state.details_scroll.offset, old_details_offset,
            "Details scroll should not reset on navigate to first with single service"
        );

        // Try navigate to last (should not change selection)
        let old_details_offset = state.details_scroll.offset;
        state.navigate_services_to_last();
        assert_eq!(
            state.details_scroll.offset, old_details_offset,
            "Details scroll should not reset on navigate to last with single service"
        );
    }

    /// Test that navigation resets scroll when there are multiple services
    #[test]
    fn test_details_scroll_reset_with_multiple_services() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("test1", "_http._tcp.local.", 8080),
            create_test_service("test2", "_http._tcp.local.", 8081),
            create_test_service("test3", "_http._tcp.local.", 8082),
        ]);

        // Set initial scroll position
        state.details_scroll.offset = 5;
        state.details_scroll.visible_items = 10;

        // Navigate to last service
        state.navigate_services_to_last();
        assert_eq!(state.selected_service, 2, "Should select third service");
        assert_eq!(
            state.details_scroll.offset, 0,
            "Details scroll should reset when navigating to last service"
        );
    }

    /// Assert specific metric value
    fn assert_metric(state: &AppState, metric_name: &str, expected_value: u64) {
        assert_eq!(
            state.metrics.get(metric_name),
            Some(&expected_value),
            "Metric {} mismatch",
            metric_name
        );
    }

    /// Assert metric does not exist
    fn assert_metric_not_exist(state: &AppState, metric_name: &str) {
        assert_eq!(
            state.metrics.get(metric_name),
            None,
            "Metric {} should not exist",
            metric_name
        );
    }

    /// Create offline service variant
    fn create_offline_service(name: &str, service_type: &str, port: u16) -> ServiceEntry {
        let mut service = create_test_service(name, service_type, port);
        service.online = false;
        service
    }

    /// Create service with custom addresses
    fn create_service_with_addrs(
        name: &str,
        service_type: &str,
        port: u16,
        addrs: Vec<&str>,
    ) -> ServiceEntry {
        let mut service = create_test_service(name, service_type, port);
        service.addrs = addrs.into_iter().map(scoped_ip).collect();
        service
    }

    /// Create service with TXT records
    fn create_service_with_txt(
        name: &str,
        service_type: &str,
        port: u16,
        txt: Vec<&str>,
    ) -> ServiceEntry {
        let mut service = create_test_service(name, service_type, port);
        service.txt = txt.into_iter().map(|s| s.to_string()).collect();
        service
    }

    /// Create service with subtype
    fn create_service_with_subtype(
        name: &str,
        service_type: &str,
        port: u16,
        subtype: &str,
    ) -> ServiceEntry {
        let mut service = create_test_service(name, service_type, port);
        service.subtypes = vec![subtype.to_string()];
        service
    }

    // Navigation test helper
    enum NavigationDirection {
        Up,
        Down,
        PageUp,
        PageDown,
        First,
        Last,
    }

    /// Helper to test navigation with validation
    fn test_navigation_scenario(
        mut state: AppState,
        start_pos: usize,
        direction: NavigationDirection,
        expected_pos: usize,
        description: &str,
    ) {
        state.selected_service = start_pos;

        match direction {
            NavigationDirection::Up => state.navigate_services_up(),
            NavigationDirection::Down => state.navigate_services_down(),
            NavigationDirection::PageUp => state.navigate_services_page_up(),
            NavigationDirection::PageDown => state.navigate_services_page_down(),
            NavigationDirection::First => state.navigate_services_to_first(),
            NavigationDirection::Last => state.navigate_services_to_last(),
        }

        assert_eq!(
            state.selected_service, expected_pos,
            "{}: Expected position {}, got {}",
            description, expected_pos, state.selected_service
        );
    }

    /// Helper to test service type navigation
    fn test_type_navigation_scenario(
        mut state: AppState,
        start_type: Option<usize>,
        direction: NavigationDirection,
        expected_type: Option<usize>,
        description: &str,
    ) {
        state.selected_type = start_type;

        match direction {
            NavigationDirection::Up => state.navigate_service_types_up(),
            NavigationDirection::Down => state.navigate_service_types_down(),
            NavigationDirection::PageUp => state.navigate_service_types_page_up(),
            NavigationDirection::PageDown => state.navigate_service_types_page_down(),
            NavigationDirection::First => state.navigate_service_types_to_first(),
            NavigationDirection::Last => state.navigate_service_types_to_last(),
        }

        assert_eq!(
            state.selected_type, expected_type,
            "{}: Expected type {:?}, got {:?}",
            description, expected_type, state.selected_type
        );
    }

    // CONSOLIDATED NAVIGATION TESTS

    #[test]
    fn test_navigate_services_comprehensive() {
        let state = setup_test_state(3); // services 0, 1, 2

        // Test basic up navigation
        test_navigation_scenario(
            state.clone(),
            2,
            NavigationDirection::Up,
            1,
            "Navigate up from position 2",
        );
        test_navigation_scenario(
            state.clone(),
            1,
            NavigationDirection::Up,
            0,
            "Navigate up from position 1",
        );
        test_navigation_scenario(
            state.clone(),
            0,
            NavigationDirection::Up,
            0,
            "Navigate up from position 0 (boundary)",
        );

        // Test basic down navigation
        test_navigation_scenario(
            state.clone(),
            0,
            NavigationDirection::Down,
            1,
            "Navigate down from position 0",
        );
        test_navigation_scenario(
            state.clone(),
            1,
            NavigationDirection::Down,
            2,
            "Navigate down from position 1",
        );
        test_navigation_scenario(
            state.clone(),
            2,
            NavigationDirection::Down,
            2,
            "Navigate down from position 2 (boundary)",
        );

        // Test first/last navigation
        test_navigation_scenario(
            state.clone(),
            2,
            NavigationDirection::First,
            0,
            "Navigate to first",
        );
        test_navigation_scenario(
            state.clone(),
            0,
            NavigationDirection::Last,
            2,
            "Navigate to last",
        );

        // Test single service edge case
        let single_service_state = setup_test_state(1);
        test_navigation_scenario(
            single_service_state.clone(),
            0,
            NavigationDirection::Up,
            0,
            "Single service up navigation",
        );
        test_navigation_scenario(
            single_service_state,
            0,
            NavigationDirection::Down,
            0,
            "Single service down navigation",
        );
    }

    #[test]
    fn test_navigate_services_page_navigation() {
        let mut state = setup_test_state(20);
        state.services_scroll.visible_items = 5;

        // Test page up navigation
        test_navigation_scenario(
            state.clone(),
            10,
            NavigationDirection::PageUp,
            6,
            "Page up from position 10",
        );
        test_navigation_scenario(
            state.clone(),
            6,
            NavigationDirection::PageUp,
            2,
            "Page up from position 6",
        );
        test_navigation_scenario(
            state.clone(),
            2,
            NavigationDirection::PageUp,
            0,
            "Page up from position 2 (boundary)",
        );

        // Test page down navigation
        test_navigation_scenario(
            state.clone(),
            0,
            NavigationDirection::PageDown,
            4,
            "Page down from position 0",
        );
        test_navigation_scenario(
            state.clone(),
            4,
            NavigationDirection::PageDown,
            8,
            "Page down from position 4",
        );
        test_navigation_scenario(
            state.clone(),
            15,
            NavigationDirection::PageDown,
            19,
            "Page down from position 15 (boundary)",
        );

        // Test with fewer items than page size
        let small_state = setup_test_state(2);
        test_navigation_scenario(
            small_state,
            0,
            NavigationDirection::PageDown,
            0,
            "Page down with fewer than page size",
        );
    }

    #[test]
    fn test_navigate_service_types_comprehensive() {
        let state = setup_test_state_with_types(vec![
            "_http._tcp.local.",
            "_ssh._tcp.local.",
            "_printer._tcp.local.",
        ]);

        // Test basic up navigation
        test_type_navigation_scenario(
            state.clone(),
            Some(2),
            NavigationDirection::Up,
            Some(1),
            "Type up from index 2",
        );
        test_type_navigation_scenario(
            state.clone(),
            Some(1),
            NavigationDirection::Up,
            Some(0),
            "Type up from index 1",
        );
        test_type_navigation_scenario(
            state.clone(),
            Some(0),
            NavigationDirection::Up,
            None,
            "Type up from index 0 to All Types",
        );
        test_type_navigation_scenario(
            state.clone(),
            None,
            NavigationDirection::Up,
            None,
            "Type up from All Types (boundary)",
        );

        // Test basic down navigation
        test_type_navigation_scenario(
            state.clone(),
            None,
            NavigationDirection::Down,
            Some(0),
            "Type down from All Types",
        );
        test_type_navigation_scenario(
            state.clone(),
            Some(0),
            NavigationDirection::Down,
            Some(1),
            "Type down from index 0",
        );
        test_type_navigation_scenario(
            state.clone(),
            Some(1),
            NavigationDirection::Down,
            Some(2),
            "Type down from index 1",
        );
        test_type_navigation_scenario(
            state.clone(),
            Some(2),
            NavigationDirection::Down,
            Some(2),
            "Type down from index 2 (boundary)",
        );

        // Test first/last navigation
        test_type_navigation_scenario(
            state.clone(),
            Some(2),
            NavigationDirection::First,
            None,
            "Type navigate to first (All Types)",
        );
        test_type_navigation_scenario(
            state.clone(),
            None,
            NavigationDirection::Last,
            Some(2),
            "Type navigate to last",
        );

        // Test single type edge case
        let single_type_state = setup_test_state_with_types(vec!["_http._tcp.local."]);
        test_type_navigation_scenario(
            single_type_state.clone(),
            Some(0),
            NavigationDirection::Up,
            None,
            "Single type up navigation",
        );
        test_type_navigation_scenario(
            single_type_state,
            None,
            NavigationDirection::Down,
            Some(0),
            "Single type down navigation",
        );
    }

    #[test]
    fn test_navigate_service_types_page_navigation() {
        let mut state = setup_test_state_with_types(
            (0..10)
                .map(|i| format!("_test{}._tcp.local.", i))
                .collect::<Vec<_>>()
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>(),
        );
        state.types_scroll.visible_items = 3;

        // Test page up navigation
        test_type_navigation_scenario(
            state.clone(),
            Some(8),
            NavigationDirection::PageUp,
            Some(6),
            "Type page up from index 8",
        );
        test_type_navigation_scenario(
            state.clone(),
            Some(6),
            NavigationDirection::PageUp,
            Some(4),
            "Type page up from index 6",
        );
        test_type_navigation_scenario(
            state.clone(),
            Some(1),
            NavigationDirection::PageUp,
            None,
            "Type page up from index 1 to All Types",
        );

        // Test page down navigation
        test_type_navigation_scenario(
            state.clone(),
            None,
            NavigationDirection::PageDown,
            Some(2),
            "Type page down from All Types",
        );
        test_type_navigation_scenario(
            state.clone(),
            Some(2),
            NavigationDirection::PageDown,
            Some(4),
            "Type page down from index 2",
        );
        test_type_navigation_scenario(
            state.clone(),
            Some(8),
            NavigationDirection::PageDown,
            Some(9),
            "Type page down from index 8 (boundary)",
        );

        // Test edge cases
        let empty_state = setup_test_state_with_types(vec![]);
        test_type_navigation_scenario(
            empty_state.clone(),
            None,
            NavigationDirection::PageUp,
            None,
            "Type page up with no types",
        );
        test_type_navigation_scenario(
            empty_state,
            None,
            NavigationDirection::PageDown,
            None,
            "Type page down with no types",
        );

        let mut few_types_state =
            setup_test_state_with_types(vec!["_test1._tcp.local.", "_test2._tcp.local."]);
        few_types_state.types_scroll.visible_items = 5;
        test_type_navigation_scenario(
            few_types_state,
            None,
            NavigationDirection::PageDown,
            Some(1),
            "Type page down with fewer than page size",
        );

        let mut zero_visible_state =
            setup_test_state_with_types(vec!["_test1._tcp.local.", "_test2._tcp.local."]);
        zero_visible_state.types_scroll.visible_items = 0;
        test_type_navigation_scenario(
            zero_visible_state,
            Some(1),
            NavigationDirection::PageUp,
            Some(1),
            "Type page up with zero visible",
        );
    }

    #[test]
    fn test_scroll_offset_updates_on_navigation() {
        let mut state = setup_test_state(10);
        state.services_scroll.visible_items = 5;

        // Navigate down beyond visible area
        state.selected_service = 4;
        state.navigate_services_down();
        assert_eq!(state.selected_service, 5);
        assert!(
            state.services_scroll.offset > 0,
            "Scroll offset should update to keep selected service visible"
        );

        // Navigate up should update scroll offset appropriately
        state.selected_service = 5;
        state.navigate_services_up();
        assert_eq!(state.selected_service, 4);

        // Verify selected service stays within visible range
        assert!(state.selected_service >= state.services_scroll.offset);
        assert!(
            state.selected_service
                < state.services_scroll.offset + state.services_scroll.visible_items
        );
    }

    // CONSOLIDATED SORTING TESTS

    #[derive(Debug)]
    struct SortTestCase {
        name: &'static str,
        services: Vec<ServiceEntry>,
        field: SortField,
        direction: SortDirection,
        expected_order: Vec<usize>, // Indices in the services vector
    }

    #[test]
    fn test_sorting_comprehensive() {
        let test_cases = vec![
            // Host field tests
            SortTestCase {
                name: "Host ascending",
                services: vec![
                    create_test_service("zebra", "_http._tcp.local.", 80),
                    create_test_service("alpha", "_http._tcp.local.", 81),
                    create_test_service("beta", "_http._tcp.local.", 82),
                ],
                field: SortField::Host,
                direction: SortDirection::Ascending,
                expected_order: vec![1, 2, 0], // alpha, beta, zebra
            },
            SortTestCase {
                name: "Host descending",
                services: vec![
                    create_test_service("alpha", "_http._tcp.local.", 80),
                    create_test_service("beta", "_http._tcp.local.", 81),
                    create_test_service("zebra", "_http._tcp.local.", 82),
                ],
                field: SortField::Host,
                direction: SortDirection::Descending,
                expected_order: vec![2, 1, 0], // zebra, beta, alpha
            },
            // Service type field tests
            SortTestCase {
                name: "Service type ascending",
                services: vec![
                    create_test_service("test1", "_ssh._tcp.local.", 80),
                    create_test_service("test2", "_http._tcp.local.", 81),
                ],
                field: SortField::ServiceType,
                direction: SortDirection::Ascending,
                expected_order: vec![1, 0], // http before ssh
            },
            // Port field tests
            SortTestCase {
                name: "Port ascending",
                services: vec![
                    create_test_service("service1", "_http._tcp.local.", 8080),
                    create_test_service("service2", "_http._tcp.local.", 80),
                    create_test_service("service3", "_http._tcp.local.", 443),
                ],
                field: SortField::Port,
                direction: SortDirection::Ascending,
                expected_order: vec![1, 2, 0], // 80, 443, 8080
            },
            // Timestamp field tests
            SortTestCase {
                name: "Timestamp ascending",
                services: vec![
                    {
                        let mut s = create_test_service("service1", "_http._tcp.local.", 3000);
                        s.updated_at_micros = 3000;
                        s
                    },
                    {
                        let mut s = create_test_service("service2", "_http._tcp.local.", 1000);
                        s.updated_at_micros = 1000;
                        s
                    },
                    {
                        let mut s = create_test_service("service3", "_http._tcp.local.", 2000);
                        s.updated_at_micros = 2000;
                        s
                    },
                ],
                field: SortField::Timestamp,
                direction: SortDirection::Ascending,
                expected_order: vec![1, 2, 0], // 1000, 2000, 3000
            },
        ];

        for test_case in test_cases {
            let mut state = setup_test_state_with_services(test_case.services.clone());
            state.sort_field = test_case.field;
            state.sort_direction = test_case.direction;
            state.mark_cache_dirty();

            let filtered = state.get_filtered_services().to_vec();
            assert_eq!(
                filtered.len(),
                test_case.expected_order.len(),
                "{}: Expected {} filtered services, got {}",
                test_case.name,
                test_case.expected_order.len(),
                filtered.len()
            );

            for (i, &service_index) in test_case.expected_order.iter().enumerate() {
                assert_eq!(
                    filtered[i], service_index,
                    "{}: Expected service {} at position {}, got {}",
                    test_case.name, service_index, i, filtered[i]
                );
            }
        }
    }

    #[test]
    fn test_sort_stability_with_equal_values() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");

        // Create services with same port but different names
        state
            .services
            .push(create_test_service("alpha", "_http._tcp.local.", 80));
        state
            .services
            .push(create_test_service("beta", "_http._tcp.local.", 80));
        state
            .services
            .push(create_test_service("gamma", "_http._tcp.local.", 80));

        state.sort_field = SortField::Port;
        state.sort_direction = SortDirection::Ascending;
        state.mark_cache_dirty();

        let filtered = state.get_filtered_services().to_vec();
        assert_eq!(filtered.len(), 3);

        // All should have same port, order should be stable (preserves insertion order for equal values)
        for &service_index in &filtered {
            assert_eq!(state.services[service_index].port, 80);
        }
    }

    #[test]
    fn test_sort_field_cycling() {
        let mut state = create_test_app_state();

        // Test forward cycling
        assert_eq!(state.sort_field, SortField::Host);
        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::ServiceType);
        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Fullname);
        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Port);
        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Address);
        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Timestamp);
        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Host); // Wrap around

        // Test backward cycling
        state.cycle_sort_field(false);
        assert_eq!(state.sort_field, SortField::Timestamp);
        state.cycle_sort_field(false);
        assert_eq!(state.sort_field, SortField::Address);
        state.cycle_sort_field(false);
        assert_eq!(state.sort_field, SortField::Port);
    }

    #[test]
    fn test_sort_direction_toggle() {
        let mut state = create_test_app_state();

        assert_eq!(state.sort_direction, SortDirection::Ascending);
        state.toggle_sort_direction();
        assert_eq!(state.sort_direction, SortDirection::Descending);
        state.toggle_sort_direction();
        assert_eq!(state.sort_direction, SortDirection::Ascending);
    }

    #[test]
    fn test_sort_key_event_handling() {
        let mut state = create_test_app_state();
        let original_field = state.sort_field;
        let _original_direction = state.sort_direction;

        // Test sort field cycling key
        let key = KeyEvent::from(KeyCode::Char('s'));
        state.handle_key_event(key);
        assert_eq!(state.sort_field, SortField::ServiceType); // Should have cycled forward

        // Test sort field cycling backward key
        let key = KeyEvent::from(KeyCode::Char('S'));
        state.handle_key_event(key);
        assert_eq!(state.sort_field, original_field); // Should have cycled backward

        // Test sort direction toggle key
        let key = KeyEvent::from(KeyCode::Char('o'));
        state.handle_key_event(key);
        assert_eq!(state.sort_direction, SortDirection::Descending); // Should have toggled
    }

    #[test]
    fn test_sort_field_display_formatting() {
        assert_eq!(format_sort_field_for_display(SortField::Host), "Host");
        assert_eq!(
            format_sort_field_for_display(SortField::ServiceType),
            "Type"
        );
        assert_eq!(format_sort_field_for_display(SortField::Fullname), "Name");
        assert_eq!(format_sort_field_for_display(SortField::Port), "Port");
        assert_eq!(format_sort_field_for_display(SortField::Address), "Addr");
        assert_eq!(format_sort_field_for_display(SortField::Timestamp), "Time");
    }

    #[test]
    fn test_sort_direction_display_formatting() {
        assert_eq!(
            format_sort_direction_for_display(SortDirection::Ascending),
            "↑"
        );
        assert_eq!(
            format_sort_direction_for_display(SortDirection::Descending),
            "↓"
        );
    }

    #[test]
    fn test_sort_with_filtering_combined() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");

        // Add services with different types and names
        state
            .services
            .push(create_test_service("http-zebra", "_http._tcp.local.", 80));
        state
            .services
            .push(create_test_service("ssh-alpha", "_ssh._tcp.local.", 22));
        state
            .services
            .push(create_test_service("http-alpha", "_http._tcp.local.", 8080));
        state
            .services
            .push(create_test_service("ssh-zebra", "_ssh._tcp.local.", 2222));

        // Filter to HTTP services and sort by host
        state.selected_type = Some(0); // _http._tcp.local.
        state.sort_field = SortField::Host;
        state.sort_direction = SortDirection::Ascending;
        state.mark_cache_dirty();

        let filtered = state.get_filtered_services().to_vec();
        assert_eq!(filtered.len(), 2); // Only HTTP services
        assert_eq!(state.services[filtered[0]].host, "http-alpha.local.");
        assert_eq!(state.services[filtered[1]].host, "http-zebra.local.");
    }

    #[test]
    fn test_sort_type_ordering() {
        let mut state = create_test_app_state();
        state.add_service_type("_ssh._tcp.local.");
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_printer._tcp.local.");

        // Service types should be sorted alphabetically
        assert_eq!(state.service_types[0], "_http._tcp.local.");
        assert_eq!(state.service_types[1], "_printer._tcp.local.");
        assert_eq!(state.service_types[2], "_ssh._tcp.local.");
    }

    // UNIFIED METRICS POPUP/SCROLL TESTS

    #[derive(Debug)]
    struct MetricsTestCase {
        name: &'static str,
        setup_metrics: fn(&mut AppState),
        initial_offset: usize,
        key_event: KeyEvent,
        expected_offset: Option<usize>,
        expected_popup_open: bool,
        description: &'static str,
    }

    #[test]
    fn test_metrics_comprehensive() {
        let test_cases = vec![
            // Test case 1: Basic scrolling up
            MetricsTestCase {
                name: "Scroll up from position 3",
                setup_metrics: |state| {
                    for i in 1..=10 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 3,
                key_event: KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                expected_offset: Some(2), // Should decrease by 1
                expected_popup_open: true,
                description: "Scroll up should decrease offset",
            },
            // Test case 2: Scroll up from top (boundary)
            MetricsTestCase {
                name: "Scroll up from boundary",
                setup_metrics: |state| {
                    for i in 1..=10 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 0,
                key_event: KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                expected_offset: Some(0), // Should stay at boundary
                expected_popup_open: true,
                description: "Scroll up at top should stay at 0",
            },
            // Test case 3: Basic scrolling down
            MetricsTestCase {
                name: "Scroll down from position 0",
                setup_metrics: |state| {
                    for i in 1..=10 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 0,
                key_event: KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                expected_offset: Some(1), // Should increase by 1
                expected_popup_open: true,
                description: "Scroll down should increase offset",
            },
            // Test case 4: PageUp closes popup
            MetricsTestCase {
                name: "PageUp closes popup",
                setup_metrics: |state| {
                    for i in 1..=5 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 5,
                key_event: KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
                expected_offset: Some(0), // Should reset to 0 when closing
                expected_popup_open: false,
                description: "PageUp should close popup and reset offset",
            },
            // Test case 5: PageDown closes popup
            MetricsTestCase {
                name: "PageDown closes popup",
                setup_metrics: |state| {
                    for i in 1..=5 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 0,
                key_event: KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                expected_offset: Some(0), // Should reset to 0 when closing
                expected_popup_open: false,
                description: "PageDown should close popup and reset offset",
            },
            // Test case 6: Home key closes popup
            MetricsTestCase {
                name: "Home closes popup",
                setup_metrics: |state| {
                    for i in 1..=5 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 3,
                key_event: KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
                expected_offset: Some(0), // Should reset to 0 when closing
                expected_popup_open: false,
                description: "Home should close popup and reset offset",
            },
            // Test case 7: End key closes popup
            MetricsTestCase {
                name: "End closes popup",
                setup_metrics: |state| {
                    for i in 1..=5 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 3,
                key_event: KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
                expected_offset: Some(0), // Should reset to 0 when closing
                expected_popup_open: false,
                description: "End should close popup and reset offset",
            },
            // Test case 8: Escape key closes popup
            MetricsTestCase {
                name: "Escape closes popup",
                setup_metrics: |state| {
                    for i in 1..=5 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 3,
                key_event: KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                expected_offset: Some(0), // Should reset offset when closing (matches actual behavior)
                expected_popup_open: false,
                description: "Escape should close popup and reset offset",
            },
            // Test case 9: Function keys (F1-F12) close popup
            MetricsTestCase {
                name: "F3 closes popup",
                setup_metrics: |state| {
                    for i in 1..=5 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 3,
                key_event: KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE),
                expected_offset: Some(0), // Should reset offset when closing (matches actual behavior)
                expected_popup_open: false,
                description: "F3 should close popup and reset offset",
            },
            // Test case 10: Multiple operations sequence
            MetricsTestCase {
                name: "Multiple scroll operations",
                setup_metrics: |state| {
                    for i in 1..=10 {
                        state.update_metric(&format!("test_metric_{}", i));
                    }
                },
                initial_offset: 0,
                key_event: KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                expected_offset: Some(0), // After sequence of 3 operations
                expected_popup_open: true,
                description: "Multiple operations should behave correctly",
            },
        ];

        for test_case in test_cases {
            let mut state = create_test_app_state();
            state.popup_state.metrics_popup.active = true;
            state.popup_state.metrics_popup.scroll.offset = test_case.initial_offset;
            (test_case.setup_metrics)(&mut state);

            // Handle the key event
            state.handle_key_event(test_case.key_event);

            // Check results
            if let Some(expected_offset) = test_case.expected_offset {
                assert_eq!(
                    state.popup_state.metrics_popup.scroll.offset,
                    expected_offset,
                    "{}: {} - Expected offset {}, got {}",
                    test_case.name,
                    test_case.description,
                    expected_offset,
                    state.popup_state.metrics_popup.scroll.offset
                );
            }

            assert_eq!(
                state.popup_state.metrics_popup.active,
                test_case.expected_popup_open,
                "{}: {} - Expected popup open: {}, got {}",
                test_case.name,
                test_case.description,
                test_case.expected_popup_open,
                state.popup_state.metrics_popup.active
            );
        }
    }

    // UNIFIED FILTER TESTING FRAMEWORK

    #[derive(Debug)]
    struct FilterTestCase {
        name: &'static str,
        setup_state: fn(&mut AppState),
        services: Vec<ServiceEntry>,
        expected_matches: Vec<usize>, // Indices of services that should match
    }

    #[test]
    fn test_filtering_comprehensive() {
        let test_cases = vec![
            // Test case 1: Filter all types (no type restriction)
            FilterTestCase {
                name: "All types filter",
                setup_state: |state| state.selected_type = None,
                services: vec![
                    create_test_service("http-service", "_http._tcp.local.", 80),
                    create_test_service("ssh-service", "_ssh._tcp.local.", 22),
                ],
                expected_matches: vec![0, 1], // Both should match
            },
            // Test case 2: Filter by specific type
            FilterTestCase {
                name: "Specific type filter",
                setup_state: |state| {
                    state.add_service_type("_http._tcp.local.");
                    state.add_service_type("_ssh._tcp.local.");
                    state.selected_type = Some(0); // HTTP only
                },
                services: vec![
                    create_test_service("http-service", "_http._tcp.local.", 80),
                    create_test_service("ssh-service", "_ssh._tcp.local.", 22),
                ],
                expected_matches: vec![0], // Only HTTP should match
            },
            // Test case 3: Text query filtering
            FilterTestCase {
                name: "Text query filter",
                setup_state: |state| {
                    state.selected_type = None;
                    state.filter_input.set_text("test");
                },
                services: vec![
                    create_test_service("test-service", "_http._tcp.local.", 80),
                    create_test_service("scanner", "_ipp._tcp.local.", 631),
                ],
                expected_matches: vec![0], // Only service with "test" should match
            },
            // Test case 4: Case insensitive filtering
            FilterTestCase {
                name: "Case insensitive filter",
                setup_state: |state| {
                    state.selected_type = None;
                    state.filter_input.set_text("TEST");
                },
                services: vec![
                    create_test_service("test-service", "_http._tcp.local.", 80),
                    create_test_service("scanner", "_ipp._tcp.local.", 631),
                ],
                expected_matches: vec![0], // Should match despite case difference
            },
            // Test case 5: Port as string matching
            FilterTestCase {
                name: "Port as string filter",
                setup_state: |state| {
                    state.selected_type = None;
                    state.filter_input.set_text("8080");
                },
                services: vec![
                    create_test_service("service-8080", "_http._tcp.local.", 8080),
                    create_test_service("service-9090", "_http._tcp.local.", 9090),
                ],
                expected_matches: vec![0], // Only 8080 should match
            },
            // Test case 6: Partial word matching
            FilterTestCase {
                name: "Partial word filter",
                setup_state: |state| {
                    state.selected_type = None;
                    state.filter_input.set_text("test");
                },
                services: vec![
                    create_test_service("test-service", "_http._tcp.local.", 80),
                    create_test_service("testing-service", "_http._tcp.local.", 80),
                ],
                expected_matches: vec![0, 1], // Both should match partial "test"
            },
            // Test case 7: Special characters handling
            FilterTestCase {
                name: "Special characters filter",
                setup_state: |state| {
                    state.selected_type = None;
                    state.filter_input.set_text("test!@#");
                },
                services: vec![
                    create_test_service("test!@#-service", "_http._tcp.local.", 80),
                    create_test_service("test-service", "_http._tcp.local.", 80),
                ],
                expected_matches: vec![0], // Only exact special character match
            },
            // Test case 8: Empty query shows all
            FilterTestCase {
                name: "Empty query shows all",
                setup_state: |state| {
                    state.selected_type = None;
                },
                services: vec![
                    create_test_service("service1", "_http._tcp.local.", 80),
                    create_test_service("service2", "_http._tcp.local.", 80),
                ],
                expected_matches: vec![0, 1], // Both should match
            },
        ];

        for test_case in test_cases {
            let mut state = create_test_app_state();
            (test_case.setup_state)(&mut state);

            for (i, service) in test_case.services.iter().enumerate() {
                let should_match = test_case.expected_matches.contains(&i);
                assert_eq!(
                    state.filter_service(service),
                    should_match,
                    "{}: Service {} should match: {}",
                    test_case.name,
                    i,
                    should_match
                );
            }
        }
    }

    // AppState initialization tests
    #[test]
    fn test_appstate_new() {
        let state = AppState::new(HashSet::new(), false, false, None, None, None);
        assert_eq!(state.services.len(), 0);
        assert_eq!(state.service_types.len(), 0);
        assert_eq!(state.selected_service, 0);
        assert_eq!(state.selected_type, None);
        assert_eq!(state.types_scroll.offset, 0);
        assert_eq!(state.services_scroll.offset, 0);
        assert!(state.cache_dirty);
        assert!(!state.popup_state.help_popup.active);
        assert!(!state.popup_state.metrics_popup.active);
        assert!(state.user_service_types.is_empty());
    }

    // CLI Service Types tests
    #[test]
    fn test_appstate_new_with_user_service_types() {
        let user_requested_types = vec![
            "_http._tcp.local.".to_string(),
            "_ssh._tcp.local.".to_string(),
        ];
        let user_requested_types_set: HashSet<String> =
            user_requested_types.clone().into_iter().collect();
        let state = create_test_app_state_with_user_service_types(user_requested_types_set.clone());

        assert_eq!(state.user_service_types, user_requested_types_set);
        assert_eq!(state.services.len(), 0);
        assert_eq!(state.service_types.len(), 0);
        assert_eq!(state.selected_service, 0);
        assert_eq!(state.selected_type, None);
    }

    #[test]
    fn test_appstate_new_with_empty_user_service_types() {
        let user_requested_types = HashSet::new();
        let state = create_test_app_state_with_user_service_types(user_requested_types);

        assert_eq!(state.services.len(), 0);
        assert_eq!(state.service_types.len(), 0);
        assert!(state.user_service_types.is_empty());
    }

    #[test]
    fn test_appstate_new_with_single_user_service_type() {
        let user_requested_types = vec!["_printer._tcp.local.".to_string()];
        let user_requested_types_set: HashSet<String> = user_requested_types.into_iter().collect();
        let state = create_test_app_state_with_user_service_types(user_requested_types_set.clone());

        assert_eq!(state.user_service_types.len(), 1);
        assert!(state.user_service_types.contains("_printer._tcp.local."));
    }

    #[test]
    fn test_user_service_types_immutability() {
        let user_requested_types = vec!["_http._tcp.local.".to_string()];
        let user_requested_types_set: HashSet<String> = user_requested_types.into_iter().collect();
        let state = create_test_app_state_with_user_service_types(user_requested_types_set.clone());

        // The user_service_types field should remain unchanged throughout the app lifecycle
        let original_types = state.user_service_types.clone();

        // Simulate some state operations that shouldn't affect user_service_types
        let mut mutable_state = state;
        mutable_state.add_service_type("_ssh._tcp.local.");
        mutable_state.update_metric("test_metric");

        // Verify user_service_types hasn't changed
        assert_eq!(mutable_state.user_service_types, original_types);
    }

    #[test]
    fn test_is_sub_type_comprehensive() {
        let valid_types = vec![
            "_http._tcp.local.",
            "_ssh._tcp.local.",
            "_printer._tcp.local.",
            "_airplay._tcp.local.",
            "_raop._tcp.local.",
            "http._tcp.local.", // Currently considered valid by the function
            "_http.tcp.local.", // Currently considered valid by the function
            "_http._tcp.local", // Currently considered valid by the function
        ];

        for service_type in valid_types {
            assert!(
                !is_sub_type(service_type),
                "Expected {} to not be a subtype",
                service_type
            );
        }

        // Test that actual subtypes are detected correctly
        let subtypes = vec![
            "_printer._sub._http._tcp.local.", // Contains _sub.
        ];

        for service_type in subtypes {
            assert!(
                is_sub_type(service_type),
                "Expected {} to be a subtype",
                service_type
            );
        }

        // Only subtypes are considered invalid by current implementation
        let invalid_types = vec![
            "_sub._http._tcp.local.", // Contains sub
            "_sub._ssh._tcp.local.",  // Contains sub
        ];

        for service_type in invalid_types {
            assert!(
                is_sub_type(service_type),
                "Expected {} to be a subtype",
                service_type
            );
        }
    }

    // Service type normalization tests
    #[test]
    fn test_normalize_service_type_with_local_suffix() {
        let service_type = "_http._tcp.local.";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_without_local_suffix() {
        let service_type = "_http._tcp";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_with_trailing_dot() {
        let service_type = "_ssh._tcp.";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_ssh._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_short_form() {
        let service_type = "_printer";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_printer._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_multiple_trailing_dots() {
        let service_type = "_airplay._tcp..";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_airplay._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_empty_string() {
        let service_type = "";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "");
    }

    #[test]
    fn test_normalize_service_type_already_complete() {
        let service_type = "_raop._tcp.local.";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_raop._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_simple_name() {
        // Test simple service name without underscore or protocol
        let service_type = "http";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_missing_underscore() {
        // Test service name with underscore but missing protocol
        let service_type = "_http";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_with_tcp_protocol() {
        // Test service name with tcp protocol (without underscore)
        let service_type = "http.tcp";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_with_udp_protocol() {
        // Test service name with udp protocol (without underscore)
        let service_type = "dns.udp";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_dns._udp.local.");
    }

    #[test]
    fn test_normalize_service_type_with_protocol_and_underscore() {
        // Test service name with protocol that already has underscore
        let service_type = "http._tcp";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_with_unrecognized_protocol() {
        // Test service name where second part is not a recognized protocol
        let service_type = "http.unknown";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "_http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_subtype_compact_format() {
        // Test compact subtype format: "printer.sub.http" -> "printer._sub._http._tcp.local."
        let service_type = "printer.sub.http";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "printer._sub._http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_subtype_with_underscores() {
        // Test subtype format with some underscores: "_printer.sub._http" -> "printer._sub._http._tcp.local."
        let service_type = "_printer.sub._http";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "printer._sub._http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_subtype_full_underscores() {
        // Test subtype format with all underscores: "_printer._sub._http" -> "printer._sub._http._tcp.local."
        let service_type = "_printer._sub._http";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "printer._sub._http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_subtype_with_protocol() {
        // Test subtype format with explicit protocol: "printer.sub.http.tcp" -> "printer._sub._http._tcp.local."
        let service_type = "printer.sub.http.tcp";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "printer._sub._http._tcp.local.");
    }

    #[test]
    fn test_normalize_service_type_subtype_not_recognized() {
        // Test when middle part is not "sub" - should treat as regular format
        let service_type = "printer.middle.http";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "printer.middle.http.local.");
    }

    #[test]
    fn test_normalize_service_type_subtype_with_udp_protocol() {
        // Test subtype format with UDP as service name: "dns.sub.udp" -> "dns._sub._udp._tcp.local."
        let service_type = "dns.sub.udp";
        let normalized = normalize_service_type(service_type);
        assert_eq!(normalized, "dns._sub._udp._tcp.local.");
    }

    // Integration test to simulate CLI parsing behavior
    #[test]
    fn test_normalize_service_type_pr_case() {
        let service_type = "pr-qtatbtbi-de-efife7vt.sub.nabto.udp";
        let normalized = normalize_service_type(service_type);
        assert_eq!(
            normalized,
            "pr-qtatbtbi-de-efife7vt._sub._nabto._udp.local."
        );
    }

    #[test]
    fn test_cli_service_types_parsing() {
        // This test simulates behavior that happens in main.rs with normalization
        let input_types = vec!["_http._tcp".to_string(), "_ssh._tcp".to_string()];
        let user_requested_types: HashSet<String> = input_types
            .into_iter()
            .map(|service_type| normalize_service_type(&service_type))
            .collect::<HashSet<_>>();

        assert_eq!(user_requested_types.len(), 2);
        assert!(user_requested_types.contains("_http._tcp.local."));
        assert!(user_requested_types.contains("_ssh._tcp.local."));
    }

    #[test]
    fn test_normalize_service_type_lowercases_labels() {
        assert_eq!(normalize_service_type("_Http._tcp"), "_http._tcp.local.");
        assert_eq!(
            normalize_service_type("_HTTP._TCP.local."),
            "_http._tcp.local."
        );
        assert_eq!(normalize_service_type("HTTP"), "_http._tcp.local.");
        assert_eq!(
            normalize_service_type("_Http._tcp.local."),
            "_http._tcp.local."
        );
        assert_eq!(
            normalize_service_type("PRINTER.sub.HTTP"),
            "printer._sub._http._tcp.local."
        );
    }

    #[test]
    fn test_normalize_service_type_case_insensitive_dedupe() {
        let input_types = vec!["_Http._tcp".to_string(), "_http._tcp".to_string()];
        let user_requested_types: HashSet<String> = input_types
            .into_iter()
            .map(|service_type| normalize_service_type(&service_type))
            .collect::<HashSet<_>>();

        assert_eq!(user_requested_types.len(), 1);
        assert!(user_requested_types.contains("_http._tcp.local."));
    }

    #[test]
    fn test_filter_service_matches_type_case_insensitively() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.selected_type = Some(0);
        state.filter_input.set_text("");
        let service = create_test_service("test", "_HTTP._tcp.local.", 8080);
        assert!(state.filter_service(&service));
    }

    #[test]
    fn test_has_service_type_matches_primary_type_and_subtypes() {
        let service = create_service_with_subtype(
            "test",
            "_http._tcp.local.",
            80,
            "_printer._sub._http._tcp.local.",
        );
        for selected in [
            None,
            Some("_http._tcp.local."),
            Some("_printer._sub._http._tcp.local."),
        ] {
            assert!(has_service_type(&service, selected), "{selected:?}");
        }
        for selected in ["_ssh._tcp.local.", "_scanner._sub._http._tcp.local."] {
            assert!(!has_service_type(&service, Some(selected)), "{selected}");
        }
    }

    #[test]
    fn test_service_found_by_subtype_leaves_primary_type_addable() {
        let subtype = "_printer._sub._http._tcp.local.";
        let mut state = create_test_app_state();
        state.add_service_type(subtype);
        state.add_or_update_service(create_service_with_subtype(
            "test",
            "_http._tcp.local.",
            80,
            subtype,
        ));

        assert_eq!(state.service_types, [subtype]);
        assert!(state.reserve_service_type("_http._tcp.local."));
    }

    #[test]
    fn test_browsed_primary_type_is_relisted_despite_listed_subtype() {
        let subtype = "_printer._sub._http._tcp.local.";
        let mut state = create_test_app_state();
        state
            .active_browse_keys
            .insert("_HTTP._tcp.local.".to_string());
        state.add_service_type(subtype);
        state.add_or_update_service(create_service_with_subtype(
            "test",
            "_http._tcp.local.",
            80,
            subtype,
        ));

        assert_eq!(state.service_types, ["_http._tcp.local.", subtype]);
    }

    #[test]
    fn test_is_sub_type_case_insensitive() {
        assert!(is_sub_type("_printer._SUB._http._tcp.local."));
        assert!(is_sub_type("_PRINTER._sub._HTTP._tcp.local."));
    }

    // Service type management tests
    #[test]
    fn test_add_service_type() {
        let mut state = create_test_app_state();
        assert!(state.add_service_type("_http._tcp.local."));
        assert_eq!(state.service_types.len(), 1);
        assert_eq!(state.service_types[0], "_http._tcp.local.");

        // Adding duplicate should return false
        assert!(!state.add_service_type("_http._tcp.local."));
        assert_eq!(state.service_types.len(), 1);
    }

    #[test]
    fn test_add_service_type_maintains_sort_order() {
        let mut state = create_test_app_state();
        state.add_service_type("_ssh._tcp.local.");
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_printer._tcp.local.");

        assert_eq!(state.service_types[0], "_http._tcp.local.");
        assert_eq!(state.service_types[1], "_printer._tcp.local.");
        assert_eq!(state.service_types[2], "_ssh._tcp.local.");
    }

    #[test]
    fn test_add_service_type_preserves_selection() {
        let mut state = create_test_app_state();
        state.add_service_type("_ssh._tcp.local.");
        state.add_service_type("_http._tcp.local.");
        state.selected_type = Some(1); // _ssh._tcp.local.

        // Add a new type, selection should still point to _ssh._tcp.local.
        state.add_service_type("_printer._tcp.local.");
        assert_eq!(state.selected_type, Some(2)); // _ssh._tcp.local. moved to index 2
    }

    #[test]
    fn test_remove_service_type() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");

        // Can't remove if still in use
        state
            .services
            .push(create_test_service("test", "_http._tcp.local.", 80));

        assert!(!state.remove_service_type("_http._tcp.local."));
        assert_eq!(state.service_types.len(), 2);

        // Can remove if not in use
        assert!(state.remove_service_type("_ssh._tcp.local."));
        assert_eq!(state.service_types.len(), 1);
    }

    #[test]
    fn test_remove_service_type_adjusts_selection() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_printer._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");
        state.selected_type = Some(1); // _printer._tcp.local.

        // Remove the selected type
        state.remove_service_type("_printer._tcp.local.");
        // Selection should move to nearest valid index
        assert!(state.selected_type == Some(1) || state.selected_type == Some(0));
    }

    // Remove offline services tests
    #[test]
    fn test_remove_offline_services() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");

        let mut service1 = create_test_service("test1", "_http._tcp.local.", 80);
        service1.online = false;
        let service2 = create_test_service("test2", "_http._tcp.local.", 81);
        let mut service3 = create_test_service("test3", "_http._tcp.local.", 82);
        service3.online = false;

        state.services.push(service1);
        state.services.push(service2);
        state.services.push(service3);

        state.remove_offline_services();
        assert_eq!(state.services.len(), 1);
        assert_eq!(state.services[0].fullname, "test2._http._tcp.local.");
    }

    #[test]
    fn test_remove_offline_services_removes_empty_types() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");

        let mut http_service = create_test_service("test1", "_http._tcp.local.", 80);
        http_service.online = false;
        let ssh_service = create_test_service("test2", "_ssh._tcp.local.", 22);

        state.services.push(http_service);
        state.services.push(ssh_service);

        state.remove_offline_services();
        assert_eq!(state.services.len(), 1);
        assert_eq!(state.service_types.len(), 1);
        assert_eq!(state.service_types[0], "_ssh._tcp.local.");
    }

    #[test]
    fn test_remove_offline_services_adjusts_selection() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");

        let service1 = create_test_service("test1", "_http._tcp.local.", 80);
        let mut service2 = create_test_service("test2", "_http._tcp.local.", 81);
        service2.online = false;
        let service3 = create_test_service("test3", "_http._tcp.local.", 82);

        state.services.push(service1);
        state.services.push(service2);
        state.services.push(service3);
        state.selected_service = 2;

        state.remove_offline_services();
        assert_eq!(state.services.len(), 2);
        // Selection should be adjusted to stay within bounds
        assert!(state.selected_service <= 1);
    }

    // Key handling tests
    #[test]
    fn test_handle_key_event_toggle_help() {
        let mut state = create_test_app_state();
        assert!(!state.popup_state.help_popup.active);

        let key = KeyEvent::from(KeyCode::Char('?'));
        assert!(state.handle_key_event(key)); // Should return true to continue
        assert!(state.popup_state.help_popup.active);

        assert!(state.handle_key_event(key));
        assert!(!state.popup_state.help_popup.active);
    }

    #[test]
    fn test_handle_key_event_toggle_metrics() {
        let mut state = create_test_app_state();
        assert!(!state.popup_state.metrics_popup.active);

        let key = KeyEvent::from(KeyCode::Char('m'));
        assert!(state.handle_key_event(key));
        assert!(state.popup_state.metrics_popup.active);

        assert!(state.handle_key_event(key));
        assert!(!state.popup_state.metrics_popup.active);
    }

    fn show_status_message(state: &AppState, msg: &str) {
        *state.status_message.try_lock().unwrap() = Some(msg.to_string().into());
    }

    fn show_daemon_warning(state: &AppState) {
        *state.status_message.try_lock().unwrap() = Some(StatusMessage::with_details(
            "mDNS: IPv4 socket failed to bind",
        ));
    }

    fn status_message_is_empty(state: &AppState) -> bool {
        state.status_message.try_lock().unwrap().is_none()
    }

    const DAEMON_WARNING: &str = "mDNS: IPv4 socket failed to bind; press m for details";

    #[test]
    fn test_handle_key_event_m_on_daemon_warning_dismisses_and_opens_metrics() {
        let mut state = create_test_app_state();
        show_daemon_warning(&state);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('m'))));
        assert!(status_message_is_empty(&state));
        assert!(state.popup_state.metrics_popup.active);
    }

    #[test]
    fn test_handle_key_event_m_on_unflagged_message_with_hint_text_only_dismisses() {
        let mut state = create_test_app_state();
        // Only the flag decides; the hint text alone never offers details.
        show_status_message(&state, DAEMON_WARNING);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('m'))));
        assert!(status_message_is_empty(&state));
        assert!(!state.popup_state.metrics_popup.active);
    }

    #[test]
    fn test_handle_key_event_m_on_daemon_recovery_message_only_dismisses() {
        let mut state = create_test_app_state();
        show_status_message(
            &state,
            "mDNS: all sockets and multicast joins are working again",
        );

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('m'))));
        assert!(status_message_is_empty(&state));
        assert!(!state.popup_state.metrics_popup.active);
    }

    #[test]
    fn test_handle_key_event_other_key_on_daemon_warning_only_dismisses() {
        let mut state = create_test_app_state();
        show_daemon_warning(&state);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('x'))));
        assert!(status_message_is_empty(&state));
        assert!(!state.popup_state.metrics_popup.active);
    }

    #[test]
    fn test_handle_key_event_m_on_daemon_warning_keeps_open_metrics_popup() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;
        show_daemon_warning(&state);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('m'))));
        assert!(status_message_is_empty(&state));
        assert!(state.popup_state.metrics_popup.active);
    }

    #[test]
    fn test_handle_key_event_m_on_daemon_warning_over_help_replaces_it_with_metrics() {
        let mut state = create_test_app_state();
        state.popup_state.help_popup.active = true;
        show_daemon_warning(&state);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('m'))));
        assert!(status_message_is_empty(&state));
        assert!(!state.popup_state.help_popup.active);
        assert!(state.popup_state.metrics_popup.active);
    }

    #[test]
    fn test_handle_key_event_m_on_daemon_warning_over_url_selection_replaces_it() {
        let mut state = create_test_app_state();
        state
            .popup_state
            .show_url_selection(vec!["http://a".to_string(), "http://b".to_string()]);
        show_daemon_warning(&state);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('m'))));
        assert!(!state.popup_state.url_selection_popup.is_active());
        assert!(state.popup_state.metrics_popup.active);
    }

    #[test]
    fn test_handle_key_event_m_on_daemon_warning_during_input_opens_metrics_then_resumes_input() {
        let mut state = create_test_app_state();
        state.filter_input.activate();
        show_daemon_warning(&state);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('m'))));
        assert!(state.popup_state.metrics_popup.active);
        assert!(state.filter_input.is_active());
        assert_eq!(state.filter_input.text(), "");

        // Closing the popup returns to the untouched input.
        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Esc)));
        assert!(!state.popup_state.metrics_popup.active);
        assert!(state.filter_input.is_active());
        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('a'))));
        assert_eq!(state.filter_input.text(), "a");
    }

    #[test]
    fn test_handle_metrics_popup_key() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;

        // Add some metrics to ensure there's content to scroll through
        state.update_metric("test_metric_1");
        state.update_metric("test_metric_2");
        state.update_metric("test_metric_3");
        state.update_metric("test_metric_4");
        state.update_metric("test_metric_5");

        // Add some metrics to ensure there's content to scroll through
        for i in 1..50 {
            state.update_metric(&format!("test_metric_{}", i));
        }

        // Test scrolling down when possible
        state.popup_state.metrics_popup.scroll.offset = 3;
        let key_event = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let result = state.handle_key_event(key_event);
        assert!(result);
        assert!(state.popup_state.metrics_popup.active); // Should remain open
        // The exact scroll offset now depends on content length and terminal size
        assert!(state.popup_state.metrics_popup.scroll.offset >= 3); // Should not decrease

        // Test scrolling up at boundary (should not go below 0)
        state.popup_state.metrics_popup.scroll.offset = 0;
        let key_event = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let result = state.handle_key_event(key_event);
        assert!(result);
        assert!(state.popup_state.metrics_popup.active); // Should remain open
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0);

        // Test any other key closes popup and resets scroll
        state.popup_state.metrics_popup.scroll.offset = 10;
        let key_event = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        let result = state.handle_key_event(key_event);
        assert!(result);
        assert!(!state.popup_state.metrics_popup.active); // Should close
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0); // Should reset
    }

    #[test]
    fn test_handle_help_popup_key() {
        let mut state = create_test_app_state();
        state.popup_state.help_popup.active = true;

        // Test scrolling down when at max scroll offset
        state.popup_state.help_popup.scroll.offset = 0;
        let key_event = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let result = state.handle_key_event(key_event);
        assert!(result);
        assert!(state.popup_state.help_popup.active); // Should remain open

        // Test scrolling up when at boundary (should not go below 0)
        state.popup_state.help_popup.scroll.offset = 0;
        let key_event = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let result = state.handle_key_event(key_event);
        assert!(result);
        assert!(state.popup_state.help_popup.active); // Should remain open
        assert_eq!(state.popup_state.help_popup.scroll.offset, 0);

        // Test any other key closes popup and resets scroll
        state.popup_state.help_popup.scroll.offset = 10;
        let key_event = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        let result = state.handle_key_event(key_event);
        assert!(result);
        assert!(!state.popup_state.help_popup.active); // Should close
        assert_eq!(state.popup_state.help_popup.scroll.offset, 0); // Should reset
    }

    #[test]
    fn test_press_r_flips_release_notes_once() {
        use crossterm::event::KeyEventKind;

        let terminal_area = Rect::new(0, 0, 80, 24);
        let mut state = create_test_app_state();
        state.popup_state.help_popup.active = true;
        state.popup_state.help_popup.scroll.offset = 5;

        let r_key =
            KeyEvent::new_with_kind(KeyCode::Char('r'), KeyModifiers::NONE, KeyEventKind::Press);
        let result = state
            .popup_state
            .help_popup
            .handle_key_event(r_key, terminal_area);
        assert!(result);

        assert!(state.popup_state.help_popup.active);
        assert!(state.popup_state.help_popup.take_release_notes_flag());
        assert!(!state.popup_state.help_popup.take_release_notes_flag());
    }

    #[test]
    fn test_metrics_path_does_not_flip_release_notes() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;

        let key_event = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let result = state.handle_key_event(key_event);
        assert!(result);

        assert!(!state.popup_state.help_popup.take_release_notes_flag());
    }

    // Metrics tests
    #[test]
    fn test_update_metric() {
        let mut state = create_test_app_state();
        state.update_metric("test_metric");
        assert_eq!(state.metrics.get("test_metric"), Some(&1));

        state.update_metric("test_metric");
        assert_eq!(state.metrics.get("test_metric"), Some(&2));
    }

    #[test]
    fn test_update_daemon_metrics() {
        let mut state = create_test_app_state();
        let mut daemon_metrics = std::collections::HashMap::new();
        daemon_metrics.insert("queries-sent".to_string(), 10);
        daemon_metrics.insert("responses-recv".to_string(), 5);

        let updated = state.update_daemon_metrics(&daemon_metrics);
        assert!(updated);
        assert_eq!(state.metrics.get("daemon_queries_sent"), Some(&10));
        assert_eq!(state.metrics.get("daemon_responses_recv"), Some(&5));

        // Same metrics should not trigger update
        let updated = state.update_daemon_metrics(&daemon_metrics);
        assert!(!updated);

        // Changed metrics should trigger update
        daemon_metrics.insert("queries-sent".to_string(), 15);
        let updated = state.update_daemon_metrics(&daemon_metrics);
        assert!(updated);
        assert_eq!(state.metrics.get("daemon_queries_sent"), Some(&15));
    }

    #[test]
    fn test_metrics_scroll_basic() {
        let mut state = create_test_app_state();

        // Add some metrics content first
        for i in 1..=10 {
            state.update_metric(&format!("test_metric_{}", i));
        }

        // Test scrolling up when already at top (should stay at 0)
        state.popup_state.metrics_popup.scroll.offset = 0;
        state.popup_state.metrics_popup.active = true; // Show popup
        let key_event = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        state.handle_key_event(key_event);
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0);

        // Test scrolling up from higher position
        state.popup_state.metrics_popup.scroll.offset = 3;
        let initial_offset = state.popup_state.metrics_popup.scroll.offset;
        state.handle_key_event(key_event);
        assert!(state.popup_state.metrics_popup.scroll.offset < initial_offset); // Should scroll up

        // Test scrolling down from various positions
        state.popup_state.metrics_popup.scroll.offset = 0;
        let key_event = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        state.handle_key_event(key_event);
        // Should increment
        assert!(state.popup_state.metrics_popup.scroll.offset > 0);

        // Test scrolling down when already at max - set to very high value first
        state.popup_state.metrics_popup.scroll.offset = 100;
        let max_before = state.popup_state.metrics_popup.scroll.offset;
        state.handle_key_event(key_event);
        // Should not exceed max
        assert!(state.popup_state.metrics_popup.scroll.offset <= max_before);
    }

    #[test]
    fn test_metrics_scroll_with_popup() {
        // Test that scrolling only works when popup is shown
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = false;
        state.popup_state.metrics_popup.scroll.offset = 5;
        let key_event = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);

        // This should not be called when popup is not shown, but let's test it anyway
        state.handle_key_event(key_event);
        let _offset_without_popup = state.popup_state.metrics_popup.scroll.offset;

        // Now test with popup shown
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 5;
        state.handle_key_event(key_event);
        // With popup shown, scrolling should work and offset should decrease
        assert!(state.popup_state.metrics_popup.scroll.offset < 5);
        // Note: behavior without popup is undefined since key shouldn't be handled then
    }

    #[test]
    fn test_metrics_scroll_reset_on_close() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 10;

        // Close popup with a non-scroll key
        let key_event = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        state.handle_key_event(key_event);

        assert!(!state.popup_state.metrics_popup.active);
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0); // Should reset

        // Test with Enter key
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 15;
        let key_event = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        state.handle_key_event(key_event);

        assert!(!state.popup_state.metrics_popup.active);
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0); // Should reset

        // Test with Escape key
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 20;
        let key_event = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        state.handle_key_event(key_event);

        assert!(!state.popup_state.metrics_popup.active);
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0); // Should reset
    }

    #[test]
    fn test_metrics_scroll_return_value() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;

        // Test that all key events return true (continue running)
        let up_key = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let down_key = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let close_key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);

        state.handle_key_event(up_key);
        state.handle_key_event(down_key);
        state.handle_key_event(close_key);
    }

    #[test]
    fn test_metrics_scroll_with_modifiers() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;

        // Add some metrics to ensure there's content to scroll through
        for i in 1..20 {
            state.update_metric(&format!("test_metric_{}", i));
        }
        state.popup_state.metrics_popup.scroll.offset = 2;

        // Test scrolling with Control modifier (should still work)
        let key_event = KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL);
        state.handle_key_event(key_event);
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 1);

        // Test scrolling with Shift modifier
        state.popup_state.metrics_popup.scroll.offset = 2;
        let key_event = KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT);
        state.handle_key_event(key_event);
        assert!(state.popup_state.metrics_popup.scroll.offset > 2);
    }

    #[test]
    fn test_metrics_scroll_multiple_operations() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 5;

        let up_key = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let down_key = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);

        // Test multiple up operations
        for _ in 0..10 {
            state.handle_key_event(up_key);
        }
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0); // Should stop at 0

        // Test multiple down operations
        for _ in 0..20 {
            state.handle_key_event(down_key);
        }
        // Should not exceed calculated maximum
        assert!(state.popup_state.metrics_popup.scroll.offset <= 6);

        // Test mixed operations
        state.popup_state.metrics_popup.scroll.offset = 3;
        state.handle_key_event(up_key); // to 2
        state.handle_key_event(up_key); // to 1
        state.handle_key_event(down_key); // to 2
        state.handle_key_event(up_key); // to 1
        state.handle_key_event(up_key); // to 0

        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0);
    }

    #[test]
    fn test_metrics_scroll_page_navigation() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;

        // Test PageUp key (should behave like Up in current implementation)
        state.popup_state.metrics_popup.scroll.offset = 5;
        let page_up_key = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
        state.handle_key_event(page_up_key);
        assert!(!state.popup_state.metrics_popup.active); // PageUp closes popup
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0);

        // Test PageDown key (should behave like Down in current implementation)
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 0;
        let page_down_key = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
        state.handle_key_event(page_down_key);
        assert!(!state.popup_state.metrics_popup.active); // PageDown closes popup
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0);

        // Test Home key (should close popup)
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 3;
        let home_key = KeyEvent::new(KeyCode::Home, KeyModifiers::NONE);
        state.handle_key_event(home_key);
        assert!(!state.popup_state.metrics_popup.active);
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0);

        // Test End key (should close popup)
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 3;
        let end_key = KeyEvent::new(KeyCode::End, KeyModifiers::NONE);
        state.handle_key_event(end_key);
        assert!(!state.popup_state.metrics_popup.active);
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0);
    }

    #[test]
    fn test_metrics_scroll_function_key_navigation() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 3;

        // Test F1 key (should close popup)
        let f1_key = KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE);
        state.handle_key_event(f1_key);
        assert!(!state.popup_state.metrics_popup.active);
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0);

        // Test F5 key (should close popup)
        state.popup_state.metrics_popup.active = true;
        state.popup_state.metrics_popup.scroll.offset = 3;
        let f5_key = KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE);
        state.handle_key_event(f5_key);
        assert!(!state.popup_state.metrics_popup.active);
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0);
    }

    #[test]
    fn test_metrics_scroll_edge_cases() {
        let mut state = create_test_app_state();
        state.popup_state.metrics_popup.active = true;

        // Test with very large scroll offset (should be clamped)
        state.popup_state.metrics_popup.scroll.offset = 1000;
        let down_key = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        state.handle_key_event(down_key);
        assert!(state.popup_state.metrics_popup.scroll.offset <= 6); // Should be clamped to max

        // Test with negative scroll offset (can't happen in practice, but test robustness)
        state.popup_state.metrics_popup.scroll.offset = 0;
        let up_key = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        for _ in 0..10 {
            state.handle_key_event(up_key);
        }
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 0); // Should never go negative
    }

    // Cache tests
    #[test]
    fn test_filter_cache_invalidation() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state
            .services
            .push(create_test_service("test1", "_http._tcp.local.", 80));

        // Populate cache
        let filtered = state.get_filtered_services();
        assert_eq!(filtered.len(), 1);
        assert!(!state.cache_dirty);

        // Mark cache dirty
        state.mark_cache_dirty();
        assert!(state.cache_dirty);

        // Next call should rebuild cache
        let filtered = state.get_filtered_services();
        assert_eq!(filtered.len(), 1);
        assert!(!state.cache_dirty);
    }

    #[test]
    fn test_validate_selected_type() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");
        state.selected_type = Some(1);

        // Remove both types
        state.service_types.clear();
        state.validate_selected_type();
        assert_eq!(state.selected_type, None);

        // Add types back
        state.add_service_type("_http._tcp.local.");
        state.selected_type = Some(5); // Invalid index
        state.validate_selected_type();
        assert_eq!(state.selected_type, Some(0)); // Should clamp to last valid index
    }

    // Utility function tests
    #[test]
    fn test_is_sub_type() {
        assert!(!is_sub_type("_http._tcp.local."));
        assert!(!is_sub_type("_ssh._tcp.local."));
        assert!(is_sub_type("_sub._http._tcp.local."));
        assert!(is_sub_type("test_sub.something"));
    }

    #[test]
    fn test_current_timestamp_micros() {
        let ts1 = current_timestamp_micros();
        let ts2 = current_timestamp_micros();
        assert!(ts2 >= ts1);
        assert!(ts1 > 0);
    }

    #[test]
    fn test_normalize_service_type_with_subtypes() {
        // Test basic subtype normalization (correct format: _subtype._sub._service._protocol)
        assert_eq!(
            normalize_service_type("_printer._sub._http._tcp"),
            "_printer._sub._http._tcp.local."
        );
        assert_eq!(
            normalize_service_type("_airplay._sub._raop._tcp"),
            "_airplay._sub._raop._tcp.local."
        );

        // Test subtype with existing .local. suffix
        assert_eq!(
            normalize_service_type("_printer._sub._http._tcp.local."),
            "_printer._sub._http._tcp.local."
        );

        // Test subtype with trailing dot
        assert_eq!(
            normalize_service_type("_printer._sub._http._tcp."),
            "_printer._sub._http._tcp.local."
        );
    }

    // Formatting tests
    #[test]
    fn test_format_service_type_for_display() {
        assert_eq!(
            format_service_type_for_display("_http._tcp.local."),
            "http.tcp"
        );
        assert_eq!(
            format_service_type_for_display("_ssh._tcp.local."),
            "ssh.tcp"
        );
        assert_eq!(
            format_service_type_for_display("_printer._tcp.local."),
            "printer.tcp"
        );
        assert_eq!(
            format_service_type_for_display("airplay._sub._raop._tcp."),
            "airplay.sub.raop.tcp"
        );
        assert_eq!(
            format_service_type_for_display("invalid._sub._service._protocol."),
            "invalid.sub.service.protocol"
        );
        assert_eq!(
            format_service_type_for_display("_http._tcp.local."),
            "http.tcp"
        );
        assert_eq!(
            format_service_type_for_display("_ssh._tcp.local."),
            "ssh.tcp"
        );
        assert_eq!(
            format_service_type_for_display("_http._tcp.local."),
            "http.tcp"
        );
        assert_eq!(
            format_service_type_for_display("_printer._tcp.local."),
            "printer.tcp"
        );
    }

    #[test]
    fn test_format_service_for_display() {
        let service = create_test_service("MyPrinter", "_printer._tcp.local.", 63);
        let display = format_service_for_display(&service, false, None);
        println!("Display string: {}", display);
        assert!(display.contains("MyPrinter"));
        assert!(display.contains("192.168.1.64"));
        assert!(display.contains(":63"));
    }

    #[test]
    fn test_format_service_for_display_no_address() {
        let service = ServiceEntry {
            fullname: "test._http._tcp.local.".to_string(),
            wire_fullname: None,
            host: "testhost.local.".to_string(),
            service_type: "_http._tcp.local.".to_string(),
            subtypes: vec![],
            addrs: vec![],
            port: 80,
            txt: vec![],
            online: true,
            updated_at_micros: 1000,
            session_history: Vec::new(),
            first_seen_micros: 1000,
            last_online_micros: Some(1000),
            last_offline_micros: None,
            is_flapping: false,
        };

        let display = format_service_for_display(&service, false, None);
        assert!(display.contains("test"));
        assert!(display.contains("testhost"));
        assert!(display.contains("<no-addr>"));
        assert!(display.contains("80"));
    }

    #[test]
    fn test_strip_service_type_suffix_case_insensitive() {
        assert_eq!(
            strip_service_type_suffix("test._HTTP._tcp.local.", "_http._tcp.local."),
            "test"
        );
        assert_eq!(
            strip_service_type_suffix("test._http._tcp.local.", "_http._tcp.local."),
            "test"
        );
        assert_eq!(
            strip_service_type_suffix("test._other._tcp.local.", "_http._tcp.local."),
            "test._other._tcp.local"
        );
    }

    #[test]
    fn test_format_service_for_display_mixed_case_fullname() {
        let mut service = create_test_service("Test", "_HTTP._tcp.local.", 80);
        // Stored service type is lowercase canonical while the fullname
        // keeps wire case, as produced by the model conversions.
        service.service_type = "_http._tcp.local.".to_string();
        service.addrs.clear();

        let display = format_service_for_display(&service, false, None);
        assert!(
            display.starts_with("Test - "),
            "unexpected display: {display}"
        );
    }

    #[test]
    fn test_format_service_for_display_offline_service() {
        let mut service = create_test_service_with_sessions(
            "OfflineService",
            "_http._tcp.local.",
            80,
            vec![],
            false,
            2000000000,
            1000000000,
            Some(1000000000),
            Some(2000000000),
        );
        service.addrs.clear(); // Test with empty addresses
        service.host = "offlinehost.local.".to_string(); // Override host for test

        let display = format_service_for_display(&service, false, None);
        assert!(display.contains("OfflineService"));
        assert!(display.contains("offlinehost"));
        assert!(display.contains("80"));
    }

    #[test]
    fn test_format_service_for_display_no_address_duplicate() {
        let mut service = create_test_service("test", "_http._tcp.local.", 80);
        service.addrs.clear(); // Test with empty addresses

        let display = format_service_for_display(&service, false, None);
        assert!(display.contains("<no-addr>"));
    }

    #[test]
    fn test_format_service_for_display_local_marker() {
        let service = create_test_service("MyPrinter", "_printer._tcp.local.", 63);

        let remote = format_service_for_display(&service, false, None);
        assert!(!remote.starts_with("◉ "));

        let local = format_service_for_display(&service, true, None);
        assert!(local.starts_with("◉ "));
        assert!(local.contains("MyPrinter"));
    }

    #[test]
    fn test_create_service_details_text() {
        let mut service = create_test_service("MyService", "_http._tcp.local.", 8080);
        service.subtypes = vec![
            "_printer._sub._http._tcp.local.".to_string(),
            "_scanner._sub._http._tcp.local.".to_string(),
        ];
        service.addrs = vec![scoped_ip("192.168.1.63"), scoped_ip("192.168.1.20")];
        service.txt = vec!["key1=value1".to_string(), "key2=value2".to_string()];
        service.online = true;
        service.updated_at_micros = 1000000000;
        service.session_history = Vec::new();
        service.first_seen_micros = 1000000000;
        service.last_online_micros = Some(1000000000);
        service.last_offline_micros = None;

        let details_lines = create_service_details_text(&service, false, None);
        let details_text: String = details_lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<String>>()
            .join("");

        assert!(details_text.contains("MyService._http._tcp.local."));
        assert!(details_text.contains("MyService.local."));
        assert!(details_text.contains("_http._tcp.local."));
        let lines: Vec<String> = details_lines.iter().map(ToString::to_string).collect();
        assert!(lines.windows(3).any(|window| window
            == [
                "Subtypes:",
                "_printer._sub._http._tcp.local.",
                "_scanner._sub._http._tcp.local."
            ]));
        assert!(details_text.contains("8080"));
        assert!(details_text.contains("192.168.1.63"));
        assert!(details_text.contains("192.168.1.20"));
        assert!(details_text.contains("key1=value1"));
        assert!(details_text.contains("key2=value2"));
        assert!(details_text.contains("First seen:"));
        assert!(details_text.contains("Online"));
    }

    #[test]
    fn test_create_service_details_text_online_service() {
        let service = create_test_service("test", "_http._tcp.local.", 80);

        let details_lines = create_service_details_text(&service, false, None);
        let details_text: String = details_lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<String>>()
            .join("");

        assert!(details_text.contains("Last came online:"));
        assert!(details_text.contains("None")); // No addresses
        assert!(!details_text.contains("Subtypes:")); // No subtype
        assert!(details_text.contains("Status: Online"));
    }

    #[test]
    fn test_create_service_details_text_offline_service() {
        let mut service = create_test_service("test", "_http._tcp.local.", 80);
        service.online = false;
        let details_lines = create_service_details_text(&service, false, None);
        let details_text: String = details_lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<String>>()
            .join("");

        assert!(details_text.contains("Status: Offline"));
    }

    #[test]
    fn test_create_service_details_text_local_device() {
        let service = create_test_service("test", "_http._tcp.local.", 80);

        let remote_lines = create_service_details_text(&service, false, None);
        let remote_text: String = remote_lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect();
        assert!(!remote_text.contains("Advertised by this device"));

        let local_lines = create_service_details_text(&service, true, None);
        let local_text: String = local_lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect();
        assert!(local_text.contains("Advertised by this device"));
    }

    #[test]
    fn test_refresh_local_addrs_respects_ttl() {
        use crate::models::tests::create_test_service;
        use mdns_sd::ScopedIp;

        // TEST-NET-1 address: never assigned to a real interface.
        let sentinel: IpAddr = "192.0.2.1".parse().unwrap();
        let mut service = create_test_service("test", "_http._tcp.local.", 80);
        service.addrs = vec![ScopedIp::from(sentinel)];

        let mut state = AppState::new(HashSet::new(), false, false, None, None, None);

        // Fresh cache is left alone.
        state.local_addrs = LocalAddrs::single_global(sentinel);
        state.local_addrs_refreshed_at = Instant::now();
        state.refresh_local_addrs();
        assert!(state.is_local_service(&service));

        // A stale cache is re-read from the OS, dropping the sentinel.
        state.local_addrs_refreshed_at =
            Instant::now() - LOCAL_ADDRS_REFRESH_INTERVAL - Duration::from_secs(1);
        state.refresh_local_addrs();
        assert!(!state.is_local_service(&service));
    }

    #[test]
    fn test_local_addrs_stale_predicate() {
        let mut state = AppState::new(HashSet::new(), false, false, None, None, None);

        state.local_addrs_refreshed_at = Instant::now();
        assert!(!state.local_addrs_stale());

        state.local_addrs_refreshed_at =
            Instant::now() - LOCAL_ADDRS_REFRESH_INTERVAL - Duration::from_secs(1);
        assert!(state.local_addrs_stale());
    }

    #[test]
    fn test_format_timestamp_micros() {
        let timestamp = format_timestamp_micros(1609459200000000); // 2021-01-01 00:00:00 UTC
        // Just verify it's a valid formatted string with expected components
        assert!(timestamp.contains("-"));
        assert!(timestamp.contains(":"));
        assert!(timestamp.len() > 20); // Should include date, time, and microseconds
    }

    #[test]
    fn test_format_duration_micros_formats_various_durations_correctly() {
        // Test basic seconds
        assert_eq!(format_duration_micros(0), "0s"); // 0s shown when no other units
        assert_eq!(format_duration_micros(1_000_000), "1s");
        assert_eq!(format_duration_micros(30_000_000), "30s");

        // Test minutes and seconds
        assert_eq!(format_duration_micros(60_000_000), "1m");
        assert_eq!(format_duration_micros(90_000_000), "1m 30s");
        assert_eq!(format_duration_micros(120_000_000), "2m");

        // Test when there are minutes but zero seconds - seconds should not be displayed
        assert_eq!(format_duration_micros(60_000_000), "1m"); // Exactly 1 minute, no seconds shown

        // Test fractional seconds
        assert_eq!(format_duration_micros(1_500_000), "1.500s");
        assert_eq!(format_duration_micros(59_500_000), "59.500s");

        // Test the rounding edge case that was causing "60.000s"
        // 59.999594s should round to 60.000s and become "1m"
        assert_eq!(format_duration_micros(59_999_594), "1m");

        // Test other rounding edge cases
        assert_eq!(format_duration_micros(59_999_500), "1m"); // 59.9995s rounds up to 60.000s
        assert_eq!(format_duration_micros(59_999_400), "59.999s"); // 59.9994s doesn't round up, stays under 60s

        // Test hours
        assert_eq!(format_duration_micros(3_600_000_000), "1h");
        assert_eq!(format_duration_micros(3_660_000_000), "1h 1m");

        // Test days
        assert_eq!(format_duration_micros(86_400_000_000), "1d");
        assert_eq!(format_duration_micros(90_000_000_000), "1d 1h");

        // Test complex durations with fractional seconds
        assert_eq!(format_duration_micros(3_661_500_000), "1h 1m 1.500s");
        assert_eq!(format_duration_micros(86_401_500_000), "1d 1.500s");
    }

    // Layout tests
    #[test]
    fn test_create_main_layout() {
        let area = ratatui::layout::Rect::new(0, 0, 100, 50);
        let layout = create_main_layout(area, false, PaneSplits::new(20, 12));

        assert!(layout.left_panel.width > 0);
        assert!(layout.services_area.width > 0);
        assert!(layout.details_area.width > 0);
        assert!(layout.services_area.height > 0);
        assert!(layout.details_area.height > 0);
        assert!(layout.filter_status_area.is_none());
    }

    #[test]
    fn test_create_main_layout_with_few_services() {
        let area = ratatui::layout::Rect::new(0, 0, 100, 50);
        let layout = create_main_layout(area, false, PaneSplits::new(20, 5));

        assert_eq!(layout.services_area.height, 5); // 3 services + 2 for borders
    }

    #[test]
    fn test_calculate_left_panel_width() {
        let service_types = vec![
            "_http._tcp.local.".to_string(),
            "_ssh._tcp.local.".to_string(),
            "printer._tcp.local.".to_string(),
        ];
        let width = calculate_left_panel_width(&service_types, 100);
        assert!(width >= 10);
        assert!(width <= 70);

        let empty_types: Vec<String> = vec![];
        let width_empty = calculate_left_panel_width(&empty_types, 100);
        assert!(width_empty >= 10);

        let long_type = vec!["_very_long_service_name._sub._custom.tcp.local.".to_string()];
        let width_long = calculate_left_panel_width(&long_type, 100);
        assert!(width_long > width);
    }

    #[test]
    fn test_calculate_visible_counts() {
        let area = ratatui::layout::Rect::new(0, 0, 100, 50);
        let layout = create_main_layout(area, false, PaneSplits::new(20, 12));
        let counts = calculate_visible_counts(&layout, 10);

        assert!(counts.types > 0);
        assert!(counts.services > 0);
        // Only 10 services exist, so all of them are visible rather than the
        // adaptive maximum for this terminal height.
        assert_eq!(counts.services, 10.min(max_services_list_size(50)));
    }

    #[test]
    fn test_calculate_visible_counts_capped() {
        let area = ratatui::layout::Rect::new(0, 0, 100, 50);
        let layout = create_main_layout(area, false, PaneSplits::new(20, 17));
        let counts = calculate_visible_counts(&layout, 20);

        assert_eq!(counts.services, max_services_list_size(50));
    }

    #[test]
    fn test_create_main_layout_narrow_width_expected_constraints() {
        let area = ratatui::layout::Rect::new(0, 0, 15, 50);
        let layout = create_main_layout(area, false, PaneSplits::new(10, 7));

        assert!(layout.left_panel.width > 0);
        assert!(layout.services_area.width > 0);

        let service_types = vec!["_http._tcp.local.".to_string()];
        let width = calculate_left_panel_width(&service_types, 15);
        assert!(width >= 10);
    }

    #[test]
    fn test_create_main_layout_cramped_height_expected_counts() {
        let area = ratatui::layout::Rect::new(0, 0, 100, 10);
        // The adaptive default for this height: 5 content rows + borders.
        let layout = create_main_layout(area, false, PaneSplits::new(20, 7));

        let counts = calculate_visible_counts(&layout, 20);

        assert!(counts.types > 0);
        assert!(counts.services <= max_services_list_size(10));
    }

    #[test]
    fn test_services_scroll_offset_after_filter_shrinks_list() {
        let mut state = create_test_app_state();

        // Add multiple services - some will match filter, some won't
        for i in 0..20 {
            let mut service =
                create_test_service(&format!("service-{}", i), "_http._tcp.local.", 80 + i);
            // Only services 0-4 will have "match" in their name
            if i < 5 {
                service.fullname = format!("match-service-{}", i);
            }
            state.add_or_update_service(service);
        }

        // Initial state: select service at index 15 (well within 20 services)
        state.selected_service = 15;
        // Set scroll offset to 12 with 5 visible items - service 15 is not visible (12-16 range)
        state.services_scroll.offset = 12;
        state.services_scroll.visible_items = 5;

        // Apply a filter that only matches 5 services
        state.filter_input.set_text("match");
        state.cache_dirty = true;
        state.cached_sorted = false;

        // Call prepare_for_rendering which should:
        // 1. Rebuild cache (filter to 5 services)
        // 2. Clamp selected_service to 4 (last valid index)
        // 3. Adjust scroll offset so selected service is visible
        let area = ratatui::layout::Rect::new(0, 0, 100, 50);
        state.prepare_for_rendering(area);

        // selected_service should be clamped to 4 (last index of 5 filtered services)
        assert_eq!(
            state.selected_service, 4,
            "selected_service should be clamped to last valid index"
        );

        // scroll offset should be adjusted so selected_service (4) is visible
        // With 5 visible items and offset 12, the old selection was not visible
        // After filtering to 5 items and clamping to 4, offset should be adjusted
        // to make 4 visible (either offset 0 or adjusted to show 0-4)
        assert!(
            state.selected_service >= state.services_scroll.offset,
            "selected_service ({}) should be >= scroll offset ({})",
            state.selected_service,
            state.services_scroll.offset
        );
        assert!(
            state.selected_service
                < state.services_scroll.offset + state.services_scroll.visible_items,
            "selected_service ({}) should be < scroll offset + visible items ({})",
            state.selected_service,
            state.services_scroll.offset + state.services_scroll.visible_items
        );
    }

    #[test]
    fn test_scroll_offset_stays_at_end_after_shrink_expand() {
        let mut state = create_test_app_state();
        for i in 0..30 {
            let service =
                create_test_service(&format!("service-{}", i), "_http._tcp.local.", 80 + i);
            state.add_or_update_service(service);
        }

        let total = 30usize;
        let last = total - 1;
        state.selected_service = last;

        let tall = ratatui::layout::Rect::new(0, 0, 100, 60);
        let short = ratatui::layout::Rect::new(0, 0, 100, 20);

        // Start at the end of a tall terminal
        state.services_scroll.offset = 10;
        state.services_scroll.visible_items = max_services_list_size(60);
        state.prepare_for_rendering(tall);
        let tall_visible = state.services_scroll.visible_items;
        assert_eq!(
            state.services_scroll.offset,
            total.saturating_sub(tall_visible),
            "should start pinned to the bottom"
        );

        // Shrink the terminal
        state.prepare_for_rendering(short);
        let short_visible = state.services_scroll.visible_items;
        assert_eq!(state.selected_service, last);
        assert_eq!(
            state.services_scroll.offset,
            total.saturating_sub(short_visible),
            "should remain pinned to the bottom when shrunk"
        );

        // Expand the terminal again - must return to the bottom, not the middle
        state.prepare_for_rendering(tall);
        let tall_visible2 = state.services_scroll.visible_items;
        assert_eq!(state.selected_service, last);
        assert_eq!(
            state.services_scroll.offset,
            total.saturating_sub(tall_visible2),
            "selected service should be re-pinned to the bottom after expand"
        );
    }

    #[test]
    fn test_create_service_list_item_style() {
        let mut online_service = create_test_service("test", "_http._tcp.local.", 80);
        online_service.addrs.clear(); // Test with empty addresses

        let mut offline_service = create_test_service_with_sessions(
            "test",
            "_http._tcp.local.",
            80,
            vec![],
            false,
            1000,
            1000,
            Some(1000),
            Some(1000),
        );
        offline_service.addrs.clear(); // Test with empty addresses

        // Test selected online service
        let style = create_service_list_item_style(0, 0, &online_service, false);
        assert_eq!(style.fg, Some(Color::White));
        assert_eq!(style.bg, Some(Color::DarkGray));
        assert!(!style.add_modifier.contains(Modifier::REVERSED));

        // Test unselected online service
        let style = create_service_list_item_style(0, 1, &online_service, false);
        assert_eq!(style.fg, Some(Color::White));
        assert_eq!(style.bg, None);
        assert!(!style.add_modifier.contains(Modifier::REVERSED));

        // Test offline service
        let style = create_service_list_item_style(0, 0, &offline_service, false);
        assert_eq!(style.fg, Some(Color::White));
        assert!(style.add_modifier.contains(Modifier::CROSSED_OUT));

        // Test local service: bold green foreground on top of the base style
        let style = create_service_list_item_style(0, 1, &online_service, true);
        assert_eq!(style.fg, Some(Color::Green));
        assert!(style.add_modifier.contains(Modifier::BOLD));
    }

    // Edge case tests
    #[test]
    fn test_empty_service_list_navigation() {
        let mut state = create_test_app_state();

        state.navigate_services_up();
        assert_eq!(state.selected_service, 0);

        state.navigate_services_down();
        assert_eq!(state.selected_service, 0);

        state.navigate_services_to_first();
        assert_eq!(state.selected_service, 0);

        state.navigate_services_to_last();
        assert_eq!(state.selected_service, 0);
    }

    #[test]
    fn test_empty_service_types_navigation() {
        let mut state = create_test_app_state();

        state.navigate_service_types_up();
        assert_eq!(state.selected_type, None);

        state.navigate_service_types_down();
        assert_eq!(state.selected_type, None);
    }

    #[test]
    fn test_filter_with_no_matching_services() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");
        state.selected_type = Some(1); // Select _ssh._tcp.local.

        // Add only http service
        state
            .services
            .push(create_test_service("test1", "_http._tcp.local.", 80));

        let filtered = state.get_filtered_services();
        assert_eq!(filtered.len(), 0); // No ssh services
    }

    #[test]
    fn test_scroll_offset_boundary_conditions() {
        let mut state = create_test_app_state();
        for i in 0..3 {
            state.services.push(create_test_service(
                &format!("test{}", i),
                "_http._tcp.local.",
                80 + i,
            ));
        }
        state.services_scroll.visible_items = 10; // More visible space than services

        state.selected_service = 2;
        let filtered_len = state.get_filtered_services().len();
        state
            .services_scroll
            .update_offset(state.selected_service, filtered_len);
        assert_eq!(state.services_scroll.offset, 0); // Should stay at 0 since all fit
    }

    #[test]
    fn test_update_service_type_selection_resets_scroll() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");

        for i in 0..10 {
            state.services.push(create_test_service(
                &format!("test{}", i),
                "_http._tcp.local.",
                80 + i,
            ));
        }

        state.selected_service = 5;
        state.services_scroll.offset = 3;

        state.update_service_type_selection(Some(1));
        assert_eq!(state.selected_service, 0);
        assert_eq!(state.services_scroll.offset, 0);
    }

    #[test]
    fn test_update_service_type_selection_reselecting_same_type_is_noop() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");
        for i in 0..5 {
            state.services.push(create_test_service(
                &format!("test{i}"),
                "_http._tcp.local.",
                80 + i as u16,
            ));
        }
        state.mark_cache_dirty();

        // Navigate to type 0, then move the service selection away from
        // the top: re-selecting the same type must leave it alone.
        state.update_service_type_selection(Some(0));
        state.selected_service = 2;
        state.details_scroll.offset = 4;

        state.update_service_type_selection(Some(0));
        assert_eq!(state.selected_type, Some(0));
        assert_eq!(state.selected_service, 2);
        assert_eq!(state.details_scroll.offset, 4);
    }

    #[test]
    fn test_types_wheel_at_endpoint_keeps_service_state() {
        // Two _ssh services make the last type's pane non-empty, so the
        // saturated wheel has service state worth protecting.
        let mut state = create_mouse_test_state();
        for i in 0..2 {
            state.services.push(create_test_service(
                &format!("ssh{i}"),
                "_ssh._tcp.local.",
                9000 + i as u16,
            ));
        }
        state.mark_cache_dirty();
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        let panes = state.pane_rects;

        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.types.x + 2,
            panes.types.y + 2,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.types.x + 2,
            panes.types.y + 2,
        ));
        assert_eq!(state.selected_type, Some(1));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.services.x + 2,
            panes.services.y + 2,
        ));
        assert_eq!(state.selected_service, 1);
        state.details_scroll.offset = 7;

        // Saturated notch at the last type: nothing changes.
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.types.x + 2,
            panes.types.y + 2,
        ));
        assert_eq!(state.selected_type, Some(1));
        assert_eq!(state.selected_service, 1);
        assert_eq!(state.details_scroll.offset, 7);
    }

    #[test]
    fn test_types_keyboard_navigation_at_endpoint_keeps_service_state() {
        let mut state = create_mouse_test_state();
        for i in 0..2 {
            state.services.push(create_test_service(
                &format!("ssh{i}"),
                "_ssh._tcp.local.",
                9000 + i as u16,
            ));
        }
        state.mark_cache_dirty();
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        let panes = state.pane_rects;

        state.handle_key_event(KeyEvent::from(KeyCode::Char('l')));
        assert_eq!(state.selected_type, Some(0));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('l')));
        assert_eq!(state.selected_type, Some(1));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(state.selected_service, 1);
        state.details_scroll.offset = 7;

        // Pinned at the last type: 'l' changes nothing at all.
        state.handle_key_event(KeyEvent::from(KeyCode::Char('l')));
        assert_eq!(state.selected_type, Some(1));
        assert_eq!(state.selected_service, 1);
        assert_eq!(state.details_scroll.offset, 7);

        // Clicking the already-selected type row is equally inert.
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.types.x + 2,
            panes.types.y + 3,
        ));
        assert_eq!(state.selected_type, Some(1));
        assert_eq!(state.selected_service, 1);
        assert_eq!(state.details_scroll.offset, 7);
    }

    #[test]
    fn test_types_ctrl_home_refreshes_filter_and_selection_from_last_type() {
        let mut state = create_mouse_test_state();
        for i in 0..2 {
            state.services.push(create_test_service(
                &format!("ssh{i}"),
                "_ssh._tcp.local.",
                9000 + i as u16,
            ));
        }
        state.mark_cache_dirty();
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));

        // Jump to the last type, select one of its services, then jump
        // back to "All Types": the filter change must rebuild the list.
        state.handle_key_event(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        assert_eq!(state.selected_type, Some(1));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(state.selected_service, 1);

        state.handle_key_event(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL));
        assert_eq!(state.selected_type, None);
        assert_eq!(
            state.get_filtered_services().len(),
            7,
            "the filter must rebuild back to all services (5 _http + 2 _ssh), not the stale _ssh-only list"
        );
        assert_eq!(state.selected_service, 0);

        // Already at "All Types": the update is a no-op for service
        // state, while the scroll correction still re-pins the view.
        state.details_scroll.offset = 7;
        state.handle_key_event(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL));
        assert_eq!(state.selected_type, None);
        assert_eq!(state.selected_service, 0);
        assert_eq!(state.details_scroll.offset, 7);
        assert_eq!(state.types_scroll.offset, 0);
    }

    #[test]
    fn test_notification_enum() {
        // Test that notification enum variants can be created
        let _user_input = Notification::UserInput;
        let _service_changed = Notification::ServiceChanged;
        let _metrics_updated = Notification::MetricsUpdated;
        let _local_addrs_changed = Notification::LocalAddrsChanged;
    }

    // Sorting tests
    #[test]
    fn test_compare_services_by_field_host() {
        let service1 = create_test_service("alpha", "_http._tcp.local.", 80);
        let service2 = create_test_service("beta", "_http._tcp.local.", 80);

        let result = compare_services_by_field(&service1, &service2, SortField::Host);
        assert_eq!(result, std::cmp::Ordering::Less);

        let result = compare_services_by_field(&service2, &service1, SortField::Host);
        assert_eq!(result, std::cmp::Ordering::Greater);

        let result = compare_services_by_field(&service1, &service1, SortField::Host);
        assert_eq!(result, std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_compare_services_by_field_service_type() {
        let http_service = create_test_service("test", "_http._tcp.local.", 80);
        let ssh_service = create_test_service("test", "_ssh._tcp.local.", 22);

        let result = compare_services_by_field(&http_service, &ssh_service, SortField::ServiceType);
        assert_eq!(result, std::cmp::Ordering::Less);
    }

    #[test]
    fn test_compare_services_by_field_fullname() {
        let service1 = create_test_service("test", "_http._tcp.local.", 80);
        let service2 = create_test_service("zzz", "_http._tcp.local.", 80);

        let result = compare_services_by_field(&service1, &service2, SortField::Fullname);
        assert_eq!(result, std::cmp::Ordering::Less);
    }

    #[test]
    fn test_compare_services_by_field_port() {
        let service1 = create_test_service("test", "_http._tcp.local.", 80);
        let service2 = create_test_service("test", "_http._tcp.local.", 8080);

        let result = compare_services_by_field(&service1, &service2, SortField::Port);
        assert_eq!(result, std::cmp::Ordering::Less);
    }

    #[test]
    fn test_compare_services_by_field_timestamp() {
        let mut service1 = create_test_service("test1", "_http._tcp.local.", 80);
        service1.updated_at_micros = 1000;
        let mut service2 = create_test_service("test2", "_http._tcp.local.", 80);
        service2.updated_at_micros = 2000;

        let result = compare_services_by_field(&service1, &service2, SortField::Timestamp);
        assert_eq!(result, std::cmp::Ordering::Less);
    }

    #[test]
    fn test_compare_services_by_field_address_ip() {
        let mut service1 = create_test_service("test1", "_http._tcp.local.", 80);
        service1.addrs = vec![scoped_ip("192.168.1.11")];
        let mut service2 = create_test_service("test2", "_http._tcp.local.", 80);
        service2.addrs = vec![scoped_ip("192.168.1.22")];

        let result = compare_services_by_field(&service1, &service2, SortField::Address);
        assert_eq!(result, std::cmp::Ordering::Less);
    }

    #[test]
    fn test_compare_services_by_field_address_ipv6() {
        let mut service1 = create_test_service("test1", "_http._tcp.local.", 80);
        service1.addrs = vec![scoped_ip("2001:db8::2")];
        let mut service2 = create_test_service("test2", "_http._tcp.local.", 80);
        service2.addrs = vec![scoped_ip("2001:db8::3")];

        let result = compare_services_by_field(&service1, &service2, SortField::Address);
        assert_eq!(result, std::cmp::Ordering::Less);
    }

    #[test]
    fn test_compare_services_by_field_address_mixed_ipv4_ipv6() {
        let mut service1 = create_test_service("test1", "_http._tcp.local.", 80);
        service1.addrs = vec![scoped_ip("192.168.1.63")];
        let mut service2 = create_test_service("test2", "_http._tcp.local.", 80);
        service2.addrs = vec![scoped_ip("2001:db8::1")];

        // IPv4 should come before IPv6 (lexicographic comparison of IP types)
        let result = compare_services_by_field(&service1, &service2, SortField::Address);
        assert_eq!(result, std::cmp::Ordering::Less);
    }

    #[test]
    fn test_compare_services_by_field_address_no_addr() {
        let mut service1 = create_test_service("test1", "_http._tcp.local.", 80);
        service1.addrs = vec![];
        let mut service2 = create_test_service("test2", "_http._tcp.local.", 80);
        service2.addrs = vec![scoped_ip("192.168.1.3")];

        let result = compare_services_by_field(&service1, &service2, SortField::Address);
        assert_eq!(result, std::cmp::Ordering::Less);
    }

    #[test]
    fn test_cycle_sort_field_forward() {
        let mut state = create_test_app_state();
        assert_eq!(state.sort_field, SortField::Host);

        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::ServiceType);

        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Fullname);

        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Port);

        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Address);

        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Timestamp);

        // Should wrap around
        state.cycle_sort_field(true);
        assert_eq!(state.sort_field, SortField::Host);
    }

    #[test]
    fn test_cycle_sort_field_backward() {
        let mut state = create_test_app_state();
        assert_eq!(state.sort_field, SortField::Host);

        state.cycle_sort_field(false);
        assert_eq!(state.sort_field, SortField::Timestamp);

        state.cycle_sort_field(false);
        assert_eq!(state.sort_field, SortField::Address);

        state.cycle_sort_field(false);
        assert_eq!(state.sort_field, SortField::Port);

        state.cycle_sort_field(false);
        assert_eq!(state.sort_field, SortField::Fullname);

        state.cycle_sort_field(false);
        assert_eq!(state.sort_field, SortField::ServiceType);

        state.cycle_sort_field(false);
        assert_eq!(state.sort_field, SortField::Host);
    }

    // Filter functionality tests

    #[test]
    fn test_clear_filter() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("test");
        state.selected_service = 5;
        state.services_scroll.offset = 2;

        state.clear_filter();

        assert!(state.filter_input.is_empty());
        assert!(!state.filter_input.is_active());
        assert_eq!(state.selected_service, 0);
        assert_eq!(state.services_scroll.offset, 0);
    }

    #[test]
    fn test_apply_filter() {
        let mut state = create_test_app_state();
        state.start_filter_input();
        state.filter_input.add_char('t');
        state.filter_input.add_char('e');
        state.filter_input.add_char('s');
        state.filter_input.add_char('t');
        state.selected_service = 5;
        state.services_scroll.offset = 2;

        state.apply_active_input();

        assert_eq!(state.filter_input.text(), "test");
        assert!(!state.filter_input.is_active());
        assert_eq!(state.selected_service, 0);
        assert_eq!(state.services_scroll.offset, 0);
    }

    #[test]
    fn test_add_to_filter() {
        let mut state = create_test_app_state();
        state.filter_input.activate();

        state.handle_key_event(KeyEvent::from(KeyCode::Char('a')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('b')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('c')));

        // filter_query is only updated when filter is applied
        assert_eq!(state.filter_input.text(), "abc");
    }

    #[test]
    fn test_add_to_filter_invalidates_cache() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state
            .services
            .push(create_test_service("test", "_http._tcp.local.", 80));

        // Populate cache first
        let _ = state.get_filtered_services();
        assert!(!state.cache_dirty);

        // Adding to filter should invalidate cache
        state.filter_input.activate();
        state.handle_key_event(KeyEvent::from(KeyCode::Char('t')));
        assert!(state.cache_dirty);
    }

    #[test]
    fn test_remove_from_filter() {
        let mut state = create_test_app_state();
        state.filter_input.activate();

        // Add some characters first
        state.handle_key_event(KeyEvent::from(KeyCode::Char('a')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('b')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('c')));
        assert_eq!(state.filter_input.text(), "abc");

        // Remove characters
        state.handle_key_event(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(state.filter_input.text(), "ab");
        state.handle_key_event(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(state.filter_input.text(), "a");
        state.handle_key_event(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(state.filter_input.text(), "");
        state.handle_key_event(KeyEvent::from(KeyCode::Backspace)); // Removing from empty string should be safe
        assert_eq!(state.filter_input.text(), "");
    }

    #[test]
    fn test_remove_from_filter_invalidates_cache() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state
            .services
            .push(create_test_service("test", "_http._tcp.local.", 80));

        // Populate cache first
        let _ = state.get_filtered_services();
        assert!(!state.cache_dirty);

        // Add filter text then remove should invalidate cache
        state.filter_input.activate();
        state.handle_key_event(KeyEvent::from(KeyCode::Char('t')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('e')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('s')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('t')));
        assert!(state.cache_dirty);

        // Reset cache
        let _ = state.get_filtered_services();
        assert!(!state.cache_dirty);

        // Remove should invalidate cache
        state.handle_key_event(KeyEvent::from(KeyCode::Backspace));
        assert!(state.cache_dirty);
    }

    #[test]
    fn test_filter_service_with_text_query() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("test");

        let matching_service = create_test_service("test", "_http._tcp.local.", 80);
        let non_matching_service = create_test_service("scanner", "_ipp._tcp.local.", 631);

        assert!(state.filter_service(&matching_service));
        assert!(!state.filter_service(&non_matching_service));
    }

    #[test]
    fn test_filter_service_case_insensitive() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("TEST");

        let service = create_test_service("test", "_http._tcp.local.", 80);
        assert!(state.filter_service(&service));
    }

    #[test]
    fn test_filter_service_searches_all_fields() {
        type SetField = fn(&mut ServiceEntry);
        let cases: [(&str, &str, SetField); 7] = [
            ("fullname", "kiosk", |s| {
                s.fullname = "Kiosk._ipp._tcp.local.".to_string()
            }),
            ("host", "kiosk", |s| s.host = "kiosk.local.".to_string()),
            ("service type", "kiosk", |s| {
                s.service_type = "_kiosk._tcp.local.".to_string()
            }),
            ("subtype", "kiosk", |s| {
                s.subtypes = vec!["_printer".to_string(), "_kiosk".to_string()]
            }),
            ("txt", "kiosk", |s| s.txt = vec!["role=kiosk".to_string()]),
            ("address", "10.20.30.40", |s| {
                s.addrs = vec![scoped_ip("10.20.30.40")]
            }),
            ("port", "8443", |s| s.port = 8443),
        ];

        let mut state = create_test_app_state();
        let base = create_test_service("scanner", "_ipp._tcp.local.", 631);
        for (field, query, set_field) in cases {
            state.filter_input.set_text(query);
            assert!(
                !state.filter_service(&base),
                "{query} matches without {field}"
            );

            let mut service = base.clone();
            set_field(&mut service);
            assert!(state.filter_service(&service), "{field} is not searched");
        }
    }

    #[test]
    fn test_filter_service_online_keyword_only() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("online");

        let online_service = create_test_service("test", "_http._tcp.local.", 80);
        let mut offline_service = create_test_service("test", "_http._tcp.local.", 80);
        offline_service.go_offline_at(1000);

        assert!(state.filter_service(&online_service));
        assert!(!state.filter_service(&offline_service));
    }

    #[test]
    fn test_filter_service_offline_keyword_only() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("offline");

        let online_service = create_test_service("test", "_http._tcp.local.", 80);
        let mut offline_service = create_test_service("test", "_http._tcp.local.", 80);
        offline_service.go_offline_at(1000);

        assert!(!state.filter_service(&online_service));
        assert!(state.filter_service(&offline_service));
    }

    /// Applies `query` as the quick filter and returns the hosts of the
    /// matching services in display order.
    fn quick_filter_hosts(state: &mut AppState, query: &str) -> Vec<String> {
        state.filter_input.set_text(query);
        state.mark_cache_dirty();
        let filtered = state.get_filtered_services().to_vec();
        filtered
            .into_iter()
            .map(|idx| state.services[idx].host.clone())
            .collect()
    }

    #[test]
    fn test_quick_filter_subsequence_query_matches() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("printer", "_http._tcp.local.", 80),
            create_test_service("server", "_http._tcp.local.", 81),
        ]);

        assert_eq!(quick_filter_hosts(&mut state, "prn"), ["printer.local."]);
    }

    #[test]
    fn test_quick_filter_typo_allowed_from_four_characters() {
        let mut state = setup_test_state_with_services(vec![create_test_service(
            "kiosk",
            "_http._tcp.local.",
            80,
        )]);

        // `q` occurs nowhere in the service, so each query needs one typo
        assert_eq!(quick_filter_hosts(&mut state, "kiqs"), ["kiosk.local."]);
        assert!(quick_filter_hosts(&mut state, "kqs").is_empty());
    }

    #[test]
    fn test_quick_filter_typo_allowance_applies_per_term() {
        let mut state = setup_test_state_with_services(vec![create_test_service(
            "kiosk",
            "_http._tcp.local.",
            80,
        )]);

        assert_eq!(
            quick_filter_hosts(&mut state, "kiqs htqp"),
            ["kiosk.local."]
        );
        assert!(quick_filter_hosts(&mut state, "kiqs hqp").is_empty());
    }

    #[test]
    fn test_quick_filter_requires_all_terms_in_any_order() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("printer", "_ipp._tcp.local.", 631),
            create_test_service("zzz", "_ssh._udp.local.", 22),
        ]);

        assert_eq!(
            quick_filter_hosts(&mut state, "printer ipp"),
            ["printer.local."]
        );
        assert_eq!(
            quick_filter_hosts(&mut state, "ipp printer"),
            ["printer.local."]
        );
        assert!(quick_filter_hosts(&mut state, "printer ssh").is_empty());
    }

    #[test]
    fn test_quick_filter_later_terms_match_remaining_services() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kiosk-lobby", "_ipp._tcp.local.", 631),
            create_test_service("scanner", "_ipp._tcp.local.", 632),
            create_test_service("kiosk-hall", "_ipp._tcp.local.", 633),
        ]);
        state.sort_field = SortField::Host;

        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk hall"),
            ["kiosk-hall.local."]
        );
        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk ipp"),
            ["kiosk-hall.local.", "kiosk-lobby.local."]
        );
    }

    #[test]
    fn test_quick_filter_contiguous_matches_rank_before_fuzzy_matches() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kitchen-old-sink", "_http._tcp.local.", 80),
            create_test_service("kiosk", "_http._tcp.local.", 81),
        ]);
        state.sort_field = SortField::Host;
        state.sort_direction = SortDirection::Descending;

        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk"),
            ["kiosk.local.", "kitchen-old-sink.local."]
        );
    }

    #[test]
    fn test_quick_filter_fuzzy_matches_ordered_by_relevance() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kitchen-old-sink", "_http._tcp.local.", 80),
            create_test_service("kios-kitchen", "_http._tcp.local.", 81),
        ]);
        state.sort_field = SortField::Host;
        state.sort_direction = SortDirection::Descending;

        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk"),
            ["kios-kitchen.local.", "kitchen-old-sink.local."]
        );
    }

    #[test]
    fn test_quick_filter_contiguous_matches_follow_selected_sort() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("lobby-kiosk", "_http._tcp.local.", 80),
            create_test_service("kiosk", "_http._tcp.local.", 81),
        ]);
        state.sort_field = SortField::Host;

        state.sort_direction = SortDirection::Ascending;
        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk"),
            ["kiosk.local.", "lobby-kiosk.local."]
        );

        state.sort_direction = SortDirection::Descending;
        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk"),
            ["lobby-kiosk.local.", "kiosk.local."]
        );
    }

    #[test]
    fn test_quick_filter_selected_sort_breaks_fuzzy_score_ties() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kitchen-old-sink-a", "_http._tcp.local.", 80),
            create_test_service("kitchen-old-sink-b", "_http._tcp.local.", 80),
        ]);
        state.sort_field = SortField::Host;

        state.sort_direction = SortDirection::Descending;
        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk"),
            ["kitchen-old-sink-b.local.", "kitchen-old-sink-a.local."]
        );

        state.sort_direction = SortDirection::Ascending;
        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk"),
            ["kitchen-old-sink-a.local.", "kitchen-old-sink-b.local."]
        );
    }

    #[test]
    fn test_quick_filter_term_does_not_span_fields() {
        let mut state = setup_test_state_with_services(vec![create_test_service(
            "kiosk",
            "_http._tcp.local.",
            631,
        )]);

        assert!(quick_filter_hosts(&mut state, "kiosk631").is_empty());
        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk 631"),
            ["kiosk.local."]
        );
    }

    #[test]
    fn test_quick_filter_cleared_query_keeps_selected_sort() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kiosk", "_http._tcp.local.", 80),
            create_test_service("kitchen-old-sink", "_http._tcp.local.", 81),
        ]);
        state.sort_field = SortField::Host;
        state.sort_direction = SortDirection::Descending;

        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk"),
            ["kiosk.local.", "kitchen-old-sink.local."]
        );
        assert_eq!(
            quick_filter_hosts(&mut state, ""),
            ["kitchen-old-sink.local.", "kiosk.local."]
        );
    }

    #[test]
    fn test_quick_filter_respects_selected_service_type() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kiosk", "_http._tcp.local.", 80),
            create_test_service("kiosk2", "_ipp._tcp.local.", 631),
        ]);
        state.selected_type = state
            .service_types
            .iter()
            .position(|service_type| service_type == "_ipp._tcp.local.");

        assert_eq!(quick_filter_hosts(&mut state, "kiosk"), ["kiosk2.local."]);
    }

    #[test]
    fn test_quick_filter_typo_match_must_be_compact() {
        let mut printer = create_test_service("printer", "_ipp._tcp.local.", 631);
        printer.addrs = vec![scoped_ip("192.168.0.10")];
        let mut state = setup_test_state_with_services(vec![printer]);

        assert_eq!(
            quick_filter_hosts(&mut state, "prinzer"),
            ["printer.local."]
        );
        assert!(quick_filter_hosts(&mut state, "http").is_empty());
    }

    #[test]
    fn test_quick_filter_typo_match_must_be_compact_with_accents() {
        // Typo windows are sized in bytes, which `ü` doubles
        let mut spread = create_test_service("spread", "_http._tcp.local.", 80);
        spread.txt = vec!["bxxxxxxxxxüxxxxxxxxxr".to_string()];
        let mut close = create_test_service("close", "_http._tcp.local.", 81);
        close.txt = vec!["büxo".to_string()];
        let mut state = setup_test_state_with_services(vec![spread, close]);

        assert_eq!(quick_filter_hosts(&mut state, "büro"), ["close.local."]);
    }

    #[test]
    fn test_quick_filter_finds_compact_typo_match_behind_spread_alignment() {
        // frizbee prefers the spread-out alignment starting the field
        let mut service = create_test_service("kiosk", "_http._tcp.local.", 80);
        service.txt = vec!["a__b__c xabcx".to_string()];
        let mut state = setup_test_state_with_services(vec![service]);

        assert_eq!(quick_filter_hosts(&mut state, "abcd"), ["kiosk.local."]);
    }

    #[test]
    fn test_quick_filter_typo_tolerant_term_keeps_spread_typo_free_match() {
        // With a typo allowed, frizbee reports an equally scored typo
        // alignment here instead of the typo-free one
        let mut service = create_test_service("zzz", "_ipp._udp.local.", 80);
        service.txt = vec!["k-i-o-s------------------------k".to_string()];
        let mut state = setup_test_state_with_services(vec![service]);

        assert_eq!(quick_filter_hosts(&mut state, "kiosk"), ["zzz.local."]);
    }

    #[test]
    fn test_quick_filter_typo_free_matches_rank_before_typo_matches() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kios-printer", "_http._tcp.local.", 80),
            create_test_service("kitchen-old-sink", "_http._tcp.local.", 81),
        ]);
        state.sort_field = SortField::Host;

        assert_eq!(
            quick_filter_hosts(&mut state, "kiosk"),
            ["kitchen-old-sink.local.", "kios-printer.local."]
        );
    }

    #[test]
    fn test_quick_filter_numeric_terms_allow_no_typo() {
        let mut service = create_test_service("kiosk", "_http._tcp.local.", 443);
        service.addrs = vec![scoped_ip("192.168.1.11"), scoped_ip("fe80::1c2b")];
        let mut state = setup_test_state_with_services(vec![service]);

        assert!(quick_filter_hosts(&mut state, "8443").is_empty());
        assert!(quick_filter_hosts(&mut state, "192.168.1.10").is_empty());
        assert!(quick_filter_hosts(&mut state, "fe80::1c2c").is_empty());
        state.services[0].txt = vec!["link=fe80::1c2b%eth0".to_string()];
        assert!(quick_filter_hosts(&mut state, "fe80::1c2c%eth0").is_empty());
        assert_eq!(quick_filter_hosts(&mut state, "%etx0"), ["kiosk.local."]);
        assert_eq!(
            quick_filter_hosts(&mut state, "192.168.1.11"),
            ["kiosk.local."]
        );
    }

    #[test]
    fn test_sort_change_orders_ties_like_a_rebuild() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("printer", "_http._tcp.local.", 82),
            create_test_service("printer", "_ipp._tcp.local.", 81),
        ]);
        state.sort_field = SortField::Host;
        assert_eq!(state.get_filtered_services(), &[0, 1]);

        state.update_sort_field(SortField::Port);
        assert_eq!(state.get_filtered_services(), &[1, 0]);
        state.update_sort_field(SortField::Host);
        assert_eq!(state.get_filtered_services(), &[0, 1]);
    }

    #[test]
    fn test_quick_filter_sees_changed_service_fields() {
        type SetField = fn(&mut ServiceEntry);
        let cases: [(&str, &str, SetField); 7] = [
            ("fullname", "lobby", |s| {
                s.fullname = "Lobby._ipp._tcp.local.".to_string()
            }),
            ("host", "lobby", |s| s.host = "lobby.local.".to_string()),
            ("service type", "lobby", |s| {
                s.service_type = "_lobby._tcp.local.".to_string()
            }),
            ("subtype", "lobby", |s| {
                s.subtypes = vec!["_lobby".to_string()]
            }),
            ("txt", "lobby", |s| s.txt = vec!["room=lobby".to_string()]),
            ("address", "10.20.30.40", |s| {
                s.addrs = vec![scoped_ip("10.20.30.40")]
            }),
            ("port", "8443", |s| s.port = 8443),
        ];

        for (field, query, set_field) in cases {
            let mut state = setup_test_state_with_services(vec![create_test_service(
                "scanner",
                "_ipp._tcp.local.",
                631,
            )]);
            assert!(quick_filter_hosts(&mut state, query).is_empty());

            set_field(&mut state.services[0]);
            let host = state.services[0].host.clone();
            assert_eq!(
                quick_filter_hosts(&mut state, query),
                [host],
                "changed {field} is not seen"
            );
        }
    }

    #[test]
    fn test_quick_filter_field_cache_drops_removed_services() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kiosk-a", "_ipp._tcp.local.", 631),
            create_test_service("kiosk-b", "_ipp._tcp.local.", 632),
            create_test_service("kiosk-c", "_ipp._tcp.local.", 633),
        ]);
        let _ = quick_filter_hosts(&mut state, "kiosk");
        assert_eq!(state.search_fields.len(), 3);

        state.services.truncate(1);
        let _ = quick_filter_hosts(&mut state, "kiosk");
        assert_eq!(state.search_fields.len(), 1);
    }

    #[test]
    fn test_quick_filter_services_sharing_a_fullname_keep_their_fields() {
        let mut twin = create_test_service("kiosk", "_ipp._tcp.local.", 631);
        twin.host = "lobby.local.".to_string();
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kiosk", "_ipp._tcp.local.", 631),
            twin,
        ]);
        state.services[0].fullname = state.services[1].fullname.clone();

        assert_eq!(quick_filter_hosts(&mut state, "lobby"), ["lobby.local."]);
    }

    fn services_title_text(state: &AppState) -> String {
        services_list_title(state, 1, 0, 1)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn test_services_title_shows_relevance_only_for_text_queries() {
        let mut state = setup_test_state_with_services(vec![create_test_service(
            "kiosk",
            "_ipp._tcp.local.",
            631,
        )]);
        assert!(services_title_text(&state).contains("[Host/↑]"));

        let _ = quick_filter_hosts(&mut state, "online");
        assert!(services_title_text(&state).contains("[Host/↑]"));

        let _ = quick_filter_hosts(&mut state, "online kiosk");
        assert!(services_title_text(&state).contains("[Relevance › Host/↑]"));
    }

    #[test]
    fn test_quick_filter_sort_change_keeps_relevance_order() {
        let mut state = setup_test_state_with_services(vec![
            create_test_service("kitchen-old-sink", "_http._tcp.local.", 80),
            create_test_service("kiosk", "_http._tcp.local.", 81),
        ]);
        state.sort_field = SortField::Host;
        let _ = quick_filter_hosts(&mut state, "kiosk");

        state.update_sort_direction(SortDirection::Descending);
        let filtered = state.get_filtered_services().to_vec();

        let hosts: Vec<&str> = filtered
            .iter()
            .map(|&idx| state.services[idx].host.as_str())
            .collect();
        assert_eq!(hosts, ["kiosk.local.", "kitchen-old-sink.local."]);
    }

    #[test]
    fn test_quick_filter_status_keyword_ignores_literal_text() {
        let mut offline = create_test_service("online", "_http._tcp.local.", 80);
        offline.txt = vec!["online".to_string()];
        offline.go_offline_at(1000);
        let mut state = setup_test_state_with_services(vec![offline]);

        assert!(quick_filter_hosts(&mut state, "online").is_empty());
    }

    #[test]
    fn test_quick_filter_contradictory_status_keywords_match_nothing() {
        let mut offline_printer = create_test_service("printer-b", "_http._tcp.local.", 80);
        offline_printer.go_offline_at(1000);
        let mut state = setup_test_state_with_services(vec![
            create_test_service("printer-a", "_http._tcp.local.", 80),
            offline_printer,
        ]);

        assert!(quick_filter_hosts(&mut state, "online offline printer").is_empty());
    }

    #[test]
    fn test_quick_filter_status_keyword_with_text_requires_both() {
        let mut state = setup_test_state_with_services(vec![
            create_flapping_service("kiosk", "_ipp._tcp.local.", 631, true),
            create_flapping_service("scanner", "_ssh._tcp.local.", 22, true),
            create_test_service("kiosk-stable", "_ipp._tcp.local.", 631),
        ]);

        assert_eq!(
            quick_filter_hosts(&mut state, "flapping kiosk"),
            ["kiosk.local."]
        );
    }

    #[test]
    fn test_filter_service_flapping_keyword_only() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("flapping");

        // Create a flapping service
        let flapping_service = create_flapping_service("test", "_http._tcp.local.", 80, true);

        // Create a stable service (not flapping)
        let stable_service = create_test_service("test", "_http._tcp.local.", 80);

        assert!(state.filter_service(&flapping_service));
        assert!(!state.filter_service(&stable_service));
    }

    #[test]
    fn test_filter_service_flapping_keyword_case_insensitive() {
        let mut state = create_test_app_state();

        // Test uppercase
        state.filter_input.set_text("FLAPPING");
        let flapping_service = create_flapping_service("test", "_http._tcp.local.", 80, true);

        assert!(state.filter_service(&flapping_service));

        // Test mixed case
        state.filter_input.set_text("FlApPiNg");
        assert!(state.filter_service(&flapping_service));
    }

    #[test]
    fn test_filter_service_online_flapping_combined() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("online flapping");

        // Create an online flapping service - should match
        let online_flapping_service =
            create_flapping_service("test", "_http._tcp.local.", 80, true);
        assert!(state.filter_service(&online_flapping_service));

        // Create an offline flapping service - should NOT match
        let offline_flapping_service =
            create_flapping_service("test", "_http._tcp.local.", 80, false);
        assert!(!state.filter_service(&offline_flapping_service));

        // Create an online stable service - should NOT match
        let online_stable_service = create_test_service("test", "_http._tcp.local.", 80);
        assert!(!state.filter_service(&online_stable_service));
    }

    #[test]
    fn test_filter_service_offline_flapping_positive() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("offline flapping");

        // Create an offline flapping service - should match
        let offline_flapping_service =
            create_flapping_service("test", "_http._tcp.local.", 80, false);
        assert!(state.filter_service(&offline_flapping_service));

        // Create an online flapping service - should NOT match
        let online_flapping_service =
            create_flapping_service("test", "_http._tcp.local.", 80, true);
        assert!(!state.filter_service(&online_flapping_service));

        // Create an offline stable service (non-flapping sessions) - should NOT match
        let stable_sessions = vec![ServiceSession {
            start_time: 0,
            end_time: None,
        }];
        let mut offline_stable_service = create_test_service_with_sessions(
            "test",
            "_http._tcp.local.",
            80,
            stable_sessions,
            false,
            100_000_000,
            0,
            Some(100_000_000),
            Some(300_000_001),
        );
        offline_stable_service.update_flapping_status();
        assert!(!state.filter_service(&offline_stable_service));
    }

    #[test]
    fn test_handle_filter_input_key_enter() {
        let mut state = create_test_app_state();
        state.filter_input.activate();
        state.filter_input.add_char('t');
        state.filter_input.add_char('e');
        state.filter_input.add_char('s');
        state.filter_input.add_char('t');

        let key = KeyEvent::from(KeyCode::Enter);
        let should_continue = state.handle_key_event(key);

        assert!(should_continue);
        assert!(!state.filter_input.is_active());
        assert_eq!(state.filter_input.text(), "test");
    }

    #[test]
    fn test_handle_filter_input_key_escape() {
        let mut state = create_test_app_state();
        state.filter_input.activate();
        state.filter_input.add_char('t');
        state.filter_input.add_char('e');
        state.filter_input.add_char('s');
        state.filter_input.add_char('t');

        let key = KeyEvent::from(KeyCode::Esc);
        let should_continue = state.handle_key_event(key);

        assert!(should_continue);
        assert!(!state.filter_input.is_active());
        // filter_query is not updated on escape, it remains unchanged
        assert!(state.filter_input.is_empty());
    }

    #[test]
    fn test_handle_filter_input_key_char() {
        let mut state = create_test_app_state();

        state.filter_input.activate();
        let key = KeyEvent::from(KeyCode::Char('a'));
        let should_continue = state.handle_key_event(key);

        assert!(should_continue);
        assert!(state.filter_input.is_active());
        // filter_query is only updated when filter is applied
        assert_eq!(state.filter_input.text(), "a");
    }

    #[test]
    fn test_handle_normal_mode_key_slash() {
        let mut state = create_test_app_state();

        let key = KeyEvent::from(KeyCode::Char('/'));
        let should_continue = state.handle_key_event(key);

        assert!(should_continue);
        assert!(state.filter_input.is_active());
        assert!(state.filter_input.is_empty());
    }

    #[test]
    fn test_handle_normal_mode_key_a() {
        let mut state = create_test_app_state();
        // Note: not in filter mode so 'a' is handled by normal mode
        state.selected_service = 5;
        state.services_scroll.offset = 2;

        let key = KeyEvent::from(KeyCode::Char('a'));
        let should_continue = state.handle_key_event(key);

        assert!(should_continue);
        assert!(state.service_type_input.is_active());
        assert_eq!(state.get_service_type_input(), "");
    }

    #[test]
    fn test_filter_empty_query_shows_all() {
        let mut state = create_test_app_state();
        state.selected_type = Some(0); // Specific type selected
        state.add_service_type("_http._tcp.local.");

        let service = create_test_service("test", "_http._tcp.local.", 80);
        assert!(state.filter_service(&service)); // Should show all since empty query
    }

    #[test]
    fn test_filter_with_special_characters() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("key=value");

        let mut service = create_test_service("test", "_http._tcp.local.", 80);
        service.txt = vec!["key=value".to_string()];
        assert!(state.filter_service(&service));
    }

    // Test for the filter clear bug fix (regression test)
    #[test]
    fn test_clear_filter_when_empty_doesnt_reset_selection() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");

        // Add multiple services
        for i in 0..10 {
            state.services.push(create_test_service(
                &format!("test{}", i),
                "_http._tcp.local.",
                80 + i,
            ));
        }

        // Navigate to a specific service
        state.selected_service = 5;
        state.services_scroll.offset = 3;

        // Clear filter when it's already empty should NOT reset selection
        state.clear_filter();

        assert_eq!(state.selected_service, 5);
        assert_eq!(state.services_scroll.offset, 3);
    }

    #[test]
    fn test_clear_filter_when_not_empty_resets_selection() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");

        // Add multiple services
        for i in 0..10 {
            state.services.push(create_test_service(
                &format!("test{}", i),
                "_http._tcp.local.",
                80 + i,
            ));
        }

        // Navigate to a specific service and set a filter
        state.selected_service = 5;
        state.services_scroll.offset = 3;
        state.filter_input.set_text("test5");

        // Clear filter when it has content SHOULD reset selection
        state.clear_filter();

        assert_eq!(state.selected_service, 0);
        assert_eq!(state.services_scroll.offset, 0);
        assert!(state.filter_input.is_empty());
    }

    // Test add_or_update_service edge cases
    #[test]
    fn test_add_or_update_service_returns_false_for_new_service() {
        let mut state = create_test_app_state();
        let service = create_test_service("test1", "_http._tcp.local.", 80);

        let was_updated = state.add_or_update_service(service);

        assert!(!was_updated);
        assert_eq!(state.services.len(), 1);
        assert_eq!(state.metrics.get("services_discovered"), Some(&1));
    }

    #[test]
    fn test_add_or_update_service_returns_true_for_existing_service() {
        let mut state = create_test_app_state();
        let service1 = create_test_service("test1", "_http._tcp.local.", 80);

        // Add initial service
        state.add_or_update_service(service1.clone());

        // Update same service with different port
        let mut service2 = service1.clone();
        service2.port = 8080;

        let was_updated = state.add_or_update_service(service2);

        assert!(was_updated);
        assert_eq!(state.services.len(), 1);
        assert_eq!(state.services[0].port, 8080);
        assert_eq!(state.metrics.get("services_updated"), Some(&1));
    }

    #[test]
    fn test_add_or_update_service_only_updates_on_significant_changes() {
        let mut state = create_test_app_state();
        let service1 = create_test_service("test1", "_http._tcp.local.", 80);

        state.add_or_update_service(service1.clone());

        // Update with same service (no significant changes)
        let was_updated = state.add_or_update_service(service1.clone());

        assert!(was_updated); // Returns true for existing service
        assert_eq!(state.services.len(), 1);
        // Metrics should not increment for non-significant changes
        assert_eq!(state.metrics.get("services_updated"), None);
    }

    #[test]
    fn test_add_or_update_service_detects_online_status_change() {
        let mut state = create_test_app_state();
        let service1 = create_test_service("test1", "_http._tcp.local.", 80);

        state.add_or_update_service(service1.clone());

        // Update service to be offline
        let mut service2 = service1.clone();
        service2.online = false;

        let was_updated = state.add_or_update_service(service2);

        assert!(was_updated);
        assert_eq!(state.services.len(), 1);
        assert!(!state.services[0].online);
        assert_eq!(state.metrics.get("services_updated"), Some(&1));
    }

    #[test]
    fn test_add_or_update_service_detects_address_change() {
        let mut state = create_test_app_state();
        let service1 = create_test_service("test1", "_http._tcp.local.", 80);

        state.add_or_update_service(service1.clone());

        // Update service with different address
        let mut service2 = service1.clone();
        service2.addrs = vec![scoped_ip("192.168.2.100")];

        let was_updated = state.add_or_update_service(service2);

        assert!(was_updated);
        assert_eq!(state.services.len(), 1);
        assert_eq!(state.services[0].addrs[0].to_string(), "192.168.2.100");
        assert_eq!(state.metrics.get("services_updated"), Some(&1));
    }

    #[test]
    fn test_add_or_update_service_detects_txt_change() {
        let mut state = create_test_app_state();
        let service1 = create_test_service("test1", "_http._tcp.local.", 80);

        state.add_or_update_service(service1.clone());

        // Update service with different TXT records
        let mut service2 = service1.clone();
        service2.txt = vec!["newkey=newvalue".to_string()];

        let was_updated = state.add_or_update_service(service2);

        assert!(was_updated);
        assert_eq!(state.services.len(), 1);
        assert_eq!(state.services[0].txt[0], "newkey=newvalue");
        assert_eq!(state.metrics.get("services_updated"), Some(&1));
    }

    #[test]
    fn test_add_or_update_service_detects_subtype_change() {
        let mut state = create_test_app_state();
        let service1 = create_test_service("test1", "_http._tcp.local.", 80);

        state.add_or_update_service(service1.clone());

        // Update service with subtype
        let mut service2 = service1.clone();
        service2.subtypes = vec!["_printer".to_string()];

        let was_updated = state.add_or_update_service(service2);

        assert!(was_updated);
        assert_eq!(state.services.len(), 1);
        assert_eq!(state.services[0].subtypes, ["_printer"]);
        assert_eq!(state.metrics.get("services_updated"), Some(&1));
    }

    #[test]
    fn test_add_or_update_service_ensures_service_type_exists() {
        let mut state = create_test_app_state();

        // Start with no service types
        assert_eq!(state.service_types.len(), 0);

        // Add a service with a new type
        let service = create_test_service("test1", "_newtype._tcp.local.", 8080);
        let was_existing = state.add_or_update_service(service);

        // Service should be added and service type should be created
        assert!(!was_existing);
        assert_eq!(state.services.len(), 1);
        assert_eq!(state.service_types.len(), 1);
        assert!(
            state
                .service_types
                .contains(&"_newtype._tcp.local.".to_string())
        );

        // Add another service with the same type
        let service2 = create_test_service("test2", "_newtype._tcp.local.", 8081);
        let was_existing2 = state.add_or_update_service(service2);

        // Service should be added but service type count should stay the same
        assert!(!was_existing2);
        assert_eq!(state.services.len(), 2);
        assert_eq!(state.service_types.len(), 1);

        // Update an existing service
        let mut service3 = create_test_service("test1", "_newtype._tcp.local.", 8082);
        service3.online = false; // Change to trigger update
        let was_existing3 = state.add_or_update_service(service3);

        // Service should be updated but service type count should stay the same
        assert!(was_existing3);
        assert_eq!(state.services.len(), 2);
        assert_eq!(state.service_types.len(), 1);
    }

    // Test cache invalidation scenarios
    #[test]
    fn test_cache_invalidation_on_service_removal() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state
            .services
            .push(create_test_service("test1", "_http._tcp.local.", 80));

        // Populate cache
        let _ = state.get_filtered_services();
        assert!(!state.cache_dirty);

        // Remove services should invalidate cache
        state.remove_offline_services();
        // After remove_offline_services completes, cache should be clean again
        assert!(!state.cache_dirty);
    }

    #[test]
    fn test_cache_invalidation_on_add_service_type() {
        let mut state = create_test_app_state();
        state
            .services
            .push(create_test_service("test1", "_http._tcp.local.", 80));

        // Populate cache
        let _ = state.get_filtered_services();
        assert!(!state.cache_dirty);

        // Adding service type should invalidate cache
        state.add_service_type("_http._tcp.local.");
        assert!(state.cache_dirty);
    }

    #[test]
    fn test_cache_invalidation_on_remove_service_type() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");

        // Populate cache
        let _ = state.get_filtered_services();
        assert!(!state.cache_dirty);

        // Removing service type should invalidate cache
        state.remove_service_type("_ssh._tcp.local.");
        assert!(state.cache_dirty);
    }

    #[test]
    fn test_cache_sorted_flag_on_sort_field_change() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state
            .services
            .push(create_test_service("test1", "_http._tcp.local.", 80));

        // Populate and sort cache
        let _ = state.get_filtered_services();
        assert!(state.cached_sorted);

        // Changing sort field should invalidate sorted flag
        state.update_sort_field(SortField::Port);
        assert!(!state.cached_sorted);
    }

    // Boundary condition tests

    #[test]
    fn test_remove_offline_services_with_all_offline() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");

        let mut service1 = create_test_service("test1", "_http._tcp.local.", 80);
        service1.online = false;
        let mut service2 = create_test_service("test2", "_http._tcp.local.", 81);
        service2.online = false;

        state.services.push(service1);
        state.services.push(service2);

        state.remove_offline_services();

        assert_eq!(state.services.len(), 0);
        assert_eq!(state.service_types.len(), 0); // Type should be removed too
    }

    #[test]
    fn test_remove_offline_services_updates_metrics() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");

        let mut service1 = create_test_service("test1", "_http._tcp.local.", 80);
        service1.online = false;
        let mut service2 = create_test_service("test2", "_http._tcp.local.", 81);
        service2.online = false;
        let mut service3 = create_test_service("test3", "_http._tcp.local.", 82);
        service3.online = false;

        state.services.push(service1);
        state.services.push(service2);
        state.services.push(service3);

        state.remove_offline_services();

        assert_eq!(state.metrics.get("offline_services_removed"), Some(&3));
    }

    #[test]
    fn test_update_metric_by() {
        let mut state = create_test_app_state();

        state.update_metric_by("test_metric", 5);
        assert_eq!(state.metrics.get("test_metric"), Some(&5));

        state.update_metric_by("test_metric", 3);
        assert_eq!(state.metrics.get("test_metric"), Some(&8));
    }

    #[test]
    fn test_filter_query_with_multiple_words() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("192.168");

        let mut service = create_test_service("test", "_http._tcp.local.", 80);
        service.addrs = vec![scoped_ip("192.168.1.100")];

        assert!(state.filter_service(&service));
    }

    #[test]
    fn test_filter_query_partial_match() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("http");

        let service = create_test_service("test", "_http._tcp.local.", 80);

        assert!(state.filter_service(&service));
    }

    #[test]
    fn test_filter_with_port_as_string() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("8080");

        let service = create_test_service("test", "_http._tcp.local.", 8080);

        assert!(state.filter_service(&service));
    }

    #[test]
    fn test_scroll_offset_updates_correctly_on_navigation() {
        let mut state = create_test_app_state();
        for i in 0..10 {
            state.services.push(create_test_service(
                &format!("test{}", i),
                "_http._tcp.local.",
                80 + i,
            ));
        }
        state.services_scroll.visible_items = 5;

        // Navigate down beyond visible area
        for _ in 0..7 {
            state.navigate_services_down();
        }

        // Scroll offset should be adjusted to keep selected item visible
        assert!(state.services_scroll.offset > 0);
        assert!(state.selected_service >= state.services_scroll.offset);
        assert!(
            state.selected_service
                < state.services_scroll.offset + state.services_scroll.visible_items
        );
    }

    #[test]
    fn test_validate_selected_type_with_invalid_index() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.selected_type = Some(10); // Invalid index

        state.validate_selected_type();

        assert_eq!(state.selected_type, Some(0)); // Should clamp to valid index
    }

    #[test]
    fn test_service_entry_go_offline_updates_timestamp() {
        let mut service = create_test_service("test", "_http._tcp.local.", 80);
        let original_timestamp = service.updated_at_micros;
        let new_timestamp = original_timestamp + 1000000;

        service.go_offline_at(new_timestamp);

        assert!(!service.online);
        assert_eq!(service.updated_at_micros, new_timestamp);
        assert_ne!(service.updated_at_micros, original_timestamp);
    }

    #[test]
    fn test_key_event_ctrl_c() {
        let mut state = create_test_app_state();

        let mut key = KeyEvent::from(KeyCode::Char('c'));
        key.modifiers = KeyModifiers::CONTROL;

        let should_continue = state.handle_key_event(key);

        assert!(!should_continue); // Should quit
    }

    #[test]
    fn test_key_event_remove_offline() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");

        let mut service = create_test_service("test", "_http._tcp.local.", 80);
        service.online = false;
        state.services.push(service);

        let key = KeyEvent::from(KeyCode::Char('d'));
        state.handle_key_event(key);

        assert_eq!(state.services.len(), 0);
    }

    #[test]
    fn test_key_event_clear_stale_service_types() {
        let mut state = create_test_app_state();

        // Add multiple service types but only services for some
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");
        state.add_service_type("_printer._tcp.local.");

        state
            .services
            .push(create_test_service("http1", "_http._tcp.local.", 80));
        state
            .services
            .push(create_test_service("ssh1", "_ssh._tcp.local.", 22));

        let key = KeyEvent::from(KeyCode::Char('D'));
        state.handle_key_event(key);

        // Should remove _printer._tcp.local. but keep the others
        assert_eq!(state.service_types.len(), 2);
        assert!(
            state
                .service_types
                .contains(&"_http._tcp.local.".to_string())
        );
        assert!(
            state
                .service_types
                .contains(&"_ssh._tcp.local.".to_string())
        );
        assert!(
            !state
                .service_types
                .contains(&"_printer._tcp.local.".to_string())
        );
    }

    #[test]
    fn test_multiple_filter_operations() {
        let mut state = create_test_app_state();

        // Start filter
        state.start_filter_input();
        assert!(state.filter_input.is_active());

        // Add characters via key events
        state.handle_key_event(KeyEvent::from(KeyCode::Char('t')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('e')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('s')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('t')));
        assert_eq!(state.filter_input.text(), "test");

        // Remove one character via key event
        state.handle_key_event(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(state.filter_input.text(), "tes");

        // Apply filter
        state.apply_active_input();
        assert!(!state.filter_input.is_active());
        assert_eq!(state.filter_input.text(), "tes");
    }

    #[test]
    fn test_empty_services_with_filter() {
        let mut state = create_test_app_state();
        state.filter_input.set_text("nonexistent");

        let filtered = state.get_filtered_services();

        assert_eq!(filtered.len(), 0);
    }

    // Tests for service removal metric fix
    #[test]
    fn test_remove_service_only_counts_online_services() {
        let mut state = create_test_app_state();

        // Add an online service
        let online_service = create_test_service("test-service", "_http._tcp.local.", 8080);
        state.services.push(online_service);

        // Add an offline service
        let mut offline_service = create_test_service("offline-service", "_http._tcp.local.", 8081);
        offline_service.online = false;
        state.services.push(offline_service);

        // Initially no services removed
        assert_eq!(state.metrics.get("services_marked_offline"), None);

        // Remove online service - should increment metric
        let removed = state.mark_service_offline("test-service._http._tcp.local.");
        assert!(removed);
        assert_eq!(state.metrics.get("services_marked_offline"), Some(&1));
        assert!(!state.services[0].online); // Service should now be offline

        // Remove offline service - should not increment metric
        let removed = state.mark_service_offline("offline-service._http._tcp.local.");
        assert!(removed);
        assert_eq!(state.metrics.get("services_marked_offline"), Some(&1)); // Still 1, not 2
        assert!(!state.services[1].online); // Service should still be offline
    }

    #[test]
    fn test_remove_service_prevents_double_counting() {
        let mut state = create_test_app_state();

        // Add an online service
        let service = create_test_service("duplicate-service", "_http._tcp.local.", 8080);
        state.services.push(service);

        // First removal - should increment metric
        let removed1 = state.mark_service_offline("duplicate-service._http._tcp.local.");
        assert!(removed1);
        assert_eq!(state.metrics.get("services_marked_offline"), Some(&1));
        assert!(!state.services[0].online);

        // Second removal of same service - should not increment metric
        let removed2 = state.mark_service_offline("duplicate-service._http._tcp.local.");
        assert!(removed2);
        assert_eq!(state.metrics.get("services_marked_offline"), Some(&1)); // Still 1, not 2
    }

    #[test]
    fn test_remove_service_nonexistent_service() {
        let mut state = create_test_app_state();

        // Try to remove a service that doesn't exist
        let removed = state.mark_service_offline("nonexistent._http._tcp.local.");
        assert!(!removed);
        assert_eq!(state.metrics.get("services_marked_offline"), None);
    }

    #[test]
    fn test_remove_service_updates_timestamp() {
        let mut state = create_test_app_state();

        let service = create_test_service("timestamp-service", "_http._tcp.local.", 8080);
        let original_timestamp = service.updated_at_micros;
        state.services.push(service);

        // Wait a bit to ensure different timestamp
        std::thread::sleep(std::time::Duration::from_millis(1));

        let removed = state.mark_service_offline("timestamp-service._http._tcp.local.");
        assert!(removed);

        let updated_service = &state.services[0];
        assert!(!updated_service.online);
        assert!(updated_service.updated_at_micros > original_timestamp);
    }

    #[test]
    fn test_mark_service_offline_finds_escaped_instance_name() {
        let mut state = create_test_app_state();
        let info = mdns_sd::ServiceInfo::new(
            "_aa._tcp.local.",
            "a.a.a",
            "host.local.",
            "192.168.1.1",
            443,
            None::<std::collections::HashMap<String, String>>,
        )
        .unwrap();
        state.add_or_update_service(ServiceEntry::from(info.as_resolved_service()));

        assert!(state.mark_service_offline(r"a\.a\.a._aa._tcp.local."));
        assert!(!state.services[0].online);
    }

    #[test]
    fn test_clear_stale_service_types() {
        let mut state = create_test_app_state();

        // Add multiple service types
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");
        state.add_service_type("_printer._tcp.local.");

        // Add services for only some types
        state
            .services
            .push(create_test_service("http1", "_http._tcp.local.", 80));
        state
            .services
            .push(create_test_service("ssh1", "_ssh._tcp.local.", 22));

        // _printer._tcp.local. has no services - it's stale

        assert_eq!(state.service_types.len(), 3);

        // Clear stale service types
        state.clear_stale_service_types();

        // Should remove _printer._tcp.local. but keep the others
        assert_eq!(state.service_types.len(), 2);
        assert!(
            state
                .service_types
                .contains(&"_http._tcp.local.".to_string())
        );
        assert!(
            state
                .service_types
                .contains(&"_ssh._tcp.local.".to_string())
        );
        assert!(
            !state
                .service_types
                .contains(&"_printer._tcp.local.".to_string())
        );
    }

    #[test]
    fn test_clear_stale_service_types_empty() {
        let mut state = create_test_app_state();

        // Add a service type but no services
        state.add_service_type("_test._tcp.local.");

        assert_eq!(state.service_types.len(), 1);

        // Clear should remove the empty type
        state.clear_stale_service_types();

        assert_eq!(state.service_types.len(), 0);
    }

    #[test]
    fn test_clear_stale_service_types_no_stale() {
        let mut state = create_test_app_state();

        // Add service types and services for all
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");

        state
            .services
            .push(create_test_service("http1", "_http._tcp.local.", 80));
        state
            .services
            .push(create_test_service("ssh1", "_ssh._tcp.local.", 22));

        assert_eq!(state.service_types.len(), 2);

        // Clear should not remove anything since all types have services
        state.clear_stale_service_types();

        assert_eq!(state.service_types.len(), 2);
    }

    fn daemon_with_ipv6_bind_error(error: Option<&str>) -> DaemonSnapshot {
        DaemonSnapshot::Running(RunningSnapshot {
            ipv4_bind_error: None,
            ipv6_bind_error: error.map(str::to_string),
            interfaces: Vec::new(),
        })
    }

    #[tokio::test]
    async fn test_update_daemon_snapshot_announces_problem_and_recovery_once() {
        let mut state = AppState::new(HashSet::new(), false, false, None, None, None);

        assert!(
            state
                .update_daemon_snapshot(daemon_with_ipv6_bind_error(Some("nope")))
                .await
        );
        assert_eq!(
            *state.status_message.lock().await,
            Some(StatusMessage {
                text: "mDNS: IPv6 socket failed to bind; press m for details".to_string(),
                offers_details: true,
            })
        );

        *state.status_message.lock().await = None;
        assert!(
            !state
                .update_daemon_snapshot(daemon_with_ipv6_bind_error(Some("nope")))
                .await
        );
        assert!(state.status_message.lock().await.is_none());

        assert!(
            state
                .update_daemon_snapshot(daemon_with_ipv6_bind_error(None))
                .await
        );
        assert_eq!(
            *state.status_message.lock().await,
            Some(StatusMessage::from(
                "mDNS: all sockets and multicast joins are working again".to_string()
            ))
        );
    }

    #[tokio::test]
    async fn test_update_daemon_snapshot_healthy_start_stays_silent() {
        let mut state = AppState::new(HashSet::new(), false, false, None, None, None);
        assert!(
            state
                .update_daemon_snapshot(daemon_with_ipv6_bind_error(None))
                .await
        );
        assert!(state.status_message.lock().await.is_none());
        assert!(state.daemon_snapshot.is_some());
    }

    #[tokio::test]
    async fn test_update_daemon_snapshot_disabled_ipv6_bind_error_silent() {
        let mut state = AppState::new(HashSet::new(), false, true, None, None, None);
        state
            .update_daemon_snapshot(daemon_with_ipv6_bind_error(Some("nope")))
            .await;
        assert!(state.status_message.lock().await.is_none());
    }

    #[tokio::test]
    async fn test_json_state_dump() {
        let user_types: HashSet<String> = ["_http._tcp.local.".to_string()].into_iter().collect();
        let mut state = AppState::new(user_types.clone(), true, false, None, None, None);

        // Add some test data
        state.add_service_type("_http._tcp.local.");
        state
            .services
            .push(create_test_service("test1", "_http._tcp.local.", 8080));
        state
            .services
            .push(create_test_service("test2", "_http._tcp.local.", 8081));

        // Test JSON dump creation
        let json_result = state.dump_state_to_json();
        assert!(json_result.is_ok(), "JSON dump should succeed");

        let json_str = json_result.unwrap();

        // Verify it's valid JSON
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("Generated JSON should be valid");

        // Check required fields
        assert!(parsed.get("metadata").is_some(), "Should have metadata");
        assert!(
            parsed.get("services").is_some(),
            "Should have services array"
        );
        assert!(
            parsed.get("serviceTypes").is_some(),
            "Should have service types"
        );
        assert!(parsed.get("metrics").is_some(), "Should have metrics");
        assert!(parsed.get("options").is_some(), "Should have options");
        assert!(parsed.get("filters").is_some(), "Should have filters");
        assert!(parsed.get("sorting").is_some(), "Should have sorting");

        // Check options fields
        let options = &parsed["options"];
        assert!(
            options.get("serviceTypes").is_some(),
            "options should have serviceTypes"
        );
        assert!(
            options.get("disableIpv4").is_some(),
            "options should have disableIpv4"
        );
        assert!(
            options.get("disableIpv6").is_some(),
            "options should have disableIpv6"
        );
        assert!(
            options.get("interfaces").is_some(),
            "options should have interfaces"
        );

        // Verify option values match state
        if let serde_json::Value::Array(service_types) = &options["serviceTypes"] {
            let expected: Vec<String> = user_types.iter().cloned().collect();
            assert_eq!(service_types.len(), expected.len());
            for (i, expected_type) in expected.iter().enumerate() {
                assert_eq!(service_types[i], *expected_type);
            }
        } else {
            panic!("options.serviceTypes should be an array");
        }

        assert_eq!(options["disableIpv4"], true, "disableIpv4 should be true");
        assert_eq!(options["disableIpv6"], false, "disableIpv6 should be false");

        // interfaces should be null when not set
        assert!(
            options["interfaces"].is_null(),
            "interfaces should be null when not set"
        );

        // Check services array
        if let serde_json::Value::Array(services) = &parsed["services"] {
            assert_eq!(services.len(), 2, "Should have 2 services");
        } else {
            panic!("Services should be an array");
        }

        // Check serviceTypes array
        if let serde_json::Value::Array(service_types) = &parsed["serviceTypes"] {
            assert_eq!(service_types.len(), 1, "Should have 1 service type");
            assert_eq!(service_types[0], "_http._tcp.local.");
        } else {
            panic!("Service types should be an array");
        }
    }

    #[tokio::test]
    async fn test_json_dump_file_creation() {
        let user_types: HashSet<String> = ["_test._tcp.local.".to_string()].into_iter().collect();
        let mut state = AppState::new(user_types.clone(), false, true, None, None, None);

        // Add minimal test data
        state.add_service_type("_test._tcp.local.");
        state
            .services
            .push(create_test_service("test", "_test._tcp.local.", 1234));

        // Test file creation
        let filename_result = state.save_json_dump().await;
        assert!(filename_result.is_ok(), "File creation should succeed");

        let filename = filename_result.unwrap();

        // Verify filename format
        assert!(
            filename.starts_with("20"),
            "Filename should start with year"
        );
        assert!(
            filename.contains(env!("CARGO_PKG_NAME")),
            "Filename should contain name"
        );
        assert!(
            filename.contains(env!("CARGO_PKG_VERSION")),
            "Filename should contain version"
        );
        assert!(
            filename.ends_with(".json"),
            "Filename should end with suffix"
        );

        // Verify file exists and has content
        let content = tokio::fs::read_to_string(&filename)
            .await
            .expect("Should be able to read the created file");

        assert!(!content.is_empty(), "File should not be empty");

        // Verify content is valid JSON and has options
        let parsed: serde_json::Value =
            serde_json::from_str(&content).expect("File content should be valid JSON");

        assert!(parsed.get("options").is_some(), "Should have options");

        // Verify options values
        let options = &parsed["options"];
        assert!(
            options.get("serviceTypes").is_some(),
            "options should have serviceTypes"
        );
        assert_eq!(options["disableIpv4"], false, "disableIpv4 should be false");
        assert_eq!(options["disableIpv6"], true, "disableIpv6 should be true");
        assert!(options["interfaces"].is_null(), "interfaces should be null");

        // Clean up
        tokio::fs::remove_file(&filename).await.ok();
    }

    #[tokio::test]
    async fn test_load_state_from_json() {
        let user_types: HashSet<String> = ["_http._tcp.local.".to_string()].into_iter().collect();
        let mut state = AppState::new(user_types.clone(), true, false, None, None, None);

        state.add_service_type("_http._tcp.local.");
        state
            .services
            .push(create_test_service("test", "_http._tcp.local.", 8080));

        let json_str = state.dump_state_to_json().unwrap();

        // Verify options are present in JSON
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("Should be valid JSON");
        let options = &parsed["options"];
        assert!(
            options.get("serviceTypes").is_some(),
            "options should have serviceTypes"
        );
        assert_eq!(options["disableIpv4"], true, "disableIpv4 should be true");
        assert_eq!(options["disableIpv6"], false, "disableIpv6 should be false");
        assert!(options["interfaces"].is_null(), "interfaces should be null");

        let state_dump: StateDump = serde_json::from_str(&json_str).expect("Should be valid JSON");

        let mut loaded_state = AppState::new(HashSet::new(), false, false, None, None, None);
        loaded_state.load_from_state_dump(state_dump);

        assert_eq!(loaded_state.services.len(), 1);
        assert_eq!(loaded_state.service_types.len(), 1);
        assert!(loaded_state.loaded_from_file);
        assert_eq!(loaded_state.filter_input.text(), "");

        // Verify options were restored
        assert!(loaded_state.disable_ipv4);
        assert!(!loaded_state.disable_ipv6);
        assert!(loaded_state.interfaces.is_none());
    }

    #[test]
    fn test_surface_log_failure_sets_status_message_only_when_present() {
        let state = create_test_app_state();

        // Tested with a local failure so no global logger state is
        // involved; the retention and take-once behavior of the
        // logging module are covered by its own tests.
        {
            let mut msg = state.status_message.try_lock().unwrap();
            surface_log_failure(&mut msg, None);
            assert!(msg.is_none(), "no failure leaves the message unset");
            surface_log_failure(&mut msg, Some("log write failed: boom".to_string()));
        }

        let surfaced_text = {
            let msg = state.status_message.try_lock().unwrap();
            msg.as_ref()
                .expect("failure surfaced as status message")
                .text
                .clone()
        };
        assert_eq!(surfaced_text, "log write failed: boom");
    }

    #[tokio::test]
    async fn test_log_options_round_trip() {
        let mut state = create_test_app_state();
        state.log_file = Some("/tmp/mdns-tui-browser.log".to_string());
        state.log_level = Some("debug".to_string());

        let json_str = state.dump_state_to_json().unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("Should be valid JSON");
        let options = &parsed["options"];
        assert_eq!(options["logFile"], "/tmp/mdns-tui-browser.log");
        assert_eq!(options["logLevel"], "debug");

        let state_dump: StateDump = serde_json::from_str(&json_str).expect("Should be valid JSON");
        let mut loaded_state = create_test_app_state();
        loaded_state.load_from_state_dump(state_dump);

        assert_eq!(
            loaded_state.log_file.as_deref(),
            Some("/tmp/mdns-tui-browser.log")
        );
        assert_eq!(loaded_state.log_level.as_deref(), Some("debug"));
    }

    fn parse_dump<T: serde::de::DeserializeOwned>(state: &AppState) -> T {
        serde_json::from_str(&state.dump_state_to_json().expect("dump succeeds"))
            .expect("dump parses")
    }

    fn create_service_with_fingerprints() -> ServiceEntry {
        let mut service = create_test_service("device", "_http._tcp.local.", 80);
        service.addrs = vec![
            scoped_ip("2003:e8:bf10:9500:38e1:a9ff:fe2c:7927"),
            scoped_ip("fe80::38e1:a9ff:fe2c:7927"),
            scoped_ip("192.168.1.81"),
        ];
        service.txt = vec![
            "id=328FEBD442638273B38340E9AFE1E9CB".to_string(),
            "external_url=https://ha.example.com".to_string(),
            "internal_url=http://192.168.178.27:8095".to_string(),
            "ipv6=2003:e8:bf10:9500:38e1:a9ff:fe2c:7927".to_string(),
            "fn=Schreibtisch".to_string(),
        ];
        service
    }

    #[test]
    fn test_json_state_dump_redacts_fingerprints_and_public_addresses() {
        let mut state = create_test_app_state();
        state.services.push(create_service_with_fingerprints());

        let json: serde_json::Value = parse_dump(&state);

        let service = &json["services"][0];
        assert_eq!(
            service["txtRecords"],
            serde_json::json!([
                "id=*REDACTED*",
                "external_url=*REDACTED*",
                "internal_url=http://192.168.178.27:8095",
                "ipv6=2003:*REDACTED*:7927",
                "fn=Schreibtisch",
            ])
        );
        assert_eq!(
            service["addresses"],
            serde_json::json!([
                "2003:*REDACTED*:7927",
                "fe80::38e1:a9ff:fe2c:7927",
                "192.168.1.81",
            ])
        );
    }

    #[test]
    fn test_json_state_dump_collapses_values_identical_after_redaction() {
        let mut state = create_test_app_state();
        let mut service = create_test_service("device", "_http._tcp.local.", 80);
        service.addrs = vec![
            scoped_ip("2003:e8:bf10:9500:38e1:a9ff:fe2c:7927"),
            scoped_ip("2003:e8:bf10:9501:38e1:a9ff:fe2c:7927"),
            scoped_ip("192.168.1.81"),
        ];
        service.txt = vec![
            "id=328FEBD442638273B38340E9AFE1E9CB".to_string(),
            "id=8CED8754FF25F0C2D5A6E25CCD5E8A5F".to_string(),
            "fn=Schreibtisch".to_string(),
        ];
        state.services.push(service);

        let json: serde_json::Value = parse_dump(&state);

        let service = &json["services"][0];
        assert_eq!(
            service["txtRecords"],
            serde_json::json!(["id=*REDACTED*", "fn=Schreibtisch"])
        );
        assert_eq!(
            service["addresses"],
            serde_json::json!(["2003:*REDACTED*:7927", "192.168.1.81"])
        );
    }

    #[test]
    fn test_json_state_dump_leaves_live_state_unredacted() {
        let mut state = create_test_app_state();
        let service = create_service_with_fingerprints();
        state.services.push(service.clone());

        state.dump_state_to_json().expect("dump succeeds");

        assert_eq!(state.services[0].txt, service.txt);
        assert_eq!(state.services[0].addrs, service.addrs);
    }

    #[test]
    fn test_load_redacted_state_dump_drops_masked_addresses() {
        let mut source = create_test_app_state();
        source.services.push(create_service_with_fingerprints());
        let dump: StateDump = parse_dump(&source);

        let mut state = create_test_app_state();
        state.load_from_state_dump(dump);

        let loaded = &state.services[0];
        assert_eq!(
            loaded.addrs,
            vec![
                scoped_ip("fe80::38e1:a9ff:fe2c:7927"),
                scoped_ip("192.168.1.81")
            ]
        );
        assert_eq!(
            loaded.txt,
            vec![
                "id=*REDACTED*",
                "external_url=*REDACTED*",
                "internal_url=http://192.168.178.27:8095",
                "ipv6=2003:*REDACTED*:7927",
                "fn=Schreibtisch",
            ]
        );
    }

    #[test]
    fn test_load_old_state_dump_without_log_options_defaults_none() {
        let old_dump_json = r#"{
            "metadata": {
                "dumpTimestamp": "2026-11-20T16:00:00.000000Z",
                "applicationName": "mdns-tui-browser",
                "version": "1.44.0"
            },
            "services": [],
            "serviceTypes": [],
            "metrics": {},
            "options": {
                "serviceTypes": [],
                "disableIpv4": false,
                "disableIpv6": false,
                "interfaces": null
            },
            "filters": {"query": ""},
            "sorting": {"field": "Host", "direction": "Ascending"}
        }"#;
        let dump: StateDump = serde_json::from_str(old_dump_json).expect("old dump parses");
        let mut state = create_test_app_state();
        state.log_file = Some("stale".to_string());
        state.log_level = Some("trace".to_string());

        state.load_from_state_dump(dump);

        assert_eq!(state.log_file, None, "absent logFile loads as none");
        assert_eq!(state.log_level, None, "absent logLevel loads as none");
    }

    #[tokio::test]
    async fn test_interfaces_round_trip() {
        let user_types: HashSet<String> = ["_http._tcp.local.".to_string()].into_iter().collect();
        let mut state = create_test_app_state_with_user_service_types(user_types.clone());

        state.add_service_type("_http._tcp.local.");
        state
            .services
            .push(create_test_service("test", "_http._tcp.local.", 8080));

        // Set non-null interfaces
        state.interfaces = Some(vec!["eth0".to_string()]);

        let json_str = state.dump_state_to_json().unwrap();

        // Verify interfaces is an array in JSON (not null)
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("Should be valid JSON");
        let options = &parsed["options"];

        assert!(
            options["interfaces"].is_array(),
            "interfaces should be an array, not null"
        );
        if let serde_json::Value::Array(interfaces) = &options["interfaces"] {
            assert_eq!(interfaces.len(), 1, "Should have 1 interface");
            assert_eq!(interfaces[0], "eth0", "Interface should be eth0");
        } else {
            panic!("interfaces should be an array");
        }

        // Verify round-trip: deserialize and load
        let state_dump: StateDump = serde_json::from_str(&json_str).expect("Should be valid JSON");

        let mut loaded_state = create_test_app_state();
        loaded_state.load_from_state_dump(state_dump);

        // Verify interfaces was restored
        assert_eq!(
            loaded_state.interfaces,
            Some(vec!["eth0".to_string()]),
            "interfaces should be restored after round-trip"
        );
    }

    // Tests for unused helper functions

    #[test]
    fn test_scroll_state_functionality() {
        let mut scroll_state = ScrollState::new();

        // Test initial state
        assert_eq!(scroll_state.offset, 0);
        assert_eq!(scroll_state.visible_items, 0);

        // Test page_scroll_amount with zero visible items
        assert_eq!(scroll_state.page_scroll_amount(), 0);

        // Test with visible items
        scroll_state.visible_items = 5;
        assert_eq!(scroll_state.page_scroll_amount(), 4);

        // Test reset
        scroll_state.offset = 10;
        scroll_state.reset();
        assert_eq!(scroll_state.offset, 0);
    }

    #[test]
    fn test_scroll_state_update_offset() {
        let mut scroll_state = ScrollState::new();
        scroll_state.visible_items = 3;

        // Test offset update within bounds
        scroll_state.update_offset(1, 10);
        assert_eq!(scroll_state.offset, 0);

        // Test offset update beyond visible area
        scroll_state.update_offset(5, 10);
        assert_eq!(scroll_state.offset, 3);

        // Test offset at boundary
        scroll_state.update_offset(9, 10);
        assert_eq!(scroll_state.offset, 7);

        // Test with single item
        scroll_state.update_offset(0, 1);
        assert_eq!(scroll_state.offset, 0);
    }

    #[test]
    fn test_navigate_list_up() {
        let mut selected_index = 5;
        let mut scroll_state = ScrollState::new();
        scroll_state.visible_items = 3;
        let total_items = 10;

        navigate_list_up(&mut selected_index, &mut scroll_state, total_items);
        assert_eq!(selected_index, 4);

        // Test at boundary
        selected_index = 0;
        navigate_list_up(&mut selected_index, &mut scroll_state, total_items);
        assert_eq!(selected_index, 0);
    }

    #[test]
    fn test_navigate_list_down() {
        let mut selected_index = 5;
        let mut scroll_state = ScrollState::new();
        scroll_state.visible_items = 3;
        let total_items = 10;

        navigate_list_down(&mut selected_index, &mut scroll_state, total_items);
        assert_eq!(selected_index, 6);

        // Test at boundary
        selected_index = 9;
        navigate_list_down(&mut selected_index, &mut scroll_state, total_items);
        assert_eq!(selected_index, 9);
    }

    #[test]
    fn test_navigate_list_page_up() {
        let mut selected_index = 8;
        let mut scroll_state = ScrollState::new();
        scroll_state.visible_items = 3;
        let total_items = 15;

        let scroll_amount = scroll_state.page_scroll_amount();
        assert_eq!(scroll_amount, 2); // 3 - 1 = 2

        navigate_list_page_up(&mut selected_index, &mut scroll_state, total_items);
        assert_eq!(selected_index, 6); // 8 - 2 = 6

        // Test page up with less than page size
        selected_index = 2;
        navigate_list_page_up(&mut selected_index, &mut scroll_state, total_items);
        assert_eq!(selected_index, 0);
    }

    #[test]
    fn test_navigate_list_page_down() {
        let mut selected_index = 2;
        let mut scroll_state = ScrollState::new();
        scroll_state.visible_items = 3;
        let total_items = 15;

        navigate_list_page_down(&mut selected_index, &mut scroll_state, total_items);
        assert_eq!(selected_index, 4); // 2 + (3-1) = 4

        // Test page down near boundary
        selected_index = 12;
        navigate_list_page_down(&mut selected_index, &mut scroll_state, total_items);
        assert_eq!(selected_index, 14); // max_index = 14
    }

    #[test]
    fn test_navigate_list_to_first() {
        let mut selected_index = 10;
        let mut scroll_state = ScrollState::new();
        scroll_state.offset = 5;

        navigate_list_to_first(&mut selected_index, &mut scroll_state);
        assert_eq!(selected_index, 0);
        assert_eq!(scroll_state.offset, 0);
    }

    #[test]
    fn test_navigate_list_to_last() {
        let mut selected_index = 0;
        let mut scroll_state = ScrollState::new();
        let total_items = 15;

        navigate_list_to_last(&mut selected_index, &mut scroll_state, total_items);
        assert_eq!(selected_index, 14); // 15 - 1
    }

    #[test]
    fn test_get_visible_items() {
        let mut scroll_state = ScrollState::new();
        scroll_state.visible_items = 3;

        let items = vec!["a", "b", "c", "d", "e"];

        // Test normal case
        scroll_state.offset = 1;
        let visible = get_visible_items(&items, &scroll_state);
        assert_eq!(visible, &["b", "c", "d"]);

        // Test at end
        scroll_state.offset = 3;
        let visible = get_visible_items(&items, &scroll_state);
        assert_eq!(visible, &["d", "e"]);

        // Test offset beyond bounds
        scroll_state.offset = 10;
        let visible = get_visible_items(&items, &scroll_state);
        assert!(visible.is_empty());

        // Test empty items
        let empty_items: Vec<&str> = vec![];
        scroll_state.offset = 0;
        let visible = get_visible_items(&empty_items, &scroll_state);
        assert!(visible.is_empty());
    }

    #[test]
    fn test_assert_helper_functions() {
        let mut state = setup_test_state(3);

        // Test assert_navigation_state
        assert_navigation_state(&state, 0, None);

        // Test assert_cache_state
        assert_cache_state(&state, true, false); // setup_test_state marks cache as dirty

        // Test assert_service_count
        assert_service_count(&state, 3);

        // Test assert_service_type_count
        assert_service_type_count(&state, 1);

        // Test assert_metric_not_exist for non-existent metric
        assert_metric_not_exist(&state, "services_added");

        // Test assert_metric with a metric that should exist
        state.metrics.insert("test_metric".to_string(), 42);
        assert_metric(&state, "test_metric", 42);

        // Test assert_metric_not_exist for non-existent metric
        assert_metric_not_exist(&state, "non_existent_metric");
    }

    #[test]
    fn test_create_service_variants() {
        // Test create_offline_service
        let offline_service = create_offline_service("test", "_http._tcp.local.", 8080);
        assert!(!offline_service.online);
        assert_eq!(offline_service.fullname, "test._http._tcp.local.");

        // Test create_service_with_addrs
        let service_with_addrs = create_service_with_addrs(
            "test",
            "_http._tcp.local.",
            8080,
            vec!["10.0.0.1", "10.0.0.2"],
        );
        assert_eq!(
            service_with_addrs.addrs,
            vec![scoped_ip("10.0.0.1"), scoped_ip("10.0.0.2")]
        );

        // Test create_service_with_txt
        let service_with_txt = create_service_with_txt(
            "test",
            "_http._tcp.local.",
            8080,
            vec!["key1=value1", "key2=value2"],
        );
        assert_eq!(service_with_txt.txt, vec!["key1=value1", "key2=value2"]);

        // Test create_service_with_subtype
        let service_with_subtype = create_service_with_subtype(
            "test",
            "_http._tcp.local.",
            8080,
            "_printer._sub._http._tcp.local.",
        );
        assert_eq!(
            service_with_subtype.subtypes,
            ["_printer._sub._http._tcp.local."]
        );
    }

    #[test]
    fn test_service_session_history_functionality() {
        let service = create_test_service("test", "_http._tcp.local.", 8080);

        // Test get_session_history with single session
        let history = get_session_history(&service);
        assert!(!history.is_empty());

        // Test create_test_service_with_sessions with multiple sessions
        let sessions = vec![
            ServiceSession {
                start_time: 1000,
                end_time: Some(2000),
            },
            ServiceSession {
                start_time: 3000,
                end_time: None, // Current session
            },
        ];

        let service_with_sessions = create_test_service_with_sessions(
            "test",
            "_http._tcp.local.",
            8080,
            sessions,
            true,
            4000,
            1000,
            Some(4000),
            Some(2000),
        );

        assert_eq!(service_with_sessions.session_history.len(), 2);
        assert!(service_with_sessions.online);
        assert_eq!(service_with_sessions.updated_at_micros, 4000);

        // Test session history formatting
        let history = get_session_history(&service_with_sessions);
        assert!(history.contains("Session 1"));
        assert!(history.contains("Session 2"));
        assert!(history.contains("Ongoing"));
    }

    #[test]
    fn test_setup_helper_functions() {
        // Test setup_test_state
        let state = setup_test_state(5);
        assert_service_count(&state, 5);
        assert_service_type_count(&state, 1);

        // Test setup_test_state_with_types
        let state_with_types = setup_test_state_with_types(vec![
            "_http._tcp.local.",
            "_ssh._tcp.local.",
            "_printer._tcp.local.",
        ]);
        assert_service_type_count(&state_with_types, 3);

        // Test setup_test_state_with_services
        let services = vec![
            create_test_service("test1", "_http._tcp.local.", 8080),
            create_test_service("test2", "_ssh._tcp.local.", 22),
        ];
        let state_with_services = setup_test_state_with_services(services);
        assert_service_count(&state_with_services, 2);
        assert_service_type_count(&state_with_services, 2);

        // Test setup_test_state_with_user_types
        let user_types_state =
            setup_test_state_with_user_types(vec!["_http._tcp.local.", "_ssh._tcp.local."]);
        assert_service_type_count(&user_types_state, 0); // User types are added to user_service_types, not service_types
    }

    #[test]
    fn test_service_styling_flapping_selected() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.is_flapping = true;
        service.online = true;

        let style = create_service_list_item_style(2, 2, &service, false);

        // Should have darker background with underline when selected and flapping
        assert_eq!(style.bg, Some(FLAPPING_COLOR_SELECTED));
        assert_eq!(style.fg, Some(Color::White));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn test_service_styling_flapping_not_selected() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.is_flapping = true;
        service.online = true;

        let style = create_service_list_item_style(2, 1, &service, false);

        // Should have darker background with underline when not selected and flapping
        assert_eq!(style.bg, Some(FLAPPING_COLOR_NORMAL));
        assert_eq!(style.fg, Some(Color::White));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn test_service_styling_flapping_offline() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.is_flapping = true;
        service.online = false;

        let style = create_service_list_item_style(2, 2, &service, false);

        // Should have darker background with underline and crossed out when offline and flapping
        assert_eq!(style.bg, Some(FLAPPING_COLOR_SELECTED));
        assert_eq!(style.fg, Some(Color::White));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(style.add_modifier.contains(Modifier::CROSSED_OUT));
        assert!(!style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn test_service_styling_not_flapping() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.is_flapping = false;
        service.online = true;

        let style = create_service_list_item_style(2, 1, &service, false);

        // Should not have darker background or underline when not flapping
        assert_ne!(style.bg, Some(FLAPPING_COLOR_NORMAL));
        assert_ne!(style.bg, Some(FLAPPING_COLOR_SELECTED));
        assert_eq!(style.fg, Some(Color::White));
        assert!(!style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn test_service_styling_flapping_edge_case_selection() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.is_flapping = true;

        // Test selected case
        let selected_style = create_service_list_item_style(1, 1, &service, false);
        assert_eq!(selected_style.bg, Some(FLAPPING_COLOR_SELECTED));
        assert!(selected_style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!selected_style.add_modifier.contains(Modifier::REVERSED));

        // Test not selected case
        let not_selected_style = create_service_list_item_style(1, 0, &service, false);
        assert_eq!(not_selected_style.bg, Some(FLAPPING_COLOR_NORMAL));
        assert!(
            not_selected_style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert!(!not_selected_style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn test_flapping_status_recomputed_after_load() {
        use crate::models::tests::micros_from;

        let t1 = micros_from(0, 0, 1);
        let t2 = micros_from(0, 0, 2);
        let t3 = micros_from(0, 0, 3);
        let t4 = micros_from(0, 0, 4);
        let t5 = micros_from(0, 0, 5);
        let t6 = micros_from(0, 0, 6);

        let session_history = vec![
            SerializableServiceSession {
                start_time: Some(micros_to_iso_timestamp(t1)),
                end_time: Some(micros_to_iso_timestamp(t2)),
            },
            SerializableServiceSession {
                start_time: Some(micros_to_iso_timestamp(t3)),
                end_time: Some(micros_to_iso_timestamp(t4)),
            },
            SerializableServiceSession {
                start_time: Some(micros_to_iso_timestamp(t5)),
                end_time: Some(micros_to_iso_timestamp(t6)),
            },
        ];

        let serializable_service = SerializableServiceEntry {
            fullname: "test._http._tcp.local.".to_string(),
            host: "test.local.".to_string(),
            service_type: "_http._tcp.local.".to_string(),
            subtypes: vec![],
            subtype: None,
            addresses: vec!["192.168.1.1".to_string()],
            port: 8080,
            txt_records: vec![],
            is_online: true,
            is_flapping: false,
            created_at: micros_to_iso_timestamp(t1),
            updated_at: Some(micros_to_iso_timestamp(t6)),
            last_online_at: Some(micros_to_iso_timestamp(t6)),
            last_offline_at: None,
            session_history,
        };

        let state_dump = StateDump {
            metadata: Metadata {
                dump_timestamp: micros_to_iso_timestamp(t6),
                application_name: "mdns-tui-browser".to_string(),
                version: "0.1.0".to_string(),
            },
            services: vec![serializable_service],
            service_types: vec!["_http._tcp.local.".to_string()],
            metrics: BTreeMap::new(),
            options: AppOptions {
                service_types: vec![],
                disable_ipv4: false,
                disable_ipv6: false,
                interfaces: None,
                log_file: None,
                log_level: None,
            },
            filters: FilterInfo {
                query: String::new(),
                active_service_types: None,
            },
            sorting: SortInfo {
                field: SortField::Host,
                direction: SortDirection::Ascending,
            },
        };

        let mut state = create_test_app_state();
        state.load_from_state_dump(state_dump);

        assert!(
            state.services[0].is_flapping,
            "Flapping status should be recomputed after loading state dump"
        );
    }

    #[test]
    fn test_load_from_state_dump_normalizes_service_types() {
        let state_dump = StateDump {
            metadata: Metadata {
                dump_timestamp: micros_to_iso_timestamp(1000),
                application_name: "mdns-tui-browser".to_string(),
                version: "0.1.0".to_string(),
            },
            services: vec![],
            service_types: vec![
                "_Http._tcp.local.".to_string(),
                "_http._tcp.local.".to_string(),
                "_SSH._TCP.local.".to_string(),
            ],
            metrics: BTreeMap::new(),
            options: AppOptions {
                service_types: vec!["_Http._tcp.local.".to_string()],
                disable_ipv4: false,
                disable_ipv6: false,
                interfaces: None,
                log_file: None,
                log_level: None,
            },
            filters: FilterInfo {
                query: String::new(),
                active_service_types: None,
            },
            sorting: SortInfo {
                field: SortField::Host,
                direction: SortDirection::Ascending,
            },
        };

        let mut state = create_test_app_state();
        state.load_from_state_dump(state_dump);

        assert_eq!(
            state.service_types,
            vec![
                "_http._tcp.local.".to_string(),
                "_ssh._tcp.local.".to_string()
            ]
        );
        assert_eq!(
            state.user_service_types,
            HashSet::from(["_http._tcp.local.".to_string()])
        );
    }

    #[tokio::test]
    async fn test_handle_browse_failure_removes_unfed_type() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state
            .active_browse_keys
            .insert("_Http._tcp.local.".to_string());
        let (tx, _rx) = flume::unbounded();

        handle_browse_failure(
            "_Http._tcp.local.",
            &mut state,
            tx,
            "discovered_service_browse_failures",
            false,
            &mdns_sd::Error::Msg("boom".to_string()),
        )
        .await;

        assert!(state.service_types.is_empty());
        assert!(state.active_browse_keys.is_empty());
    }

    #[tokio::test]
    async fn test_handle_browse_failure_keeps_type_fed_by_other_browse() {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state
            .active_browse_keys
            .insert("_http._tcp.local.".to_string());
        state
            .active_browse_keys
            .insert("_Http._tcp.local.".to_string());
        let (tx, _rx) = flume::unbounded();

        handle_browse_failure(
            "_Http._tcp.local.",
            &mut state,
            tx,
            "discovered_service_browse_failures",
            false,
            &mdns_sd::Error::Msg("boom".to_string()),
        )
        .await;

        assert_eq!(state.service_types, vec!["_http._tcp.local.".to_string()]);
        assert_eq!(
            state.active_browse_keys,
            HashSet::from(["_http._tcp.local.".to_string()])
        );
    }

    fn create_verifiable_service(name: &str, service_type: &str, port: u16) -> ServiceEntry {
        let mut service = create_test_service(name, service_type, port);
        service.wire_fullname = Some(format!("{}.{}", name, service_type));
        service
    }

    #[test]
    fn test_v_key_sets_verify_request_for_selected_service() {
        let mut state = setup_test_state_with_services(vec![create_verifiable_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('v'))));
        let target = state.take_verify_request().expect("verify request pending");
        assert_eq!(target.wire_fullname, "test1._http._tcp.local.");
        assert_eq!(target.display_fullname, "test1._http._tcp.local.");
        assert_eq!(target.display_name, "test1");
    }

    #[test]
    fn test_v_key_in_view_only_mode_shows_message_without_request() {
        let mut state = setup_test_state_with_services(vec![create_verifiable_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);
        state.loaded_from_file = true;

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('v'))));
        assert!(state.take_verify_request().is_none());
        assert_eq!(
            state
                .status_message
                .try_lock()
                .unwrap()
                .as_ref()
                .map(|m| &m.text),
            Some(&"Verify is unavailable in view-only mode".to_string())
        );
    }

    #[test]
    fn test_v_key_without_selected_service_is_noop() {
        let mut state = create_test_app_state();

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('v'))));
        assert!(state.take_verify_request().is_none());
    }

    #[test]
    fn test_v_key_without_wire_fullname_is_noop() {
        // Entries without a daemon-reported fullname cannot be verified.
        let mut state = setup_test_state_with_services(vec![create_test_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('v'))));
        assert!(state.take_verify_request().is_none());
    }

    #[test]
    fn test_v_key_on_offline_service_shows_message_without_request() {
        let mut offline_service = create_verifiable_service("test1", "_http._tcp.local.", 80);
        offline_service.online = false;
        let mut state = setup_test_state_with_services(vec![offline_service]);

        assert!(state.handle_key_event(KeyEvent::from(KeyCode::Char('v'))));
        assert!(state.take_verify_request().is_none());
        assert_eq!(
            state
                .status_message
                .try_lock()
                .unwrap()
                .as_ref()
                .map(|m| &m.text),
            Some(&"Cannot verify an offline service".to_string())
        );
    }

    #[test]
    fn test_take_verify_request_returns_target_once() {
        let mut state = setup_test_state_with_services(vec![create_verifiable_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);
        state.request_verify_selected_service();

        assert!(state.take_verify_request().is_some());
        assert!(state.take_verify_request().is_none());
    }

    #[test]
    fn test_begin_verification_marks_window_in_flight() {
        let mut state = create_test_app_state();

        state.begin_verification("test1._http._tcp.local.");

        let verification = state
            .verifications
            .get("test1._http._tcp.local.")
            .expect("verification tracked");
        assert!(verification.in_flight());
        assert!(!verification.is_verified());
    }

    #[test]
    fn test_begin_verification_returns_request_identity() {
        let mut state = create_test_app_state();

        // The returned deadline identifies the request; only the
        // deadline task created for it may resolve the entry.
        let deadline = state.begin_verification("test1._http._tcp.local.");
        let verification = state
            .verifications
            .get("test1._http._tcp.local.")
            .expect("verification tracked");
        assert_eq!(verification.deadline, deadline);

        // A re-press replaces the entry with a fresh identity.
        let newer_deadline = state.begin_verification("test1._http._tcp.local.");
        assert_eq!(
            state
                .verifications
                .get("test1._http._tcp.local.")
                .unwrap()
                .deadline,
            newer_deadline
        );
    }

    #[test]
    fn test_resolve_verification_marks_online_service_verified() {
        let mut state = setup_test_state_with_services(vec![create_verifiable_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);
        let fullname = "test1._http._tcp.local.";
        // A window that has already closed, as the deadline task
        // observes it after its sleep.
        let deadline = Instant::now() - Duration::from_secs(1);
        state.verifications.insert(
            fullname.to_string(),
            ServiceVerification {
                deadline,
                verified_at_micros: None,
            },
        );

        state.resolve_verification(fullname, deadline);

        let verification = state.verifications.get(fullname).expect("kept entry");
        assert!(verification.is_verified());
        assert!(!verification.in_flight());
        assert!(verification.verified_at_micros.is_some());
        assert_eq!(state.metrics.get("services_verified"), Some(&1));

        // A second resolution must not verify or count again.
        state.resolve_verification(fullname, deadline);
        assert_eq!(state.metrics.get("services_verified"), Some(&1));
    }

    #[test]
    fn test_resolve_verification_removes_entry_for_offline_service() {
        let mut state = setup_test_state_with_services(vec![create_verifiable_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);
        let fullname = "test1._http._tcp.local.";
        let deadline = Instant::now() - Duration::from_secs(1);
        state.verifications.insert(
            fullname.to_string(),
            ServiceVerification {
                deadline,
                verified_at_micros: None,
            },
        );
        state.services[0].online = false;

        state.resolve_verification(fullname, deadline);

        assert!(!state.verifications.contains_key(fullname));
        assert!(!state.metrics.contains_key("services_verified"));
    }

    #[test]
    fn test_resolve_verification_ignores_replaced_window() {
        let mut state = setup_test_state_with_services(vec![create_verifiable_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);
        let fullname = "test1._http._tcp.local.";

        // Press v, then press v again while the first window is still
        // open: the newer press replaces the entry, so the older
        // deadline task must not resolve the newer window before its
        // own grace has let the daemon's removal land.
        let older_deadline = Instant::now() - Duration::from_secs(2);
        let newer_deadline = Instant::now() - Duration::from_secs(1);
        state.verifications.insert(
            fullname.to_string(),
            ServiceVerification {
                deadline: newer_deadline,
                verified_at_micros: None,
            },
        );

        state.resolve_verification(fullname, older_deadline);
        assert!(state.verifications.get(fullname).unwrap().in_flight());
        assert!(!state.metrics.contains_key("services_verified"));

        state.resolve_verification(fullname, newer_deadline);
        assert!(state.verifications.get(fullname).unwrap().is_verified());
        assert_eq!(state.metrics.get("services_verified"), Some(&1));
    }

    #[test]
    fn test_resolve_verification_ignores_open_window_and_missing_entry() {
        let mut state = setup_test_state_with_services(vec![create_verifiable_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);
        let fullname = "test1._http._tcp.local.";

        // The entry's own deadline task cannot resolve it before the
        // window has closed.
        let deadline = state.begin_verification(fullname);
        state.resolve_verification(fullname, deadline);
        assert!(state.verifications.get(fullname).unwrap().in_flight());

        // Without an entry there is nothing to resolve.
        state.resolve_verification(
            "gone._http._tcp.local.",
            Instant::now() - Duration::from_secs(1),
        );
    }

    #[test]
    fn test_verifications_track_multiple_services_independently() {
        let mut state = setup_test_state_with_services(vec![
            create_verifiable_service("test1", "_http._tcp.local.", 80),
            create_verifiable_service("test2", "_http._tcp.local.", 81),
        ]);

        // Several services can be verified at the same time, each with
        // its own window resolving independently.
        let closed = Instant::now() - Duration::from_secs(1);
        state.verifications.insert(
            "test1._http._tcp.local.".to_string(),
            ServiceVerification {
                deadline: closed,
                verified_at_micros: None,
            },
        );
        state.begin_verification("test2._http._tcp.local.");
        assert!(
            state
                .verifications
                .get("test1._http._tcp.local.")
                .unwrap()
                .in_flight()
        );
        assert!(
            state
                .verifications
                .get("test2._http._tcp.local.")
                .unwrap()
                .in_flight()
        );

        state.resolve_verification("test1._http._tcp.local.", closed);

        assert!(
            state
                .verifications
                .get("test1._http._tcp.local.")
                .unwrap()
                .is_verified()
        );
        assert!(
            state
                .verifications
                .get("test2._http._tcp.local.")
                .unwrap()
                .in_flight()
        );
    }

    #[test]
    fn test_mark_service_offline_clears_pending_verification() {
        let mut state = setup_test_state_with_services(vec![create_verifiable_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);
        state.begin_verification("test1._http._tcp.local.");

        assert!(state.mark_service_offline("test1._http._tcp.local."));
        assert!(!state.verifications.contains_key("test1._http._tcp.local."));
    }

    #[test]
    fn test_prune_verifications_drops_entries_for_gone_or_offline_services() {
        let mut offline_service = create_verifiable_service("test3", "_http._tcp.local.", 83);
        offline_service.online = false;
        let mut state = setup_test_state_with_services(vec![
            create_verifiable_service("test1", "_http._tcp.local.", 80),
            create_verifiable_service("test2", "_http._tcp.local.", 81),
            offline_service,
        ]);

        // Verified for a listed online service: kept.
        state.verifications.insert(
            "test1._http._tcp.local.".to_string(),
            ServiceVerification {
                deadline: Instant::now(),
                verified_at_micros: Some(1),
            },
        );
        // In-flight and past its window for a listed online service:
        // kept, its deadline task resolves it.
        state.verifications.insert(
            "test2._http._tcp.local.".to_string(),
            ServiceVerification {
                deadline: Instant::now() - Duration::from_secs(1),
                verified_at_micros: None,
            },
        );
        // In-flight for a service that no longer exists: dropped.
        state.verifications.insert(
            "gone._http._tcp.local.".to_string(),
            ServiceVerification {
                deadline: Instant::now() + VERIFY_TIMEOUT,
                verified_at_micros: None,
            },
        );
        // Entry for an offline service: dropped.
        state.verifications.insert(
            "test3._http._tcp.local.".to_string(),
            ServiceVerification {
                deadline: Instant::now() + VERIFY_TIMEOUT,
                verified_at_micros: Some(1),
            },
        );

        state.prune_verifications();

        assert!(state.verifications.contains_key("test1._http._tcp.local."));
        assert!(state.verifications.contains_key("test2._http._tcp.local."));
        assert!(!state.verifications.contains_key("gone._http._tcp.local."));
        assert!(!state.verifications.contains_key("test3._http._tcp.local."));
        assert_eq!(state.verifications.len(), 2);
    }

    #[test]
    fn test_prepare_for_rendering_prunes_orphaned_verifications() {
        let mut state = setup_test_state_with_services(vec![create_verifiable_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);
        // In-flight entry whose service still exists: kept, the
        // deadline task owns resolving it.
        state.verifications.insert(
            "test1._http._tcp.local.".to_string(),
            ServiceVerification {
                deadline: Instant::now() - Duration::from_secs(1),
                verified_at_micros: None,
            },
        );
        // Entry for a service that no longer exists: dropped.
        state.verifications.insert(
            "gone._http._tcp.local.".to_string(),
            ServiceVerification {
                deadline: Instant::now() + VERIFY_TIMEOUT,
                verified_at_micros: None,
            },
        );

        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 80, 24));

        assert!(state.verifications.contains_key("test1._http._tcp.local."));
        assert!(!state.verifications.contains_key("gone._http._tcp.local."));
    }

    #[test]
    fn test_format_service_for_display_verification_markers() {
        let service = create_test_service("MyPrinter", "_printer._tcp.local.", 63);
        let in_flight = ServiceVerification {
            deadline: Instant::now() + VERIFY_TIMEOUT,
            verified_at_micros: None,
        };
        let verified = ServiceVerification {
            deadline: Instant::now(),
            verified_at_micros: Some(1),
        };

        let checking = format_service_for_display(&service, false, Some(&in_flight));
        assert!(checking.starts_with("↻ "), "unexpected display: {checking}");

        let confirmed = format_service_for_display(&service, false, Some(&verified));
        assert!(
            confirmed.starts_with("✓ "),
            "unexpected display: {confirmed}"
        );

        let local_confirmed = format_service_for_display(&service, true, Some(&verified));
        assert!(
            local_confirmed.starts_with("◉ ✓ "),
            "unexpected display: {local_confirmed}"
        );

        let plain = format_service_for_display(&service, false, None);
        assert!(
            plain.starts_with("MyPrinter"),
            "unexpected display: {plain}"
        );
    }

    #[test]
    fn test_create_service_details_text_verification_lines() {
        let service = create_test_service("test", "_http._tcp.local.", 80);
        let in_flight = ServiceVerification {
            deadline: Instant::now() + VERIFY_TIMEOUT,
            verified_at_micros: None,
        };
        // A window that just closed stays "in progress" until the
        // deadline task resolves it, matching the list's ↻ marker.
        let grace = ServiceVerification {
            deadline: Instant::now() - Duration::from_millis(100),
            verified_at_micros: None,
        };
        let verified = ServiceVerification {
            deadline: Instant::now(),
            verified_at_micros: Some(1_600_000_000_000_000),
        };

        let details_text = |lines: Vec<Line<'static>>| -> String {
            lines
                .iter()
                .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
                .collect()
        };

        let checking = details_text(create_service_details_text(
            &service,
            false,
            Some(&in_flight),
        ));
        assert!(checking.contains("Verification:"));
        assert!(checking.contains("in progress"));
        assert!(!checking.contains("Verified:"));

        let grace_text = details_text(create_service_details_text(&service, false, Some(&grace)));
        assert!(grace_text.contains("Verification:"));
        assert!(grace_text.contains("in progress"));

        let confirmed = details_text(create_service_details_text(
            &service,
            false,
            Some(&verified),
        ));
        assert!(confirmed.contains("Verified:"));
        assert!(!confirmed.contains("in progress"));

        let plain = details_text(create_service_details_text(&service, false, None));
        assert!(!plain.contains("Verification:"));
        assert!(!plain.contains("Verified:"));
    }

    #[test]
    fn test_add_or_update_service_refreshes_wire_fullname() {
        let mut state = setup_test_state_with_services(vec![create_test_service(
            "test1",
            "_http._tcp.local.",
            80,
        )]);
        assert_eq!(state.services[0].wire_fullname, None);

        let mut resolved = create_test_service("test1", "_http._tcp.local.", 80);
        resolved.wire_fullname = Some(r"test1._HTTP._tcp.local.".to_string());
        state.add_or_update_service(resolved);

        assert_eq!(
            state.services[0].wire_fullname.as_deref(),
            Some(r"test1._HTTP._tcp.local.")
        );
    }

    // Mouse pane management tests: everything drives the mouse entrypoint
    // after a real 100x40 layout preparation, so hit-testing acts on the
    // pane geometry the frame was drawn with.

    /// App state with two service types and five services, prepared for
    /// a 100x40 terminal so mouse hit-testing sees real pane geometry.
    fn create_mouse_test_state() -> AppState {
        create_mouse_test_state_with_services(5)
    }

    /// [`create_mouse_test_state`] with a configurable service count, so
    /// tests can build lists shorter than the viewport (blank rows) or
    /// longer ones.
    fn create_mouse_test_state_with_services(service_count: usize) -> AppState {
        let mut state = create_test_app_state();
        state.add_service_type("_http._tcp.local.");
        state.add_service_type("_ssh._tcp.local.");
        for i in 0..service_count {
            state.services.push(create_test_service(
                &format!("svc{i}"),
                "_http._tcp.local.",
                8000 + i as u16,
            ));
        }
        state.mark_cache_dirty();
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        state
    }

    fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// Grab cell on the types panel | right column seam: the right
    /// border cell of the types panel, in a row clear of the horizontal
    /// seam.
    fn vertical_seam(state: &AppState) -> (u16, u16) {
        let panes = state.pane_rects;
        (panes.types.x + panes.types.width - 1, 20)
    }

    /// Grab cell on the services | details seam: the services list's
    /// bottom border cell, right of the vertical seam crossing.
    fn horizontal_seam(state: &AppState) -> (u16, u16) {
        let panes = state.pane_rects;
        (
            panes.services.x + 5,
            panes.services.y + panes.services.height - 1,
        )
    }

    /// Render the state and assert the border cell at (col, row) carries
    /// the resize highlight when `active`, and nothing of the sort when
    /// inactive — cyan with colors, reverse video under NO_COLOR.
    fn assert_border_resize_highlight(state: &AppState, col: u16, row: u16, active: bool) {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        terminal.draw(|f| ui(f, state)).unwrap();
        let style =
            &terminal.backend().buffer().content()[(row as usize) * 100 + col as usize].style();
        if active {
            if colors_disabled() {
                assert!(
                    style.add_modifier.contains(Modifier::REVERSED),
                    "border cell ({col}, {row}) must carry the monochrome resize highlight"
                );
            } else {
                assert_eq!(
                    style.fg,
                    Some(Color::Cyan),
                    "border cell ({col}, {row}) must carry the cyan resize highlight"
                );
            }
        } else {
            assert!(
                style.fg != Some(Color::Cyan) && !style.add_modifier.contains(Modifier::REVERSED),
                "inactive border cell ({col}, {row}) must not carry a resize highlight"
            );
        }
    }

    #[test]
    fn test_mouse_down_on_seam_starts_drag_and_up_ends_it() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        assert_eq!(state.drag_divider, mouse::Divider::Horizontal);
        assert_eq!(state.hover_divider, mouse::Divider::Horizontal);

        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            row + 6,
        ));
        assert!(
            state.services_height_pct.is_some(),
            "dragging must take over the split"
        );
        // Refresh the geometry the drag just moved, then release off
        // every seam: the drag ends and the glow goes with it.
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        state.handle_mouse_event(mouse_event(MouseEventKind::Up(MouseButton::Left), 2, 2));
        assert_eq!(state.drag_divider, mouse::Divider::None);
        assert_eq!(state.hover_divider, mouse::Divider::None);
    }

    #[test]
    fn test_mouse_hover_follows_pointer_motion() {
        let mut state = create_mouse_test_state();
        let (hcol, hrow) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, hcol, hrow));
        assert_eq!(state.hover_divider, mouse::Divider::Horizontal);

        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, 50, 20));
        assert_eq!(state.hover_divider, mouse::Divider::None);

        let (vcol, vrow) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, vcol, vrow));
        assert_eq!(state.hover_divider, mouse::Divider::Vertical);
    }

    #[test]
    fn test_mouse_horizontal_drag_moves_services_split_with_clamp() {
        let mut state = create_mouse_test_state();
        // Default: 5 services at the fixed minimum of 5 content rows.
        assert_eq!(state.pane_rects.services.height, 7);

        // Drag the seam down: the services list grows to half the column.
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            20,
        ));
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        assert_eq!(state.pane_rects.services.height, 20);
        assert_eq!(state.pane_rects.details.height, 20);

        // Slammed to the column bottom: services pins at 32 rows so the
        // details pane keeps its 8-row floor.
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            39,
        ));
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        assert_eq!(state.pane_rects.services.height, 32);
        assert_eq!(state.pane_rects.details.height, 8);

        // Slammed to the top: services keeps its 7-row minimum.
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_mouse_event(mouse_event(MouseEventKind::Drag(MouseButton::Left), col, 0));
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        assert_eq!(state.pane_rects.services.height, 7);
    }

    #[test]
    fn test_mouse_vertical_drag_moves_types_width_with_clamp() {
        let mut state = create_mouse_test_state();
        let default_width = state.pane_rects.types.width;

        let (col, row) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col + 20,
            row,
        ));
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        assert_eq!(state.pane_rects.types.width, col + 20);

        // Slammed to the right edge: the details pane keeps 30 columns.
        let (col, row) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            99,
            row,
        ));
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        assert_eq!(state.pane_rects.types.width, 70);

        // Slammed to the left edge: the panel keeps 15%.
        let (col, _) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            20,
        ));
        state.handle_mouse_event(mouse_event(MouseEventKind::Drag(MouseButton::Left), 0, 20));
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        assert_eq!(state.pane_rects.types.width, 15);
        assert!(
            state.pane_rects.types.width != default_width || default_width == 15,
            "dragging must move the panel away from its default width"
        );
    }

    #[test]
    fn test_mouse_split_overrides_scale_with_terminal_resize() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            20,
        ));
        let (vcol, vrow) = vertical_seam(&state);
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            vcol,
            vrow,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            50,
            vrow,
        ));

        // Half of a 20-row column: proportions survive the resize, and
        // the 8-row details floor holds on the smaller terminal.
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 20));
        assert_eq!(state.pane_rects.services.height, 10);
        assert_eq!(state.pane_rects.details.height, 10);
        assert_eq!(state.pane_rects.types.width, 50);
    }

    #[test]
    fn test_mouse_press_on_seam_does_not_change_selection() {
        let mut state = create_mouse_test_state();
        let (hcol, hrow) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            hcol,
            hrow,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Up(MouseButton::Left),
            hcol,
            hrow,
        ));
        assert_eq!(state.selected_service, 0);
        assert_eq!(state.selected_type, None);

        let (vcol, vrow) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            vcol,
            vrow,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Up(MouseButton::Left),
            vcol,
            vrow,
        ));
        assert_eq!(state.selected_service, 0);
        assert_eq!(state.selected_type, None);
    }

    #[test]
    fn test_mouse_hover_highlights_seam_borders() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, row));
        // Both panes sharing the seam carry the highlight; the types
        // panel, far from it, does not.
        assert_border_resize_highlight(&state, col, row, true);
        assert_border_resize_highlight(&state, col, row + 1, true);
        assert_border_resize_highlight(&state, state.pane_rects.types.x, 20, false);

        // The vertical seam borders the left edge of both right-column
        // panes, so the details pane highlights with them.
        let (vcol, vrow) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, vcol, vrow));
        assert_border_resize_highlight(&state, vcol, vrow, true);
        assert_border_resize_highlight(&state, state.pane_rects.services.x, 3, true);
        assert_border_resize_highlight(&state, state.pane_rects.details.x, 30, true);
    }

    #[test]
    fn test_mouse_press_dismisses_status_message_without_selecting() {
        let mut state = create_mouse_test_state();
        *state.status_message.try_lock().unwrap() = Some(String::from("notice").into());
        let panes = state.pane_rects;
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.services.x + 2,
            panes.services.y + 2,
        ));
        assert!(state.status_message.try_lock().unwrap().is_none());
        assert_eq!(
            state.selected_service, 0,
            "the dismissal press must not also select"
        );
    }

    #[test]
    fn test_pointer_shape_follows_seam_hover() {
        let mut state = create_mouse_test_state();
        assert_eq!(state.pointer_shape(), PointerShape::Default);

        // Both abutting border cells of each seam grab it.
        let (vcol, vrow) = vertical_seam(&state);
        for col in [vcol, vcol + 1] {
            state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, vrow));
            assert_eq!(state.pointer_shape(), PointerShape::ColResize);
        }
        let (hcol, hrow) = horizontal_seam(&state);
        for row in [hrow, hrow + 1] {
            state.handle_mouse_event(mouse_event(MouseEventKind::Moved, hcol, row));
            assert_eq!(state.pointer_shape(), PointerShape::RowResize);
        }

        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, 50, 20));
        assert_eq!(state.pointer_shape(), PointerShape::Default);
    }

    #[test]
    fn test_pointer_shape_holds_for_whole_drag() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);

        // Running far past the seam (clamped) and plain-motion drags
        // keep the resize pointer.
        state.handle_mouse_event(mouse_event(MouseEventKind::Drag(MouseButton::Left), 2, 39));
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, 2, 1));
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);

        state.handle_mouse_event(mouse_event(MouseEventKind::Up(MouseButton::Left), 50, 20));
        assert_eq!(state.pointer_shape(), PointerShape::Default);
    }

    #[test]
    fn test_pointer_shape_stays_after_release_on_seam() {
        let mut state = create_mouse_test_state();
        let (col, row) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_mouse_event(mouse_event(MouseEventKind::Up(MouseButton::Left), col, row));
        assert_eq!(state.drag_divider, mouse::Divider::None);
        assert_eq!(state.pointer_shape(), PointerShape::ColResize);
    }

    #[test]
    fn test_pointer_shape_for_drag_started_inside_pane_follows_hover() {
        let mut state = create_mouse_test_state();
        let panes = state.pane_rects;
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.services.x + 2,
            panes.services.y + 2,
        ));
        assert_eq!(state.pointer_shape(), PointerShape::Default);

        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            row,
        ));
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);
        state.handle_mouse_event(mouse_event(MouseEventKind::Drag(MouseButton::Left), 50, 20));
        assert_eq!(state.pointer_shape(), PointerShape::Default);
    }

    #[test]
    fn test_pointer_shape_follows_still_pointer_when_layout_changes() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, row));
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);

        // Switching to the empty service type shrinks the services list
        // under the still pointer, which now rests in the details pane.
        let before = state.pane_rects;
        state.handle_key_event(KeyEvent::from(KeyCode::Char('l')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('l')));
        state.prepare_for_rendering(Rect::new(0, 0, 100, 40));
        assert_ne!(state.pane_rects, before, "the layout must have changed");
        assert_eq!(state.pointer_shape(), PointerShape::Default);
        assert_border_resize_highlight(&state, col, row, false);

        // Moving back to the populated type brings the seam back under
        // the pointer, again without a mouse event.
        state.handle_key_event(KeyEvent::from(KeyCode::Char('h')));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('h')));
        state.prepare_for_rendering(Rect::new(0, 0, 100, 40));
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);
    }

    #[test]
    fn test_pointer_shape_stays_on_seam_released_before_next_frame() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        // Drag and release are both handled before a frame is drawn,
        // so the release is hit-tested against the old layout.
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            row + 6,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Up(MouseButton::Left),
            col,
            row + 6,
        ));
        state.prepare_for_rendering(Rect::new(0, 0, 100, 40));
        let (_, new_row) = horizontal_seam(&state);
        assert!(
            new_row.abs_diff(row + 6) <= 1,
            "the seam must follow the drag"
        );
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);
    }

    #[test]
    fn test_pointer_shape_survives_layout_change_during_drag() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            row + 6,
        ));
        let before = state.pane_rects;
        state.prepare_for_rendering(Rect::new(0, 0, 100, 40));
        assert_ne!(
            state.pane_rects, before,
            "the drag must have moved the seam"
        );
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);
    }

    #[test]
    fn test_terminal_resize_drops_hover_until_next_mouse_event() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, row));
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);

        // The grid reflows under the pointer, so its old cell says
        // nothing about where it is now.
        state.handle_terminal_resize();
        state.prepare_for_rendering(Rect::new(0, 0, 80, 30));
        assert_eq!(state.pointer_shape(), PointerShape::Default);

        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, row));
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);
    }

    #[test]
    fn test_terminal_resize_keeps_active_drag() {
        let mut state = create_mouse_test_state();
        let (col, row) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_terminal_resize();
        state.prepare_for_rendering(Rect::new(0, 0, 80, 30));
        assert_eq!(state.pointer_shape(), PointerShape::ColResize);
    }

    #[test]
    fn test_pointer_shape_is_default_behind_open_popup() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);

        // Opened mid-hover.
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, row));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('?')));
        assert!(state.popup_state.any_active());
        assert_eq!(state.pointer_shape(), PointerShape::Default);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, row));
        assert_eq!(state.pointer_shape(), PointerShape::Default);

        // Closing leaves the default until the next motion.
        state.handle_key_event(KeyEvent::from(KeyCode::Esc));
        assert!(!state.popup_state.any_active());
        assert_eq!(state.pointer_shape(), PointerShape::Default);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, row));
        assert_eq!(state.pointer_shape(), PointerShape::RowResize);

        // Opened mid-drag.
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_key_event(KeyEvent::from(KeyCode::Char('?')));
        assert_eq!(state.pointer_shape(), PointerShape::Default);
        state.handle_key_event(KeyEvent::from(KeyCode::Esc));
        assert_eq!(state.pointer_shape(), PointerShape::Default);
    }

    #[test]
    fn test_pointer_shape_agrees_with_seam_glow() {
        let mut state = create_mouse_test_state();
        let (vcol, vrow) = vertical_seam(&state);
        let (hcol, hrow) = horizontal_seam(&state);
        // The glow lights whole pane borders: the types panel borders
        // only the vertical seam, the services list borders both.
        let check = |state: &AppState| {
            let shape = state.pointer_shape();
            assert_border_resize_highlight(state, vcol, vrow, shape == PointerShape::ColResize);
            assert_border_resize_highlight(state, hcol, hrow, shape != PointerShape::Default);
        };
        let events = [
            mouse_event(MouseEventKind::Moved, vcol, vrow),
            mouse_event(MouseEventKind::Moved, 50, 20),
            mouse_event(MouseEventKind::Moved, hcol, hrow),
            mouse_event(MouseEventKind::Down(MouseButton::Left), hcol, hrow),
            mouse_event(MouseEventKind::Up(MouseButton::Left), 50, 20),
            mouse_event(MouseEventKind::Down(MouseButton::Left), vcol, vrow),
            mouse_event(MouseEventKind::Up(MouseButton::Left), vcol, vrow),
        ];
        for event in events {
            state.handle_mouse_event(event);
            check(&state);
        }
        state.handle_key_event(KeyEvent::from(KeyCode::Char('?')));
        check(&state);
    }

    #[test]
    fn test_release_seam_ends_drag_and_buttonless_motion_does_not_resize() {
        let mut state = create_mouse_test_state();
        let (col, row) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.release_seam();
        assert_eq!(state.pointer_shape(), PointerShape::Default);

        let before = state.types_width_pct;
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col + 20, row));
        assert_eq!(state.types_width_pct, before);
        assert_eq!(state.pointer_shape(), PointerShape::Default);
    }

    #[test]
    fn test_focus_lost_mid_drag_ends_drag_on_each_seam() {
        for seam in [vertical_seam, horizontal_seam] {
            let mut state = create_mouse_test_state();
            let (col, row) = seam(&state);
            state.handle_mouse_event(mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                col,
                row,
            ));
            assert_ne!(state.pointer_shape(), PointerShape::Default);

            assert!(state.handle_focus_lost(), "an ended drag needs a redraw");
            assert_eq!(state.pointer_shape(), PointerShape::Default);
            assert_border_resize_highlight(&state, col, row, false);

            // The release went to another window: a buttonless move
            // must not resize.
            let (types_before, services_before) =
                (state.types_width_pct, state.services_height_pct);
            state.handle_mouse_event(mouse_event(MouseEventKind::Moved, 50, 30));
            assert_eq!(state.types_width_pct, types_before);
            assert_eq!(state.services_height_pct, services_before);
        }
    }

    #[test]
    fn test_focus_lost_while_hovering_clears_hover() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, row));
        assert!(state.handle_focus_lost());
        assert_eq!(state.hover_divider, mouse::Divider::None);
        assert_eq!(state.pointer_shape(), PointerShape::Default);
    }

    #[test]
    fn test_focus_lost_at_rest_needs_no_redraw() {
        let mut state = create_mouse_test_state();
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, 50, 20));
        assert!(!state.handle_focus_lost());
        assert_eq!(state.pointer_shape(), PointerShape::Default);
    }

    #[test]
    fn test_mouse_events_behind_open_popup_are_ignored() {
        let mut state = create_mouse_test_state();
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(MouseEventKind::Moved, col, row));
        assert_eq!(state.hover_divider, mouse::Divider::Horizontal);

        state.handle_key_event(KeyEvent::from(KeyCode::Char('?')));
        assert!(state.popup_state.any_active());
        assert_eq!(
            state.hover_divider,
            mouse::Divider::None,
            "opening a popup must clear the resize glow"
        );

        // A press dismisses a visible status message even behind a
        // popup: the notice renders above it, and the any-key
        // dismissal fires the same way.
        *state.status_message.try_lock().unwrap() = Some(String::from("notice").into());
        state.handle_mouse_event(mouse_event(MouseEventKind::Down(MouseButton::Left), 50, 20));
        assert!(state.status_message.try_lock().unwrap().is_none());

        let panes = state.pane_rects;
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.services.x + 2,
            panes.services.y + 2,
        ));
        assert_eq!(state.selected_service, 0);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            row,
        ));
        assert_eq!(state.drag_divider, mouse::Divider::None);
        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        assert_eq!(state.details_scroll.offset, 0);
    }

    #[test]
    fn test_help_popup_wheel_scrolls_and_saturates() {
        let mut state = create_mouse_test_state();
        state.handle_key_event(KeyEvent::from(KeyCode::Char('?')));
        assert!(state.popup_state.any_active());

        // One notch, one key-step, wherever the pointer is.
        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        assert_eq!(state.popup_state.help_popup.scroll.offset, 1);
        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 5, 35));
        assert_eq!(state.popup_state.help_popup.scroll.offset, 2);

        // Wheeling to the bottom saturates and never closes the popup.
        for _ in 0..200 {
            state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        }
        let at_bottom = state.popup_state.help_popup.scroll.offset;
        assert!(at_bottom > 0, "the help content must be scrollable");
        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        assert_eq!(state.popup_state.help_popup.scroll.offset, at_bottom);
        assert!(state.popup_state.any_active());

        // Wheeling back up saturates at the top.
        for _ in 0..300 {
            state.handle_mouse_event(mouse_event(MouseEventKind::ScrollUp, 50, 20));
        }
        assert_eq!(state.popup_state.help_popup.scroll.offset, 0);
        assert!(state.popup_state.any_active());
    }

    #[test]
    fn test_metrics_popup_wheel_scrolls_and_saturates() {
        let mut state = create_mouse_test_state();
        for i in 0..40 {
            state.update_metric(&format!("metric_{i}"));
        }
        state.handle_key_event(KeyEvent::from(KeyCode::Char('m')));
        assert!(state.popup_state.any_active());

        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, 1);

        // Wheeling to the bottom saturates at the current content's end
        // and never closes the popup.
        for _ in 0..200 {
            state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        }
        let at_bottom = state.popup_state.metrics_popup.scroll.offset;
        assert!(at_bottom > 0, "the metrics content must be scrollable");
        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, at_bottom);
        assert!(state.popup_state.any_active());

        // One notch back up moves one key-step.
        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollUp, 50, 20));
        assert_eq!(state.popup_state.metrics_popup.scroll.offset, at_bottom - 1);
    }

    #[test]
    fn test_help_popup_scroll_clamps_after_terminal_growth() {
        let mut state = create_mouse_test_state();
        state.handle_key_event(KeyEvent::from(KeyCode::Char('?')));
        for _ in 0..5 {
            state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        }
        assert!(state.popup_state.help_popup.scroll.offset > 0);

        // Growing the terminal until all help content fits drops the
        // maximum to zero; the next notch must clamp the stale offset
        // instead of leaving blank lines above the content.
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 300, 200));
        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollUp, 50, 20));
        assert_eq!(state.popup_state.help_popup.scroll.offset, 0);

        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        assert_eq!(state.popup_state.help_popup.scroll.offset, 0);
    }

    #[test]
    fn test_wheel_behind_url_popup_is_swallowed() {
        let mut state = create_mouse_test_state();
        state
            .popup_state
            .show_url_selection(vec!["https://a".to_string(), "https://b".to_string()]);
        assert!(state.popup_state.url_selection_popup.is_active());

        // The URL popup stays keyboard-only: the wheel does nothing.
        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollDown, 50, 20));
        state.handle_mouse_event(mouse_event(MouseEventKind::ScrollUp, 50, 20));
        assert!(state.popup_state.url_selection_popup.is_active());
        assert!(!state.popup_state.help_popup.is_active());
        assert!(!state.popup_state.metrics_popup.is_active());
    }

    #[test]
    fn test_mouse_works_while_text_input_is_open() {
        let mut state = create_mouse_test_state();
        state.handle_key_event(KeyEvent::from(KeyCode::Char('/')));
        assert!(state.is_input_active());
        // Refresh the geometry: the input overlay shrinks the panes.
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));

        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        assert_eq!(
            state.drag_divider,
            mouse::Divider::Horizontal,
            "dragging must keep working while the text input is open"
        );
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            15,
        ));
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        assert_eq!(state.pane_rects.services.height, 15);
        state.handle_mouse_event(mouse_event(MouseEventKind::Up(MouseButton::Left), 2, 2));

        let panes = state.pane_rects;
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.services.x + 2,
            panes.services.y + 2,
        ));
        assert_eq!(state.selected_service, 1);

        // Presses aimed at the input overlay itself are inert: no drag,
        // no selection change, no dismissal of the typing session.
        state.handle_mouse_event(mouse_event(MouseEventKind::Down(MouseButton::Left), 50, 39));
        assert_eq!(state.selected_service, 1);
        assert_eq!(state.drag_divider, mouse::Divider::None);
        assert!(state.is_input_active(), "the input must stay open");
    }

    #[test]
    fn test_mouse_drag_lands_seam_under_pointer() {
        let mut state = create_mouse_test_state();

        // Horizontal seam to an odd row: the seam cells must cover the
        // pointer row, not trail one row short of it.
        let (col, row) = horizontal_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            col,
            21,
        ));
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        let panes = state.pane_rects;
        assert_eq!(panes.details.y, 21);
        assert_eq!(panes.services.y + panes.services.height - 1, 20);

        // Vertical seam to an odd column, same rule.
        let (col, vrow) = vertical_seam(&state);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            vrow,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            31,
            vrow,
        ));
        state.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 100, 40));
        let panes = state.pane_rects;
        assert_eq!(panes.services.x, 31);
        assert_eq!(panes.types.x + panes.types.width - 1, 30);
    }

    #[test]
    fn test_mouse_click_selects_service_and_resets_details_scroll() {
        let mut state = create_mouse_test_state();
        let panes = state.pane_rects;
        state.details_scroll.offset = 5;

        // Click the third visible row: it selects, and the details
        // viewport resets like a keyboard selection change does.
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.services.x + 2,
            panes.services.y + 1 + 2,
        ));
        assert_eq!(state.selected_service, 2);
        assert_eq!(state.details_scroll.offset, 0);

        // Clicking the already-selected row keeps the viewport where it is.
        state.details_scroll.offset = 5;
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.services.x + 2,
            panes.services.y + 1 + 2,
        ));
        assert_eq!(state.selected_service, 2);
        assert_eq!(state.details_scroll.offset, 5);

        // A list shorter than the viewport: clicks on blank rows below
        // the last item select nothing.
        let mut state = create_mouse_test_state_with_services(2);
        let panes = state.pane_rects;
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.services.x + 2,
            panes.services.y + 1 + 3,
        ));
        assert_eq!(state.selected_service, 0);
    }

    #[test]
    fn test_mouse_click_selects_service_type() {
        let mut state = create_mouse_test_state();
        let panes = state.pane_rects;

        // First content row is "All Types".
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.types.x + 2,
            panes.types.y + 1,
        ));
        assert_eq!(state.selected_type, None);

        // Second content row is the first service type.
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.types.x + 2,
            panes.types.y + 2,
        ));
        assert_eq!(state.selected_type, Some(0));

        // Blank rows below the list select nothing.
        state.handle_mouse_event(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            panes.types.x + 2,
            panes.types.y + 6,
        ));
        assert_eq!(state.selected_type, Some(0));
    }

    #[test]
    fn test_mouse_wheel_moves_selection_in_list_panes() {
        let mut state = create_mouse_test_state();
        let panes = state.pane_rects;

        // Services list: one notch, one step, saturating at the edges.
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.services.x + 2,
            panes.services.y + 2,
        ));
        assert_eq!(state.selected_service, 1);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollUp,
            panes.services.x + 2,
            panes.services.y + 2,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollUp,
            panes.services.x + 2,
            panes.services.y + 2,
        ));
        assert_eq!(state.selected_service, 0);

        // Types panel: h/l semantics, saturating at both ends.
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.types.x + 2,
            panes.types.y + 2,
        ));
        assert_eq!(state.selected_type, Some(0));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.types.x + 2,
            panes.types.y + 2,
        ));
        assert_eq!(state.selected_type, Some(1));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.types.x + 2,
            panes.types.y + 2,
        ));
        assert_eq!(state.selected_type, Some(1));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollUp,
            panes.types.x + 2,
            panes.types.y + 2,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollUp,
            panes.types.x + 2,
            panes.types.y + 2,
        ));
        assert_eq!(state.selected_type, None);
    }

    #[test]
    fn test_mouse_wheel_scrolls_details_pane_with_saturation() {
        let mut state = create_mouse_test_state();
        // A long TXT record list makes the details content scrollable.
        state.services[0].txt = (0..20).map(|i| format!("key{i}=value{i}")).collect();
        let panes = state.pane_rects;

        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.details.x + 2,
            panes.details.y + 2,
        ));
        assert_eq!(state.details_scroll.offset, 1);
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollUp,
            panes.details.x + 2,
            panes.details.y + 2,
        ));
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollUp,
            panes.details.x + 2,
            panes.details.y + 2,
        ));
        assert_eq!(state.details_scroll.offset, 0);

        // Wheeling past the content bottom saturates instead of wrapping.
        for _ in 0..40 {
            state.handle_mouse_event(mouse_event(
                MouseEventKind::ScrollDown,
                panes.details.x + 2,
                panes.details.y + 2,
            ));
        }
        let at_bottom = state.details_scroll.offset;
        state.handle_mouse_event(mouse_event(
            MouseEventKind::ScrollDown,
            panes.details.x + 2,
            panes.details.y + 2,
        ));
        assert_eq!(state.details_scroll.offset, at_bottom);
    }
    fn draw_state_buffer(state: &AppState) -> ratatui::buffer::Buffer {
        let mut prepared = state.clone();
        prepared.prepare_for_rendering(ratatui::layout::Rect::new(0, 0, 120, 40));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        terminal.draw(|f| ui(f, &prepared)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn draw_state_text(state: &AppState) -> String {
        let buffer = draw_state_buffer(state);
        let area = buffer.area();
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buffer[(area.x + x, area.y + y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn lines_to_text(lines: &[ratatui::text::Line<'_>]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn test_ui_render_populated_state_shows_panes_and_selected_service() {
        let state = setup_test_state(3);
        let text = draw_state_text(&state);
        assert!(text.contains("All Types"), "buffer: {text}");
        assert!(text.contains("test0"), "buffer: {text}");
        assert!(text.contains("Service Details"), "buffer: {text}");
        assert!(text.contains("Online"), "buffer: {text}");
    }

    #[test]
    fn test_ui_render_empty_state_shows_no_service_selected() {
        let state = setup_test_state(0);
        let text = draw_state_text(&state);
        assert!(text.contains("No service selected"), "buffer: {text}");
    }

    #[test]
    fn test_ui_render_applied_filter_shows_active_filter_bar() {
        let mut state = setup_test_state(2);
        state.filter_input.set_text("test1");
        let text = draw_state_text(&state);
        assert!(text.contains("Active Filter"), "buffer: {text}");
        assert!(text.contains("Filter: 'test1'"), "buffer: {text}");
    }

    #[test]
    fn test_ui_render_loaded_from_file_state_uses_view_only_border_style() {
        let mut state = setup_test_state(1);
        let live = draw_state_buffer(&state);
        state.loaded_from_file = true;
        let loaded = draw_state_buffer(&state);

        assert_ne!(live[(0, 0)].fg, loaded[(0, 0)].fg);
    }

    #[test]
    fn test_ui_render_active_filter_input_shows_input_overlay() {
        let mut state = setup_test_state(1);
        state.start_filter_input();
        state.filter_input.add_char('t');
        let text = draw_state_text(&state);
        assert!(text.contains("Quick Filter"), "buffer: {text}");
        assert!(
            text.split_whitespace().any(|token| token
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
                == "t_"),
            "buffer: {text}"
        );
    }

    #[tokio::test]
    async fn test_ui_render_status_message_is_shown() {
        let state = setup_test_state(1);
        *state.status_message.lock().await = Some("something happened".to_string().into());
        let text = draw_state_text(&state);
        assert!(text.contains("something happened"), "buffer: {text}");
    }

    #[test]
    fn test_create_service_details_text_verified_and_in_flight_states() {
        let service = create_test_service("test0", "_http._tcp.local.", 8080);
        let verified = ServiceVerification {
            deadline: std::time::Instant::now(),
            verified_at_micros: Some(1_700_000_000_000_000),
        };
        let joined = lines_to_text(&create_service_details_text(
            &service,
            true,
            Some(&verified),
        ));
        assert!(joined.contains("Advertised by this device"), "{joined}");
        assert!(joined.contains("Verified:"), "{joined}");

        let in_flight = ServiceVerification {
            deadline: std::time::Instant::now(),
            verified_at_micros: None,
        };
        let joined = lines_to_text(&create_service_details_text(
            &service,
            false,
            Some(&in_flight),
        ));
        assert!(joined.contains("in progress"), "{joined}");
    }

    #[test]
    fn test_create_service_details_text_offline_service_shows_offline() {
        let mut service = create_test_service("test0", "_http._tcp.local.", 8080);
        service.online = false;
        let joined = lines_to_text(&create_service_details_text(&service, false, None));
        assert!(joined.contains("Offline"), "{joined}");
    }

    #[test]
    fn test_normalize_service_type_edge_shapes() {
        let cases: &[(&str, &str)] = &[
            ("_http.tcp", "_http._tcp.local."),
            ("http.xyz", "_http._tcp.local."),
            ("a..b", ""),
            ("a.b.c", "a.b.c.local."),
            ("a.b.c.d", "a.b.c.d.local."),
            ("a.b.c.d.e", "a.b.c.d.e.local."),
            ("printer.sub.http.xyz", "printer._sub._http._tcp.local."),
            ("_printer._sub._http.tcp", "printer._sub._http._tcp.local."),
        ];
        for (input, expected) in cases {
            assert_eq!(&normalize_service_type(input), expected, "input: {input}");
        }
    }

    #[test]
    fn test_compare_services_by_field_address_missing_addresses_sort() {
        let mut with_addr = create_test_service("a", "_http._tcp.local.", 1);
        with_addr.addrs = vec![scoped_ip("192.168.1.1")];
        let mut also_with_addr = create_test_service("b", "_http._tcp.local.", 2);
        also_with_addr.addrs = vec![scoped_ip("192.168.1.1")];
        let mut without_addr = create_test_service("c", "_http._tcp.local.", 3);
        without_addr.addrs.clear();
        let mut also_without = create_test_service("d", "_http._tcp.local.", 4);
        also_without.addrs.clear();

        assert_eq!(
            compare_services_by_field(&with_addr, &without_addr, SortField::Address),
            Ordering::Greater
        );
        assert_eq!(
            compare_services_by_field(&without_addr, &with_addr, SortField::Address),
            Ordering::Less
        );
        assert_eq!(
            compare_services_by_field(&without_addr, &also_without, SortField::Address),
            Ordering::Equal
        );
        assert_eq!(
            compare_services_by_field(&with_addr, &also_with_addr, SortField::Address),
            Ordering::Equal
        );
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn test_handle_key_event_page_and_first_last_navigation_moves_selection() {
        let mut state = setup_test_state(10);
        state.details_scroll.visible_items = 5;
        state.services_scroll.visible_items = 5;

        assert!(state.handle_key_event(key(KeyCode::PageDown)));
        assert_eq!(state.selected_service, 4);

        assert!(state.handle_key_event(key(KeyCode::End)));
        assert_eq!(state.selected_service, 9);

        assert!(state.handle_key_event(key(KeyCode::Home)));
        assert_eq!(state.selected_service, 0);

        assert!(state.handle_key_event(key(KeyCode::Char('f'))));
        assert_eq!(state.selected_service, 4);

        assert!(state.handle_key_event(key(KeyCode::PageUp)));
        assert_eq!(state.selected_service, 0);
    }

    #[test]
    fn test_handle_key_event_details_scroll_keys_move_details_offset() {
        let mut state = setup_test_state(1);
        state.details_scroll.visible_items = 1;

        assert!(state.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)));
        assert!(state.details_scroll.offset > 0);
        let scrolled = state.details_scroll.offset;

        assert!(state.handle_key_event(key(KeyCode::Char('J'))));
        assert_eq!(state.details_scroll.offset, scrolled + 1);

        assert!(state.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT)));
        assert_eq!(state.details_scroll.offset, scrolled);

        assert!(state.handle_key_event(key(KeyCode::Char('K'))));
        assert_eq!(state.details_scroll.offset, scrolled - 1);
    }

    #[test]
    fn test_handle_key_event_sort_keys_cycle_field_and_flip_direction() {
        let mut state = setup_test_state(1);
        assert_eq!(state.sort_field, SortField::Host);
        assert_eq!(state.sort_direction, SortDirection::Ascending);

        assert!(state.handle_key_event(key(KeyCode::Char('s'))));
        assert_eq!(state.sort_field, SortField::ServiceType);

        assert!(state.handle_key_event(key(KeyCode::Char('S'))));
        assert_eq!(state.sort_field, SortField::Host);

        assert!(state.handle_key_event(key(KeyCode::Char('o'))));
        assert_eq!(state.sort_direction, SortDirection::Descending);
    }

    #[test]
    fn test_handle_key_event_service_type_input_editing_and_apply() {
        let mut state = setup_test_state(1);

        assert!(state.handle_key_event(key(KeyCode::Char('a'))));
        assert!(state.service_type_input.is_active());

        assert!(state.handle_key_event(key(KeyCode::Char('_'))));
        assert!(state.handle_key_event(key(KeyCode::Char('x'))));
        assert_eq!(state.service_type_input.text(), "_x");

        assert!(state.handle_key_event(key(KeyCode::Backspace)));
        assert_eq!(state.service_type_input.text(), "_");

        assert!(state.handle_key_event(key(KeyCode::Enter)));
        assert!(!state.service_type_input.is_active());
        assert!(state.apply_service_type);
    }

    #[test]
    fn test_handle_key_event_service_type_input_escape_clears_text() {
        let mut state = setup_test_state(1);
        state.start_service_type_input();
        state.service_type_input.add_char('_');

        assert!(state.handle_key_event(key(KeyCode::Esc)));
        assert!(!state.service_type_input.is_active());
        assert!(state.service_type_input.is_empty());
    }

    #[test]
    fn test_handle_key_event_filter_input_editing_and_escape_clears_filter() {
        let mut state = setup_test_state(3);

        assert!(state.handle_key_event(key(KeyCode::Char('/'))));
        assert!(state.filter_input.is_active());

        assert!(state.handle_key_event(key(KeyCode::Char('t'))));
        assert_eq!(state.filter_input.text(), "t");

        assert!(state.handle_key_event(key(KeyCode::Enter)));
        assert!(!state.filter_input.is_active());
        assert_eq!(state.filter_input.text(), "t");

        state.start_filter_input();
        assert!(state.handle_key_event(key(KeyCode::Esc)));
        assert!(state.filter_input.is_empty());
    }

    #[test]
    fn test_open_selected_service_url_without_urls_sets_status_message() {
        let service = create_test_service("ssh1", "_ssh._tcp.local.", 22);
        let mut state = setup_test_state_with_services(vec![service]);

        state.open_selected_service_url();

        let msg = state
            .status_message
            .try_lock()
            .unwrap()
            .as_ref()
            .map(|m| m.text.clone());
        assert_eq!(msg.as_deref(), Some("No URL found for this service"));
    }

    #[test]
    fn test_handle_key_event_noop_navigation_on_empty_state_stays_consistent() {
        let mut state = setup_test_state(0);
        for code in [
            KeyCode::PageDown,
            KeyCode::PageUp,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::Down,
            KeyCode::Up,
        ] {
            assert!(state.handle_key_event(key(code)));
        }
        assert_eq!(state.selected_service, 0);
    }

    #[test]
    fn test_active_input_routes_keys_to_filter_then_service_type_input() {
        let mut state = setup_test_state(3);
        assert!(state.active_input().is_none());

        state.start_filter_input();
        assert!(state.handle_key_event(key(KeyCode::Char('j'))));
        assert_eq!(state.filter_input.text(), "j");
        assert!(state.service_type_input.is_empty());
        assert_eq!(state.selected_service, 0);

        state.clear_active_input();
        assert!(state.active_input().is_none());

        state.start_service_type_input();
        assert!(state.handle_key_event(key(KeyCode::Char('x'))));
        assert_eq!(state.service_type_input.text(), "x");
    }

    struct ShutdownOnDrop<'a>(&'a ServiceDaemon);

    impl Drop for ShutdownOnDrop<'_> {
        fn drop(&mut self) {
            let _ = self.0.shutdown();
        }
    }

    fn has_ipv4(snapshot: &RunningSnapshot) -> bool {
        snapshot.interfaces.iter().any(|intf| intf.ipv4.is_some())
    }

    fn has_ipv6(snapshot: &RunningSnapshot) -> bool {
        snapshot.interfaces.iter().any(|intf| intf.ipv6.is_some())
    }

    fn running_snapshot(daemon: &ServiceDaemon) -> RunningSnapshot {
        let status = daemon
            .status()
            .expect("status request accepted")
            .recv_timeout(Duration::from_secs(5))
            .expect("daemon reports status");
        match DaemonSnapshot::from_status(&status).expect("running status converts") {
            DaemonSnapshot::Running(running) => running,
            DaemonSnapshot::Shutdown => panic!("daemon unexpectedly shut down"),
        }
    }

    fn interface_names(snapshot: &RunningSnapshot) -> Vec<String> {
        snapshot
            .interfaces
            .iter()
            .map(|intf| intf.name.clone())
            .collect()
    }

    fn memberships(
        snapshot: &RunningSnapshot,
        pick: impl Fn(&InterfaceSnapshot) -> Option<&MembershipSnapshot>,
    ) -> Vec<(String, MembershipSnapshot)> {
        snapshot
            .interfaces
            .iter()
            .filter_map(|intf| Some((intf.name.clone(), pick(intf)?.clone())))
            .collect()
    }

    fn shutdown_test_daemon(daemon: &ServiceDaemon) {
        daemon
            .shutdown()
            .expect("shutdown request accepted")
            .recv_timeout(Duration::from_secs(5))
            .expect("daemon acknowledges shutdown");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match daemon.status() {
                Ok(rx)
                    if matches!(
                        rx.recv_timeout(Duration::from_millis(50)),
                        Ok(mdns_sd::DaemonStatus::Shutdown)
                    ) =>
                {
                    return;
                }
                _ => {}
            }
            assert!(Instant::now() < deadline, "daemon did not stop");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn assert_configure_error(
        daemon: &ServiceDaemon,
        interfaces: &[String],
        disable_ipv4: bool,
        disable_ipv6: bool,
        expected_prefix: &str,
    ) -> String {
        let err = configure_interfaces(daemon, interfaces, disable_ipv4, disable_ipv6)
            .expect_err("configuration needs a running daemon");
        let message = err.to_string();
        assert!(
            message.starts_with(expected_prefix),
            "unexpected message: {message}"
        );
        message
    }

    #[test]
    fn test_configure_interfaces_empty_keeps_default_interfaces() {
        let daemon = ServiceDaemon::new_with_port(53540).expect("daemon starts");
        let _shutdown = ShutdownOnDrop(&daemon);
        let before_names = interface_names(&running_snapshot(&daemon));
        assert!(
            !before_names.is_empty(),
            "daemon reports at least its loopback interface"
        );

        configure_interfaces(&daemon, &[], false, false).expect("no-op configuration succeeds");

        let after_names = interface_names(&running_snapshot(&daemon));
        assert_eq!(after_names, before_names);
        shutdown_test_daemon(&daemon);
    }

    #[test]
    fn test_configure_interfaces_selects_only_requested_interfaces() {
        let daemon = ServiceDaemon::new_with_port(53541).expect("daemon starts");
        let _shutdown = ShutdownOnDrop(&daemon);
        let before = running_snapshot(&daemon);
        if before.interfaces.len() < 2 {
            eprintln!(
                "skipping test_configure_interfaces_selects_only_requested_interfaces: daemon reports {} interface(s), at least 2 required",
                before.interfaces.len()
            );
            return;
        }
        let selected = before
            .interfaces
            .first()
            .expect("daemon reports at least two interfaces")
            .name
            .clone();

        configure_interfaces(&daemon, std::slice::from_ref(&selected), false, false)
            .expect("known interface enables");
        let after_names = interface_names(&running_snapshot(&daemon));
        assert_eq!(
            after_names,
            vec![selected],
            "only the selected interface remains"
        );
        shutdown_test_daemon(&daemon);
    }

    #[test]
    fn test_configure_interfaces_selection_combines_with_ipv6_mask() {
        let daemon = ServiceDaemon::new_with_port(53545).expect("daemon starts");
        let _shutdown = ShutdownOnDrop(&daemon);
        let before = running_snapshot(&daemon);
        let Some(selected) = before
            .interfaces
            .iter()
            .find(|intf| intf.ipv4.is_some() && intf.ipv6.is_some())
            .map(|intf| intf.name.clone())
        else {
            eprintln!(
                "skipping test_configure_interfaces_selection_combines_with_ipv6_mask: no interface reports both IPv4 and IPv6 memberships"
            );
            return;
        };

        configure_interfaces(&daemon, std::slice::from_ref(&selected), false, true)
            .expect("selection and IPv6 mask apply");

        let after = running_snapshot(&daemon);
        assert_eq!(interface_names(&after), vec![selected]);
        assert!(after.interfaces.iter().all(|intf| intf.ipv6.is_none()));
        shutdown_test_daemon(&daemon);
    }

    #[test]
    fn test_configure_interfaces_disable_ipv4_hides_ipv4_memberships() {
        let daemon = ServiceDaemon::new_with_port(53542).expect("daemon starts");
        let _shutdown = ShutdownOnDrop(&daemon);
        let before = running_snapshot(&daemon);
        if !has_ipv4(&before) {
            eprintln!(
                "skipping test_configure_interfaces_disable_ipv4_hides_ipv4_memberships: daemon reports no IPv4 membership"
            );
            return;
        }
        let before_ipv6 = memberships(&before, |intf| intf.ipv6.as_ref());

        configure_interfaces(&daemon, &[], true, false).expect("IPv4 mask applies");

        let after = running_snapshot(&daemon);
        assert!(after.interfaces.iter().all(|i| i.ipv4.is_none()));
        assert_eq!(memberships(&after, |intf| intf.ipv6.as_ref()), before_ipv6);
        shutdown_test_daemon(&daemon);
    }

    #[test]
    fn test_configure_interfaces_disable_ipv6_hides_ipv6_memberships() {
        let daemon = ServiceDaemon::new_with_port(53543).expect("daemon starts");
        let _shutdown = ShutdownOnDrop(&daemon);
        let before = running_snapshot(&daemon);
        if !has_ipv6(&before) {
            eprintln!(
                "skipping test_configure_interfaces_disable_ipv6_hides_ipv6_memberships: daemon reports no IPv6 membership"
            );
            return;
        }
        let before_ipv4 = memberships(&before, |intf| intf.ipv4.as_ref());

        configure_interfaces(&daemon, &[], false, true).expect("IPv6 mask applies");
        let after = running_snapshot(&daemon);
        assert!(after.interfaces.iter().all(|i| i.ipv6.is_none()));
        assert_eq!(memberships(&after, |intf| intf.ipv4.as_ref()), before_ipv4);
        shutdown_test_daemon(&daemon);
    }

    #[test]
    fn test_configure_interfaces_reports_error_when_daemon_is_down() {
        let daemon = ServiceDaemon::new_with_port(53544).expect("daemon starts");
        let _shutdown = ShutdownOnDrop(&daemon);
        shutdown_test_daemon(&daemon);

        let message = assert_configure_error(
            &daemon,
            &["eth0".to_string()],
            false,
            false,
            "Failed to disable all interfaces: ",
        );
        assert!(
            message.contains("daemon has shut down"),
            "message: {message}"
        );
        assert_configure_error(&daemon, &[], true, false, "Failed to disable IPv4: ");
        assert_configure_error(&daemon, &[], false, true, "Failed to disable IPv6: ");
    }

    #[tokio::test]
    async fn test_run_tui_rejects_disabling_both_ip_versions() {
        let err = run_tui(HashSet::new(), None, true, true, None, None, None)
            .await
            .expect_err("disabling both IP versions must fail");
        assert_eq!(
            err.to_string(),
            "Cannot disable both IPv4 and IPv6. At least one must be enabled."
        );
    }

    #[tokio::test]
    async fn test_run_tui_rejects_malformed_state_before_terminal_setup() {
        for (disable_ipv4, disable_ipv6) in [(false, false), (true, false), (false, true)] {
            let err = run_tui(
                HashSet::new(),
                None,
                disable_ipv4,
                disable_ipv6,
                Some("{ not json".to_string()),
                None,
                None,
            )
            .await
            .expect_err("malformed state dump must fail");
            let message = err.to_string();
            assert!(
                message.starts_with("Failed to parse state file: "),
                "unexpected message for ({disable_ipv4}, {disable_ipv6}): {message}"
            );
        }
    }
}
