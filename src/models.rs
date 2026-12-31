// Copyright 2026 hrzlgnm
// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::IpAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use mdns_sd::{ResolvedService, ScopedIp, instance_name_unescaped};
use serde::{Deserialize, Serialize};

pub const MDNS_SD_META_SERVICE: &str = "_services._dns-sd._udp.local.";

/// Addresses owned by this device's network interfaces, split by scope.
///
/// Global addresses are unique per host and match by address alone.
/// Link-scoped addresses (unicast link-local IPv6, 169.254/16 IPv4) can
/// repeat on separate links, so they additionally match by interface,
/// either by OS name or by OS index (index 0 means unknown and never
/// matches, so an unknown scope cannot alias a known one).
#[derive(Debug, Clone, Default)]
pub struct LocalAddrs {
    global: HashSet<IpAddr>,
    scoped_by_name: HashSet<(IpAddr, String)>,
    scoped_by_index: HashSet<(IpAddr, u32)>,
}

impl LocalAddrs {
    /// Whether a resolved address belongs to this device.
    pub fn contains(&self, addr: &ScopedIp) -> bool {
        match addr {
            ScopedIp::V6(v6) if v6.addr().is_unicast_link_local() => {
                let ip = IpAddr::V6(*v6.addr());
                let scope = v6.scope_id();
                (!scope.name.is_empty() && self.scoped_by_name.contains(&(ip, scope.name.clone())))
                    || (scope.index != 0 && self.scoped_by_index.contains(&(ip, scope.index)))
            }
            ScopedIp::V4(v4) if v4.addr().is_link_local() => {
                let ip = IpAddr::V4(*v4.addr());
                v4.interface_ids().iter().any(|id| {
                    (!id.name.is_empty() && self.scoped_by_name.contains(&(ip, id.name.clone())))
                        || (id.index != 0 && self.scoped_by_index.contains(&(ip, id.index)))
                })
            }
            _ => self.global.contains(&addr.to_ip_addr()),
        }
    }
}

#[cfg(test)]
impl LocalAddrs {
    /// A cache holding a single global address, for deterministic tests.
    pub fn single_global(ip: IpAddr) -> Self {
        Self {
            global: HashSet::from([ip]),
            ..Default::default()
        }
    }
}

/// Returns the IP addresses owned by this device's network interfaces.
///
/// Used to flag services advertised by the discovery device itself.
/// Never fails hard: on error returns an empty set (no highlighting).
pub fn local_interface_addrs() -> LocalAddrs {
    let mut local = LocalAddrs::default();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            let ip = iface.addr.ip();
            let link_scoped = match ip {
                IpAddr::V4(v4) => v4.is_link_local(),
                IpAddr::V6(v6) => v6.is_unicast_link_local(),
            };
            if link_scoped {
                local.scoped_by_name.insert((ip, iface.name.clone()));
                if let Some(index) = iface.index {
                    local.scoped_by_index.insert((ip, index));
                }
            } else {
                local.global.insert(ip);
            }
        }
    }
    local
}

pub fn format_ip_for_display(ip: &ScopedIp) -> String {
    match ip {
        ScopedIp::V4(v4) => v4.addr().to_string(),
        ScopedIp::V6(v6) => v6.addr().to_string(),
        _ => ip.to_string(),
    }
}

pub fn format_scoped_ip_with_context(ip: &ScopedIp, all_addrs: &[ScopedIp]) -> String {
    match ip {
        ScopedIp::V4(v4) => {
            let addr = v4.addr();
            let interface_ids = v4.interface_ids();
            if interface_ids.is_empty() {
                addr.to_string()
            } else {
                let mut sorted_ids = interface_ids.to_vec();
                sorted_ids.sort_by_key(|id| id.index);
                let names: Vec<&str> = sorted_ids.iter().map(|id| id.name.as_str()).collect();
                format!("{} via {}", addr, names.join(", "))
            }
        }
        ScopedIp::V6(v6) => {
            let addr = v6.addr();
            let scope_id = v6.scope_id();
            let is_link_local = addr.is_unicast_link_local();

            // For link-local: only consider entries with SAME address AND SAME interface
            // For non-link-local: consider all entries with same address (regardless of interface)

            if is_link_local {
                let my_index = all_addrs.iter().position(|a| std::ptr::eq(a, ip));
                let seen_before = my_index.is_some_and(|my_pos| {
                    all_addrs[..my_pos].iter().any(|a| {
                        if let ScopedIp::V6(av6) = a {
                            av6.addr() == addr && av6.scope_id().name == scope_id.name
                        } else {
                            false
                        }
                    })
                });

                if seen_before {
                    return String::new();
                }

                #[cfg(windows)]
                {
                    format!("{}%{}", addr, scope_id.index)
                }
                #[cfg(not(windows))]
                {
                    format!("{}%{}", addr, scope_id.name)
                }
            } else {
                let mut all_interfaces: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();
                for a in all_addrs {
                    if let ScopedIp::V6(av6) = a
                        && av6.addr() == addr
                    {
                        all_interfaces.insert(av6.scope_id().name.clone());
                    }
                }
                let my_actual_index = all_addrs.iter().position(|a| std::ptr::eq(a, ip));
                let first_occurrence_for_addr = all_addrs.iter().position(|a| {
                    if let ScopedIp::V6(av6) = a {
                        av6.addr() == addr
                    } else {
                        false
                    }
                });

                if let (Some(my_idx), Some(first_idx)) =
                    (my_actual_index, first_occurrence_for_addr)
                    && my_idx != first_idx
                {
                    return String::new();
                }

                if all_interfaces.is_empty() {
                    addr.to_string()
                } else {
                    let interfaces: Vec<&str> = all_interfaces.iter().map(|s| s.as_str()).collect();
                    format!("{} via {}", addr, interfaces.join(", "))
                }
            }
        }
        _ => ip.to_string(),
    }
}

/// Formats each address with its interface context, skipping entries that
/// duplicate another one.
pub fn formatted_service_addrs(addrs: &[ScopedIp]) -> impl Iterator<Item = String> + '_ {
    addrs.iter().filter_map(|addr| {
        let s = format_scoped_ip_with_context(addr, addrs);
        if s.is_empty() { None } else { Some(s) }
    })
}

pub fn format_service_addrs(addrs: &[ScopedIp], separator: &str) -> String {
    formatted_service_addrs(addrs)
        .collect::<Vec<_>>()
        .join(separator)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServiceSession {
    pub start_time: u64,
    pub end_time: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SortField {
    #[default]
    Host,
    ServiceType,
    Fullname,
    Port,
    Address,
    Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SortDirection {
    #[default]
    Ascending,
    Descending,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerializableServiceEntry {
    pub fullname: String,
    pub host: String,
    pub service_type: String,
    /// Live subtypes received for the instance; absent from older dumps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtypes: Vec<String>,
    /// Single browsed subtype, as older dumps store it; only read, never
    /// written.
    #[serde(default, skip_serializing)]
    pub subtype: Option<String>,
    pub addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub txt_records: Vec<String>,
    pub is_online: bool,
    pub is_flapping: bool,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_online_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_offline_at: Option<String>,
    pub session_history: Vec<SerializableServiceSession>,
}

fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}
/// Converts a timestamp from microseconds since the Unix epoch to an ISO 8601 formatted UTC string.
///
/// # Arguments
/// * `micros` - Number of microseconds since the Unix epoch (1970-01-01T00:00:00Z)
///
/// # Returns
/// An ISO 8601 formatted UTC timestamp string in the format `YYYY-MM-DDTHH:MM:SS.ffffffZ`
///
/// # Behavior Notes
/// - Input is in microseconds since the Unix epoch
/// - Output is in UTC (no timezone offset applied)
/// - Sub-microsecond precision is truncated (nanos are derived from subsec_micros * 1000)
/// - For timestamps before the Unix epoch or other invalid values, returns the Unix epoch as fallback
///
/// # Example
/// ```
/// let micros = 1_000_000; // 1 second after epoch
/// let timestamp = crate::models::micros_to_iso_timestamp(micros);
/// assert_eq!(timestamp, "1970-01-01T00:00:01.000000Z");
/// ```
pub fn micros_to_iso_timestamp(micros: u64) -> String {
    match i64::try_from(micros)
        .ok()
        .and_then(|m| jiff::Timestamp::from_microsecond(m).ok())
    {
        Some(ts) => ts
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string(),
        // Fallback for invalid timestamps
        None => "1970-01-01T00:00:00.000000Z".to_string(),
    }
}

fn iso_timestamp_to_micros(timestamp: &str) -> u64 {
    if let Ok(ts) = timestamp.parse::<jiff::Timestamp>() {
        let micros = ts.as_microsecond();
        return if micros < 0 { 0 } else { micros as u64 };
    }
    // `Timestamp::strptime` needs an offset directive, so a literal `Z`
    // always fails; the naive-parse fallback the chrono version had
    // reads the same format as UTC, and stays lenient where the RFC
    // 3339 parse is strict (unpadded fields, e.g. `2023-1-2T03:04:05Z`).
    if let Some(micros) = jiff::civil::DateTime::strptime("%Y-%m-%dT%H:%M:%S%.fZ", timestamp)
        .ok()
        .and_then(|naive| naive.to_zoned_datetime(jiff::tz::TimeZone::UTC).ok())
        .map(|zdt| zdt.timestamp().as_microsecond())
    {
        return if micros < 0 { 0 } else { micros as u64 };
    }
    0
}

#[derive(Clone, Debug)]
pub struct ServiceEntry {
    pub fullname: String,
    /// Fullname exactly as the mdns-sd daemon reports it: escaped
    /// instance name and wire-case service type. Required to address
    /// the instance in daemon calls such as `ServiceDaemon::verify`;
    /// absent for entries rebuilt from a state dump.
    pub wire_fullname: Option<String>,
    pub host: String,
    /// Primary service type, also when the service was found by browsing
    /// one of its subtypes.
    pub service_type: String,
    /// Live subtypes of the instance received so far, e.g.
    /// `_printer._sub._http._tcp.local.`; lowercase, sorted, and unique.
    pub subtypes: Vec<String>,
    pub addrs: Vec<ScopedIp>,
    pub port: u16,
    pub txt: Vec<String>,
    pub online: bool,
    pub updated_at_micros: u64,
    pub first_seen_micros: u64,
    pub last_online_micros: Option<u64>,
    pub last_offline_micros: Option<u64>,
    pub session_history: Vec<ServiceSession>,
    pub is_flapping: bool,
}

impl ServiceEntry {
    /// Whether this service resolves to an address owned by this device,
    /// i.e. whether it is advertised by the discovery device itself.
    pub fn is_local(&self, local_addrs: &LocalAddrs) -> bool {
        self.addrs.iter().any(|a| local_addrs.contains(a))
    }

    /// Returns all URLs associated with this service, deduplicated.
    pub fn get_urls(&self) -> Vec<String> {
        let mut urls = BTreeSet::new();

        for txt in &self.txt {
            if let Some((_key, value)) = txt.split_once('=')
                && let Ok(url) = url::Url::parse(value)
                && (url.scheme() == "http" || url.scheme() == "https")
            {
                urls.insert(url.into());
            }
        }

        // Service type labels are case-insensitive: match on lowercase.
        let service_type_lower = self.service_type.to_ascii_lowercase();
        if service_type_lower.contains("http") {
            let path = self
                .txt
                .iter()
                .find_map(|txt| {
                    txt.split_once('=').and_then(|(key, value)| {
                        if key == "path" {
                            Some(value.trim())
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or("");

            let scheme = if service_type_lower.contains("https") {
                "https"
            } else {
                "http"
            };

            let mut insert_url = |host: &str| {
                if let Ok(base) = url::Url::parse(&format!("{}://{}:{}", scheme, host, self.port))
                    && let Ok(url) = base.join(path)
                {
                    urls.insert(url.into());
                }
            };

            insert_url(self.host.trim_end_matches('.'));

            for addr in &self.addrs {
                if let IpAddr::V6(ip) = addr.to_ip_addr()
                    && ip.is_unicast_link_local()
                {
                    continue;
                }
                let host_part = match addr.to_ip_addr() {
                    IpAddr::V4(ip) => ip.to_string(),
                    IpAddr::V6(ip) => format!("[{}]", ip),
                };
                insert_url(&host_part);
            }
        }

        urls.into_iter().collect()
    }

    /// Marks the service as offline at the given timestamp.
    ///
    /// Updates `online` to `false`, sets `updated_at_micros` and `last_offline_micros`.
    /// If there was a previous online session, closes it by setting its `end_time`.
    /// Calls `update_flapping_status` as a side effect.
    pub fn go_offline_at(&mut self, timestamp_micros: u64) {
        if !self.online {
            return;
        }
        self.online = false;
        self.updated_at_micros = timestamp_micros;
        self.last_offline_micros = Some(timestamp_micros);

        if let Some(last_online) = self.last_online_micros {
            if let Some(session) = self.session_history.iter_mut().last() {
                session.end_time = Some(timestamp_micros);
            } else {
                self.session_history.push(ServiceSession {
                    start_time: last_online,
                    end_time: Some(timestamp_micros),
                });
            }
        }

        self.update_flapping_status();
    }

    /// Marks the service as online at the given timestamp.
    ///
    /// Updates `online` to `true`, sets `updated_at_micros` and `last_online_micros`.
    /// Creates a new session in `session_history` with the current timestamp as start time.
    /// Calls `update_flapping_status` as a side effect.
    pub fn go_online_at(&mut self, timestamp_micros: u64) {
        if self.online {
            return;
        }
        self.updated_at_micros = timestamp_micros;
        self.online = true;
        self.last_online_micros = Some(timestamp_micros);

        self.session_history.push(ServiceSession {
            start_time: timestamp_micros,
            end_time: None,
        });

        self.update_flapping_status();
    }

    /// Determines if the service is flapping based on session history.
    ///
    /// Returns `true` if the service has at least 3 sessions with at least 3 completed,
    /// and at least half of the completed sessions are shorter than 5 minutes.
    pub fn is_flapping_service(&self) -> bool {
        const FLAPPING_SESSION_THRESHOLD: usize = 3;
        const MIN_COMPLETED_SESSIONS: usize = 3;
        const SHORT_SESSION_DURATION_MICROS: u64 = 300_000_000;

        if self.session_history.len() < FLAPPING_SESSION_THRESHOLD {
            return false;
        }

        let mut short_sessions = 0;
        for session in &self.session_history {
            if let Some(end_time) = session.end_time {
                let duration = end_time.saturating_sub(session.start_time);
                if duration < SHORT_SESSION_DURATION_MICROS {
                    short_sessions += 1;
                }
            }
        }

        let completed_sessions = self
            .session_history
            .iter()
            .filter(|s| s.end_time.is_some())
            .count();

        if completed_sessions < MIN_COMPLETED_SESSIONS {
            return false;
        }

        short_sessions * 2 >= completed_sessions
    }

    /// Updates the flapping status based on the current session history.
    ///
    /// Side effect: sets `is_flapping` field based on `is_flapping_service()`.
    pub fn update_flapping_status(&mut self) {
        self.is_flapping = self.is_flapping_service();
    }
}

/// Converts a fullname as reported by mdns-sd, with the instance name's
/// `.` and `\` escaped, into the readable form used as a service's key:
/// the unescaped instance name, a `.`, and the lowercase service type.
///
/// Resolved and removed services must both go through this function so
/// that a removal finds the entry its resolution created.
pub fn display_fullname(fullname: &str) -> String {
    let ty_domain = service_type_of_fullname(fullname).to_ascii_lowercase();
    instance_name_unescaped(fullname) + "." + &ty_domain
}

/// Returns the part of an escaped fullname after the instance name, i.e.
/// after its first unescaped dot. Escapes are recognized exactly as
/// [`instance_name_unescaped`] does, so both split at the same dot.
fn service_type_of_fullname(fullname: &str) -> &str {
    let mut chars = fullname.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\\' => {
                if matches!(chars.peek(), Some((_, '.' | '\\'))) {
                    chars.next();
                }
            }
            '.' => return &fullname[idx + 1..],
            _ => {}
        }
    }
    ""
}

/// Subtypes in the form [`ServiceEntry::subtypes`] holds them. DNS names
/// are case-insensitive, so names differing only in case are one subtype.
fn canonical_subtypes<'a>(subtypes: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    subtypes
        .into_iter()
        .map(|subtype| subtype.to_ascii_lowercase())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

impl From<ResolvedService> for ServiceEntry {
    fn from(resolved_service: ResolvedService) -> Self {
        let current_timestamp = current_timestamp_micros();
        Self {
            fullname: display_fullname(resolved_service.get_fullname()),
            wire_fullname: Some(resolved_service.get_fullname().to_string()),
            host: resolved_service.get_hostname().to_string(),
            service_type: resolved_service.get_primary_type().to_ascii_lowercase(),
            subtypes: canonical_subtypes(&resolved_service.live_subtypes),
            addrs: {
                let mut addrs: Vec<ScopedIp> =
                    resolved_service.get_addresses().iter().cloned().collect();
                addrs.sort_by(|a, b| {
                    a.to_ip_addr()
                        .cmp(&b.to_ip_addr())
                        .then_with(|| a.to_string().cmp(&b.to_string()))
                });
                addrs
            },
            port: resolved_service.get_port(),
            txt: {
                let mut txt: Vec<String> = resolved_service
                    .get_properties()
                    .iter()
                    .map(|prop| match prop.val() {
                        Some(val) => format!("{}={}", prop.key(), String::from_utf8_lossy(val)),
                        None => prop.key().to_string(),
                    })
                    .collect();
                txt.sort_by(|a, b| {
                    let a_key = a.split('=').next().unwrap_or(a);
                    let b_key = b.split('=').next().unwrap_or(b);
                    a_key.cmp(b_key)
                });
                txt
            },
            online: true,
            updated_at_micros: current_timestamp,
            first_seen_micros: current_timestamp,
            last_online_micros: Some(current_timestamp),
            last_offline_micros: None,
            session_history: vec![ServiceSession {
                start_time: current_timestamp,
                end_time: None,
            }],
            is_flapping: false,
        }
    }
}

impl From<&ServiceEntry> for SerializableServiceEntry {
    fn from(entry: &ServiceEntry) -> Self {
        let updated_at = if entry.updated_at_micros != entry.first_seen_micros {
            Some(micros_to_iso_timestamp(entry.updated_at_micros))
        } else {
            None
        };
        let last_online_at = if entry.last_online_micros != Some(entry.first_seen_micros) {
            entry.last_online_micros.map(micros_to_iso_timestamp)
        } else {
            None
        };
        Self {
            fullname: entry.fullname.clone(),
            host: entry.host.clone(),
            service_type: entry.service_type.clone(),
            subtypes: entry.subtypes.clone(),
            subtype: None,
            addresses: entry.addrs.iter().map(|ip| ip.to_string()).collect(),
            port: entry.port,
            txt_records: entry.txt.clone(),
            is_online: entry.online,
            is_flapping: entry.is_flapping,
            created_at: micros_to_iso_timestamp(entry.first_seen_micros),
            updated_at,
            last_online_at,
            last_offline_at: entry.last_offline_micros.map(micros_to_iso_timestamp),
            session_history: entry.session_history.iter().map(|s| s.into()).collect(),
        }
    }
}

impl From<&ServiceSession> for SerializableServiceSession {
    fn from(session: &ServiceSession) -> Self {
        Self {
            start_time: Some(micros_to_iso_timestamp(session.start_time)),
            end_time: session.end_time.map(micros_to_iso_timestamp),
        }
    }
}

fn parse_scoped_ip(s: &str) -> Option<ScopedIp> {
    if let Some((addr_part, _scope)) = s.split_once('%') {
        addr_part.parse::<IpAddr>().ok().map(ScopedIp::from)
    } else {
        s.parse::<IpAddr>().ok().map(ScopedIp::from)
    }
}

impl From<&SerializableServiceEntry> for ServiceEntry {
    fn from(entry: &SerializableServiceEntry) -> Self {
        let first_seen_micros = iso_timestamp_to_micros(&entry.created_at);
        let updated_at_micros = entry
            .updated_at
            .as_ref()
            .map(|ts| iso_timestamp_to_micros(ts))
            .unwrap_or(first_seen_micros);
        let last_online_micros = entry
            .last_online_at
            .as_ref()
            .map(|ts| iso_timestamp_to_micros(ts));
        let last_offline_micros = entry
            .last_offline_at
            .as_ref()
            .map(|ts| iso_timestamp_to_micros(ts));

        Self {
            fullname: entry.fullname.clone(),
            // Dumps do not carry the daemon-reported fullname; a loaded
            // entry can therefore not be verified against the daemon.
            wire_fullname: None,
            host: entry.host.clone(),
            // Older dumps may hold mixed-case types; use lowercase canonical.
            service_type: entry.service_type.to_ascii_lowercase(),
            subtypes: canonical_subtypes(entry.subtypes.iter().chain(&entry.subtype)),
            addrs: entry
                .addresses
                .iter()
                .filter_map(|s| parse_scoped_ip(s))
                .collect(),
            port: entry.port,
            txt: entry.txt_records.clone(),
            online: entry.is_online,
            updated_at_micros,
            first_seen_micros,
            last_online_micros,
            last_offline_micros,
            session_history: entry.session_history.iter().map(|s| s.into()).collect(),
            is_flapping: entry.is_flapping,
        }
    }
}

impl From<&SerializableServiceSession> for ServiceSession {
    fn from(session: &SerializableServiceSession) -> Self {
        Self {
            start_time: session
                .start_time
                .as_ref()
                .map(|ts| iso_timestamp_to_micros(ts))
                .unwrap_or(0),
            end_time: session
                .end_time
                .as_ref()
                .map(|ts| iso_timestamp_to_micros(ts)),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerializableServiceSession {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {
    pub dump_timestamp: String,
    pub application_name: String,
    pub version: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct StateDump {
    pub metadata: Metadata,
    pub services: Vec<SerializableServiceEntry>,
    pub service_types: Vec<String>,
    pub metrics: BTreeMap<String, u64>,
    #[serde(default)]
    pub options: AppOptions,
    #[serde(default)]
    pub filters: FilterInfo,
    pub sorting: SortInfo,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FilterInfo {
    pub query: String,
    #[serde(default)]
    pub active_service_types: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AppOptions {
    pub service_types: Vec<String>,
    #[serde(default)]
    pub disable_ipv4: bool,
    #[serde(default)]
    pub disable_ipv6: bool,
    pub interfaces: Option<Vec<String>>,
    #[serde(default)]
    pub log_file: Option<String>,
    #[serde(default)]
    pub log_level: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SortInfo {
    pub field: SortField,
    pub direction: SortDirection,
}

/// Returns the current timestamp in microseconds since the Unix epoch.
pub fn current_timestamp_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[cfg(test)]
pub mod tests {
    //! Unit tests for the models module.

    use super::*;

    use mdns_sd::{InterfaceId, ScopedIpV4, ServiceInfo, TxtProperty};

    pub fn scoped_ip(s: &str) -> ScopedIp {
        ScopedIp::from(s.parse::<IpAddr>().unwrap())
    }

    pub fn create_test_service(name: &str, service_type: &str, port: u16) -> ServiceEntry {
        let last_octet = (port % 254) + 1;
        let addr: IpAddr = format!("192.168.1.{}", last_octet).parse().unwrap();
        ServiceEntry {
            fullname: format!("{}.{}", name, service_type),
            wire_fullname: None,
            host: format!("{}.local.", name),
            service_type: service_type.to_string(),
            subtypes: vec![],
            addrs: vec![ScopedIp::from(addr)],
            port,
            txt: vec![],
            online: true,
            updated_at_micros: 1000,
            session_history: vec![ServiceSession {
                start_time: 1000,
                end_time: None,
            }],
            first_seen_micros: 1000,
            last_online_micros: Some(1000),
            last_offline_micros: None,
            is_flapping: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_test_service_with_sessions(
        name: &str,
        service_type: &str,
        port: u16,
        sessions: Vec<ServiceSession>,
        online: bool,
        updated_at_micros: u64,
        first_seen_micros: u64,
        last_online_micros: Option<u64>,
        last_offline_micros: Option<u64>,
    ) -> ServiceEntry {
        let mut service = create_test_service(name, service_type, port);
        service.online = online;
        service.updated_at_micros = updated_at_micros;
        service.session_history = sessions;
        service.first_seen_micros = first_seen_micros;
        service.last_online_micros = last_online_micros;
        service.last_offline_micros = last_offline_micros;
        service
    }

    #[test]
    fn test_format_scoped_ip_with_context_ipv4_shows_single_interface() {
        let ip = scoped_v4("192.168.1.1", "eth0", 2);
        assert_eq!(
            format_scoped_ip_with_context(&ip, std::slice::from_ref(&ip)),
            "192.168.1.1 via eth0"
        );
    }

    #[test]
    fn test_format_scoped_ip_with_context_ipv4_without_interface_is_bare() {
        let ip = ScopedIp::from("192.168.1.1".parse::<IpAddr>().unwrap());
        assert_eq!(format_ip_for_display(&ip), "192.168.1.1");
        assert_eq!(
            format_scoped_ip_with_context(&ip, std::slice::from_ref(&ip)),
            "192.168.1.1"
        );
    }

    #[test]
    fn test_format_scoped_ip_with_context_ipv6_dedups_across_interfaces() {
        let addrs = vec![
            scoped_v6("2001:db8::1", "eth0", 2),
            scoped_v6("2001:db8::1", "wlan0", 3),
        ];
        assert_eq!(
            format_scoped_ip_with_context(&addrs[0], &addrs),
            "2001:db8::1 via eth0, wlan0"
        );
        assert_eq!(format_scoped_ip_with_context(&addrs[1], &addrs), "");
        let formatted: Vec<String> = formatted_service_addrs(&addrs).collect();
        assert_eq!(formatted, vec!["2001:db8::1 via eth0, wlan0".to_string()]);
    }

    #[test]
    fn test_format_scoped_ip_with_context_ipv6_absent_from_slice_is_bare() {
        let ip = scoped_v6("2001:db8::1", "eth0", 2);
        assert_eq!(format_scoped_ip_with_context(&ip, &[]), "2001:db8::1");
    }

    #[test]
    fn test_format_scoped_ip_with_context_link_local_dedups_same_interface_only() {
        let addrs = vec![
            scoped_v6("fe80::1", "eth0", 2),
            scoped_v6("fe80::1", "eth0", 2),
            scoped_v6("fe80::1", "wlan0", 3),
        ];
        // Link-local scope display: interface name, or index on Windows
        // (mirrors the cfg split in format_scoped_ip_with_context).
        #[cfg(windows)]
        let (eth0, wlan0) = ("fe80::1%2", "fe80::1%3");
        #[cfg(not(windows))]
        let (eth0, wlan0) = ("fe80::1%eth0", "fe80::1%wlan0");
        assert_eq!(format_scoped_ip_with_context(&addrs[0], &addrs), eth0);
        assert_eq!(format_scoped_ip_with_context(&addrs[1], &addrs), "");
        assert_eq!(format_scoped_ip_with_context(&addrs[2], &addrs), wlan0);
        assert_eq!(format_ip_for_display(&addrs[0]), "fe80::1");
    }

    #[test]
    fn test_service_entry_from_resolved_service_sorts_addresses_and_properties() {
        let properties = vec![
            TxtProperty::from(("b", "2")),
            TxtProperty::from("a"),
            TxtProperty::from(("c", "1")),
        ];
        let addresses: Vec<IpAddr> = vec![
            "2001:db8::1".parse().unwrap(),
            "192.168.1.1".parse().unwrap(),
            "10.0.0.1".parse().unwrap(),
        ];
        let resolved = ServiceInfo::new(
            "_http._tcp.local.",
            "svc",
            "myhost.local.",
            addresses.as_slice(),
            8080,
            properties,
        )
        .unwrap()
        .as_resolved_service();

        let entry = ServiceEntry::from(resolved);

        assert_eq!(entry.host, "myhost.local.");
        assert_eq!(entry.port, 8080);
        let rendered: Vec<String> = entry
            .addrs
            .iter()
            .map(|a| a.to_ip_addr().to_string())
            .collect();
        assert_eq!(rendered, vec!["10.0.0.1", "192.168.1.1", "2001:db8::1"]);
        assert_eq!(entry.txt, vec!["a", "b=2", "c=1"]);
    }

    #[test]
    fn test_service_entry_go_offline_without_session_history_creates_session() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.last_online_micros = Some(1000);
        service.session_history.clear();

        service.go_offline_at(2000);

        assert_eq!(service.session_history.len(), 1);
        assert_eq!(service.session_history[0].start_time, 1000);
        assert_eq!(service.session_history[0].end_time, Some(2000));
    }

    #[test]
    fn test_micros_to_iso_timestamp_pins_the_dump_format() {
        // The exact bytes of the state dump's timestamp strings, worked
        // from the epoch (the doctest never runs in a bin-only crate).
        assert_eq!(
            micros_to_iso_timestamp(1_000_000),
            "1970-01-01T00:00:01.000000Z"
        );
        assert_eq!(
            micros_to_iso_timestamp(1_700_000_000_123_456),
            "2023-11-14T22:13:20.123456Z"
        );
        // Out-of-range micros keep the documented epoch fallback
        // (a wrapping `as i64` cast would render 1969 instead).
        assert_eq!(
            micros_to_iso_timestamp(u64::MAX),
            "1970-01-01T00:00:00.000000Z"
        );
    }

    #[test]
    fn test_iso_timestamp_to_micros_pins_the_restore_path() {
        // Restored times come from the dump's own strings; worked from
        // the epoch. Fraction-less and short fractions land exactly.
        assert_eq!(
            iso_timestamp_to_micros("2023-11-14T22:13:20.123456Z"),
            1_700_000_000_123_456
        );
        assert_eq!(
            iso_timestamp_to_micros("2023-11-14T22:13:20Z"),
            1_700_000_000_000_000
        );
        assert_eq!(
            iso_timestamp_to_micros("2023-11-14T22:13:20.5Z"),
            1_700_000_000_500_000
        );
        // Garbage restores to zero, and pre-epoch stamps clamp to zero.
        assert_eq!(iso_timestamp_to_micros("not a timestamp"), 0);
        assert_eq!(iso_timestamp_to_micros("1969-12-31T23:59:59Z"), 0);
        // Unpadded stamps restore to the same micros as their padded
        // form (the naive-parse fallback accepts both).
        assert_eq!(
            iso_timestamp_to_micros("2023-1-2T03:04:05Z"),
            1_672_628_645_000_000
        );
        assert_eq!(
            iso_timestamp_to_micros("2023-01-02T03:04:05Z"),
            1_672_628_645_000_000
        );
    }

    #[test]
    fn test_micros_iso_round_trip() {
        // A dump written by this version loads back with its times
        // intact: format then parse returns the original micros.
        for micros in [0u64, 99, 1_000_000, 1_700_000_000_123_456] {
            assert_eq!(
                iso_timestamp_to_micros(&micros_to_iso_timestamp(micros)),
                micros
            );
        }
    }

    #[test]
    fn test_service_entry_go_offline_at() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);

        assert!(service.online);
        service.go_offline_at(2000);
        assert!(!service.online);
        assert_eq!(service.updated_at_micros, 2000);
        assert_eq!(service.last_offline_micros, Some(2000));
        assert_eq!(service.session_history.len(), 1);
    }

    #[test]
    fn test_service_entry_full_online_offline_cycle() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);

        service.go_offline_at(2000);
        assert_eq!(service.session_history.len(), 1);

        service.go_online_at(3000);
        assert_eq!(service.session_history.len(), 2);
        service.go_offline_at(5000);

        assert_eq!(service.session_history.len(), 2);
    }

    #[test]
    fn test_flapping_service_not_enough_sessions() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);

        service.session_history = vec![
            ServiceSession {
                start_time: 1000,
                end_time: Some(2000),
            },
            ServiceSession {
                start_time: 3000,
                end_time: Some(4000),
            },
        ];

        service.update_flapping_status();
        assert!(!service.is_flapping);
    }

    #[test]
    fn test_flapping_service_with_short_sessions() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);

        service.session_history = vec![
            ServiceSession {
                start_time: 1000,
                end_time: Some(2000),
            },
            ServiceSession {
                start_time: 3000,
                end_time: Some(4000),
            },
            ServiceSession {
                start_time: 5000,
                end_time: Some(6000),
            },
        ];

        service.update_flapping_status();
        assert!(service.is_flapping);
    }

    #[test]
    fn test_flapping_service_with_mixed_sessions() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);

        // 3 sessions, 2 short and 1 long - should be flapping (2/3 >= 1/2)
        service.session_history = vec![
            ServiceSession {
                start_time: 1000,
                end_time: Some(2000),
            }, // 1 second (short)
            ServiceSession {
                start_time: 3000,
                end_time: Some(15000000),
            }, // 12 seconds (not short)
            ServiceSession {
                start_time: 16000000,
                end_time: Some(17000000),
            }, // 1 second (short)
        ];

        service.update_flapping_status();
        assert!(service.is_flapping);
    }

    /// Converts hours, minutes, and seconds to microseconds since the Unix epoch.
    ///
    /// # Arguments
    /// * `hours` - Number of hours
    /// * `minutes` - Number of minutes
    /// * `seconds` - Number of seconds
    ///
    /// # Returns
    /// The total number of microseconds (hours * 3600 + minutes * 60 + seconds) * 1_000_000
    ///
    /// # Example
    /// ```
    /// let micros = micros_from(0, 0, 1); // 1 second = 1,000,000 microseconds
    /// assert_eq!(micros, 1_000_000);
    /// ```
    pub fn micros_from(hours: u32, minutes: u32, seconds: u32) -> u64 {
        (hours as u64 * 3600 + minutes as u64 * 60 + seconds as u64) * 1_000_000
    }

    #[test]
    fn test_flapping_service_with_long_sessions() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);

        service.session_history = vec![
            ServiceSession {
                start_time: 1_000,
                end_time: Some(1_000 + micros_from(0, 5, 1)),
            },
            ServiceSession {
                start_time: 12_000_000,
                end_time: Some(1_200_000 + micros_from(0, 5, 1)),
            },
            ServiceSession {
                start_time: 24_000_000,
                end_time: Some(24_000_000 + micros_from(0, 5, 1)), // 11 seconds
            },
        ];

        service.update_flapping_status();
        assert!(!service.is_flapping);
    }

    #[test]
    fn test_flapping_service_with_ongoing_sessions() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);

        service.session_history = vec![
            ServiceSession {
                start_time: 1000,
                end_time: Some(2000),
            },
            ServiceSession {
                start_time: 3000,
                end_time: Some(4000),
            },
            ServiceSession {
                start_time: 5000,
                end_time: None, // Ongoing - shouldn't count as short
            },
        ];

        service.update_flapping_status();
        assert!(!service.is_flapping);
    }

    #[test]
    fn test_flapping_service_no_completed_sessions() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);

        service.session_history = vec![
            ServiceSession {
                start_time: 1000,
                end_time: None,
            },
            ServiceSession {
                start_time: 3000,
                end_time: None,
            },
            ServiceSession {
                start_time: 5000,
                end_time: None,
            },
        ];

        service.update_flapping_status();
        assert!(!service.is_flapping);
    }

    #[test]
    fn test_get_urls_empty() {
        let service = create_test_service("test", "_service._tcp.local.", 8080);

        let urls = service.get_urls();
        assert!(urls.is_empty());
    }

    #[test]
    fn test_get_urls_single_url_from_txt() {
        let mut service = create_test_service("test", "_service._tcp.local.", 8080);
        service.txt = vec!["internal_url=http://example.com".to_string()];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "http://example.com/");
    }

    #[test]
    fn test_get_urls_multiple_urls_from_txt() {
        let mut service = create_test_service("test", "_service._tcp.local.", 8080);
        service.txt = vec![
            "internal_url=http://example.com".to_string(),
            "base_url=http://backup.example.com".to_string(),
        ];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 2);
        assert!(urls.contains(&"http://example.com/".to_string()));
        assert!(urls.contains(&"http://backup.example.com/".to_string()));
    }

    #[test]
    fn test_get_urls_txt_key_agnostic() {
        let mut service = create_test_service("test", "_service._tcp.local.", 8080);
        service.txt = vec!["foo=http://example.org".to_string()];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "http://example.org/");
    }

    #[test]
    fn test_get_urls_deduplicated() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.host = "myhost.local".to_string();
        service.addrs = vec![];
        service.txt = vec!["internal_url=http://myhost.local:8080/".to_string()];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
    }

    #[test]
    fn test_get_urls_http_service_default_root() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.txt = vec![];
        service.host = "myhost.local".to_string();
        service.addrs = vec![];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "http://myhost.local:8080/");
    }

    #[test]
    fn test_get_urls_http_service_with_path() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.txt = vec!["path=/api".to_string()];
        service.host = "myhost.local".to_string();
        service.addrs = vec![];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "http://myhost.local:8080/api");
    }

    #[test]
    fn test_get_urls_mixed_txt_and_constructed() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.host = "myhost.local".to_string();
        service.addrs = vec![];
        service.txt = vec!["internal_url=http://explicit.example.com".to_string()];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 2);
        assert!(urls.contains(&"http://explicit.example.com/".to_string()));
        assert!(urls.contains(&"http://myhost.local:8080/".to_string()));
    }

    #[test]
    fn test_get_urls_https_urls() {
        let mut service = create_test_service("test", "_service._tcp.local.", 443);
        service.txt = vec!["internal_url=https://secure.example.com".to_string()];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://secure.example.com/");
    }

    #[test]
    fn test_get_urls_non_http_rejected() {
        let mut service = create_test_service("test", "_service._tcp.local.", 8080);
        service.txt = vec!["internal_url=mailto:test@example.com".to_string()];

        let urls = service.get_urls();
        assert!(urls.is_empty());
    }

    #[test]
    fn test_get_urls_service_type_with_http_substring() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.txt = vec![];
        service.host = "myhost.local".to_string();
        service.addrs = vec![];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "http://myhost.local:8080/");
    }

    #[test]
    fn test_get_urls_service_type_with_https() {
        let mut service = create_test_service("test", "_https._tcp.local.", 443);
        service.txt = vec![];
        service.host = "myhost.local".to_string();
        service.addrs = vec![];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://myhost.local/");
    }

    #[test]
    fn test_get_urls_service_type_case_insensitive() {
        let mut service = create_test_service("test", "_HTTP._tcp.local.", 8080);
        service.txt = vec![];
        service.host = "myhost.local".to_string();
        service.addrs = vec![];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "http://myhost.local:8080/");
    }

    #[test]
    fn test_get_urls_https_service_type_case_insensitive() {
        let mut service = create_test_service("test", "_HTTPS._tcp.local.", 443);
        service.txt = vec![];
        service.host = "myhost.local".to_string();
        service.addrs = vec![];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://myhost.local/");
    }

    #[test]
    fn test_get_urls_ipv4_address() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.host = "myhost.local".to_string();
        service.addrs = vec![scoped_ip("192.168.1.100")];

        let urls = service.get_urls();
        assert!(urls.contains(&"http://192.168.1.100:8080/".to_string()));
    }

    #[test]
    fn test_get_urls_ipv6_address() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.host = "myhost.local".to_string();
        service.addrs = vec![scoped_ip("2001:db8::1")];

        let urls = service.get_urls();
        assert!(urls.contains(&"http://[2001:db8::1]:8080/".to_string()));
    }

    #[test]
    fn test_get_urls_ipv6_link_local_skipped() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.host = "myhost.local".to_string();
        service.addrs = vec![scoped_ip("fe80::1")];

        let urls = service.get_urls();
        let ipv6_urls: Vec<_> = urls.iter().filter(|u| u.contains("fe80")).collect();
        assert!(ipv6_urls.is_empty());
    }

    #[test]
    fn test_get_urls_ipv4_and_ipv6_multiple_addrs() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.host = "myhost.local".to_string();
        service.addrs = vec![
            scoped_ip("192.168.1.100"),
            scoped_ip("fe80::1"),
            scoped_ip("2001:db8::1"),
        ];

        let urls = service.get_urls();
        assert!(urls.contains(&"http://192.168.1.100:8080/".to_string()));
        assert!(urls.contains(&"http://[2001:db8::1]:8080/".to_string()));
        let ipv6_link_local_urls: Vec<_> = urls.iter().filter(|u| u.contains("fe80")).collect();
        assert!(ipv6_link_local_urls.is_empty());
    }

    #[test]
    fn test_get_urls_hostname_and_ip_coexist() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.host = "myhost.local".to_string();
        service.addrs = vec![scoped_ip("192.168.1.100")];

        let urls = service.get_urls();
        assert_eq!(urls.len(), 2);
        assert!(urls.contains(&"http://myhost.local:8080/".to_string()));
        assert!(urls.contains(&"http://192.168.1.100:8080/".to_string()));
    }

    #[test]
    fn test_get_urls_ip_with_path() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.host = "myhost.local".to_string();
        service.addrs = vec![scoped_ip("192.168.1.100")];
        service.txt = vec!["path=/api/v1".to_string()];

        let urls = service.get_urls();
        assert!(urls.contains(&"http://192.168.1.100:8080/api/v1".to_string()));
    }

    #[test]
    fn test_get_urls_non_http_service_ignores_addrs() {
        let mut service = create_test_service("test", "_ssh._tcp.local.", 22);
        service.addrs = vec![scoped_ip("192.168.1.100")];

        let urls = service.get_urls();
        assert!(urls.is_empty());
    }

    #[test]
    fn test_serializable_service_entry_lowercases_service_type() {
        let dumped = SerializableServiceEntry {
            fullname: "test._HTTP._tcp.local.".to_string(),
            host: "test.local.".to_string(),
            service_type: "_HTTP._tcp.local.".to_string(),
            subtypes: vec![
                "_Scanner._sub._HTTP._tcp.local.".to_string(),
                "_Printer._sub._HTTP._tcp.local.".to_string(),
                "_printer._sub._http._tcp.local.".to_string(),
            ],
            subtype: None,
            addresses: vec![],
            port: 8080,
            txt_records: vec![],
            is_online: true,
            is_flapping: false,
            created_at: "2026-01-01T00:00:00.000000Z".to_string(),
            updated_at: None,
            last_online_at: None,
            last_offline_at: None,
            session_history: vec![],
        };
        let entry = ServiceEntry::from(&dumped);
        assert_eq!(entry.service_type, "_http._tcp.local.");
        assert_eq!(
            entry.subtypes,
            [
                "_printer._sub._http._tcp.local.",
                "_scanner._sub._http._tcp.local."
            ]
        );
    }

    #[test]
    fn test_service_entry_from_resolved_service_takes_live_subtypes() {
        let mut resolved = mdns_sd::ServiceInfo::new(
            "_http._tcp.local.",
            "test",
            "test.local.",
            "192.168.1.1",
            8080,
            None,
        )
        .unwrap()
        .as_resolved_service();
        assert!(ServiceEntry::from(resolved.clone()).subtypes.is_empty());

        resolved.live_subtypes = [
            "_Scanner._sub._http._tcp.local.".to_string(),
            "_printer._sub._http._tcp.local.".to_string(),
        ]
        .into();
        assert_eq!(
            ServiceEntry::from(resolved).subtypes,
            [
                "_printer._sub._http._tcp.local.",
                "_scanner._sub._http._tcp.local."
            ]
        );
    }

    #[test]
    fn test_service_entry_from_browsed_subtype_has_primary_service_type() {
        let mut resolved = mdns_sd::ServiceInfo::new(
            "_http._tcp.local.",
            "test",
            "test.local.",
            "192.168.1.1",
            8080,
            None,
        )
        .unwrap()
        .as_resolved_service();
        resolved.ty_domain = "_Printer._sub._HTTP._tcp.local.".to_string();
        resolved.sub_ty_domain = Some(resolved.ty_domain.clone());

        assert_eq!(
            ServiceEntry::from(resolved).service_type,
            "_http._tcp.local."
        );
    }

    #[test]
    fn test_subtypes_round_trip_through_dump() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.subtypes = vec![
            "_printer._sub._http._tcp.local.".to_string(),
            "_scanner._sub._http._tcp.local.".to_string(),
        ];
        let json = serde_json::to_value(SerializableServiceEntry::from(&service)).unwrap();
        assert!(json.get("subtype").is_none());
        let loaded: SerializableServiceEntry = serde_json::from_value(json).unwrap();
        assert_eq!(ServiceEntry::from(&loaded).subtypes, service.subtypes);
    }

    #[test]
    fn test_older_dump_subtype_loads_as_subtypes() {
        let service = create_test_service("test", "_http._tcp.local.", 8080);
        let mut json = serde_json::to_value(SerializableServiceEntry::from(&service)).unwrap();
        assert!(json.get("subtypes").is_none());
        let loaded: SerializableServiceEntry = serde_json::from_value(json.clone()).unwrap();
        assert!(ServiceEntry::from(&loaded).subtypes.is_empty());

        json["subtype"] = "_Printer._sub._http._tcp.local.".into();
        let loaded: SerializableServiceEntry = serde_json::from_value(json).unwrap();
        assert_eq!(
            ServiceEntry::from(&loaded).subtypes,
            ["_printer._sub._http._tcp.local."]
        );
    }

    #[test]
    fn test_is_local_matching_address() {
        let service = create_test_service("test", "_http._tcp.local.", 8080);
        let local = LocalAddrs {
            global: service.addrs.iter().map(|a| a.to_ip_addr()).collect(),
            ..Default::default()
        };

        assert!(service.is_local(&local));
    }

    #[test]
    fn test_is_local_no_match() {
        let service = create_test_service("test", "_http._tcp.local.", 8080);
        let local = LocalAddrs {
            global: ["10.0.0.1".parse().unwrap()].into_iter().collect(),
            ..Default::default()
        };

        assert!(!service.is_local(&local));
    }

    #[test]
    fn test_is_local_empty_set() {
        let service = create_test_service("test", "_http._tcp.local.", 8080);

        assert!(!service.is_local(&LocalAddrs::default()));
    }

    #[test]
    fn test_is_local_any_matching_address() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.addrs = vec![scoped_ip("192.168.1.100"), scoped_ip("10.0.0.5")];
        let local = LocalAddrs {
            global: ["10.0.0.5".parse().unwrap()].into_iter().collect(),
            ..Default::default()
        };

        assert!(service.is_local(&local));
    }

    #[test]
    fn test_is_local_ignores_online_state() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.online = false;
        let local = LocalAddrs {
            global: service.addrs.iter().map(|a| a.to_ip_addr()).collect(),
            ..Default::default()
        };

        assert!(service.is_local(&local));
    }

    fn scoped_v6(ip: &str, ifname: &str, index: u32) -> ScopedIp {
        ScopedIp::from(&if_addrs::Interface {
            name: ifname.to_string(),
            addr: if_addrs::IfAddr::V6(if_addrs::Ifv6Addr {
                ip: ip.parse().unwrap(),
                netmask: "::".parse().unwrap(),
                prefixlen: 64,
                broadcast: None,
            }),
            index: Some(index),
            oper_status: if_addrs::IfOperStatus::Up,
            is_p2p: false,
            #[cfg(windows)]
            adapter_name: String::new(),
        })
    }

    fn scoped_v4(ip: &str, ifname: &str, index: u32) -> ScopedIp {
        ScopedIp::V4(ScopedIpV4::new(
            ip.parse().unwrap(),
            InterfaceId {
                name: ifname.to_string(),
                index,
            },
        ))
    }

    fn link_local_set(ip: IpAddr, ifname: &str, index: u32) -> LocalAddrs {
        LocalAddrs {
            scoped_by_name: [(ip, ifname.to_string())].into_iter().collect(),
            scoped_by_index: [(ip, index)].into_iter().collect(),
            ..Default::default()
        }
    }

    /// Same link-local address on the same interface (by name) is local.
    #[test]
    fn test_is_local_link_local_v6_matching_interface() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.addrs = vec![scoped_v6("fe80::1", "eth0", 2)];
        let local = link_local_set("fe80::1".parse().unwrap(), "eth0", 7);

        assert!(service.is_local(&local));
    }

    /// Same link-local address on a different interface is remote, even
    /// when the numeric address repeats across links.
    #[test]
    fn test_is_local_link_local_v6_other_interface() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.addrs = vec![scoped_v6("fe80::1", "wlan0", 3)];
        let local = link_local_set("fe80::1".parse().unwrap(), "eth0", 2);

        assert!(!service.is_local(&local));
    }

    /// A matching OS interface index is sufficient when names disagree.
    #[test]
    fn test_is_local_link_local_v6_matching_index() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.addrs = vec![scoped_v6("fe80::1", "wlan0", 2)];
        let local = link_local_set("fe80::1".parse().unwrap(), "eth0", 2);

        assert!(service.is_local(&local));
    }

    /// A link-local address with unknown scope never matches: an empty
    /// name and index 0 must not alias a real interface.
    #[test]
    fn test_is_local_link_local_v6_unknown_scope() {
        let mut service = create_test_service("test", "_http._tcp.local.", 8080);
        service.addrs = vec![ScopedIp::from("fe80::1".parse::<IpAddr>().unwrap())];
        let local = link_local_set("fe80::1".parse().unwrap(), "eth0", 2);

        assert!(!service.is_local(&local));
    }

    /// IPv4 link-local (169.254/16) is link-scoped just like IPv6.
    #[test]
    fn test_is_local_link_local_v4_interface_scope() {
        let mut remote = create_test_service("test", "_http._tcp.local.", 8080);
        remote.addrs = vec![scoped_v4("169.254.5.6", "wlan0", 3)];
        let mut nearby = create_test_service("test", "_http._tcp.local.", 8080);
        nearby.addrs = vec![scoped_v4("169.254.5.6", "eth0", 2)];
        let local = link_local_set("169.254.5.6".parse().unwrap(), "eth0", 2);

        assert!(!remote.is_local(&local));
        assert!(nearby.is_local(&local));
    }

    #[test]
    fn test_service_entry_from_resolved_service_keeps_trailing_dot_instance() {
        let info = mdns_sd::ServiceInfo::new(
            "_http._tcp.local.",
            "ends.",
            "host.local.",
            "192.168.1.1",
            80,
            None::<std::collections::HashMap<String, String>>,
        )
        .unwrap();
        let resolved = info.as_resolved_service();

        let entry = ServiceEntry::from(resolved);
        assert_eq!(entry.fullname, "ends.._http._tcp.local.");
    }

    #[test]
    fn test_service_entry_from_resolved_service_unescapes_internal_dots() {
        let info = mdns_sd::ServiceInfo::new(
            "_http._tcp.local.",
            "foo.bar",
            "host.local.",
            "192.168.1.1",
            80,
            None::<std::collections::HashMap<String, String>>,
        )
        .unwrap();
        let resolved = info.as_resolved_service();

        let entry = ServiceEntry::from(resolved);
        assert_eq!(entry.fullname, "foo.bar._http._tcp.local.");
    }

    #[test]
    fn test_service_entry_from_resolved_service_keeps_wire_fullname() {
        let info = mdns_sd::ServiceInfo::new(
            "_http._tcp.local.",
            "foo.bar",
            "host.local.",
            "192.168.1.1",
            80,
            None::<std::collections::HashMap<String, String>>,
        )
        .unwrap();
        let resolved = info.as_resolved_service();
        let wire_fullname = resolved.get_fullname().to_string();

        let entry = ServiceEntry::from(resolved);
        // The daemon keys its caches by the escaped wire name, so it must
        // be kept verbatim next to the unescaped display fullname.
        assert_eq!(entry.wire_fullname.as_deref(), Some(wire_fullname.as_str()));
        assert_eq!(wire_fullname, r"foo\.bar._http._tcp.local.");
    }

    #[test]
    fn test_service_entry_from_state_dump_has_no_wire_fullname() {
        let dumped = create_test_service("test", "_http._tcp.local.", 80);
        let serializable = SerializableServiceEntry::from(&dumped);

        let entry = ServiceEntry::from(&serializable);
        assert_eq!(entry.wire_fullname, None);
    }

    #[test]
    fn test_service_entry_from_resolved_service_keeps_trailing_dot_after_internal_dots() {
        let info = mdns_sd::ServiceInfo::new(
            "_http._tcp.local.",
            "foo.bar.",
            "host.local.",
            "192.168.1.1",
            80,
            None::<std::collections::HashMap<String, String>>,
        )
        .unwrap();
        let resolved = info.as_resolved_service();

        let entry = ServiceEntry::from(resolved);
        assert_eq!(entry.fullname, "foo.bar.._http._tcp.local.");
    }

    #[test]
    fn test_display_fullname_unescapes_instance_dots() {
        assert_eq!(
            display_fullname(r"a\.a\.a._aa._tcp.local."),
            "a.a.a._aa._tcp.local."
        );
    }

    #[test]
    fn test_display_fullname_unescapes_backslash() {
        assert_eq!(
            display_fullname(r"back\\slash._http._tcp.local."),
            r"back\slash._http._tcp.local."
        );
    }

    #[test]
    fn test_display_fullname_keeps_escaped_trailing_dot() {
        assert_eq!(
            display_fullname(r"ends\.._http._tcp.local."),
            "ends.._http._tcp.local."
        );
    }

    #[test]
    fn test_display_fullname_lowercases_service_type_only() {
        assert_eq!(
            display_fullname("My TV._Http._TCP.local."),
            "My TV._http._tcp.local."
        );
    }

    #[test]
    fn test_display_fullname_matches_resolved_service_entry() {
        let info = mdns_sd::ServiceInfo::new(
            "_aa._tcp.local.",
            "a.a.a",
            "host.local.",
            "192.168.1.1",
            443,
            None::<std::collections::HashMap<String, String>>,
        )
        .unwrap();
        let resolved = info.as_resolved_service();
        let removed_fullname = resolved.get_fullname().to_string();

        let entry = ServiceEntry::from(resolved);
        assert_eq!(display_fullname(&removed_fullname), entry.fullname);
    }
}
