// Copyright 2026 hrzlgnm
// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]

use std::io::{self, Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::{
    cursor::Show,
    event::{DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};

use ratatui::{
    Frame, Terminal,
    backend::{Backend, ClearType, CrosstermBackend, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
    style::{Color, Modifier, Style},
};

use crate::mouse::PointerShape;

/// Whether terminal colors are disabled via `NO_COLOR`.
///
/// Mirrors crossterm's own predicate so the wrapper below and the
/// escape-sequence layer agree on when colors are off.
pub(crate) fn colors_disabled() -> bool {
    std::env::var("NO_COLOR")
        .map(|value| !value.is_empty())
        .unwrap_or(false)
}

/// Returns `style` with reverse video added when colors are disabled.
///
/// Under `NO_COLOR` explicit colors are stripped (see [`NoColorBackend`]),
/// leaving reverse video as the selection cue. In color mode the style is
/// returned unchanged so the palette carries the selection.
pub(crate) fn with_monochrome_selection(style: Style, no_color: bool) -> Style {
    if no_color {
        style.add_modifier(Modifier::REVERSED)
    } else {
        style
    }
}

/// [`Backend`] wrapper that drops colors when `NO_COLOR` is set.
///
/// crossterm skips color escape sequences under `NO_COLOR`, but still emits
/// the now-empty `SetColors` sequence (`ESC[;m`), which terminals interpret
/// as SGR reset. Since color sequences are queued after attribute sequences,
/// that stray reset wipes modifiers such as `REVERSED` selection or
/// `CROSSED_OUT` offline markers on every explicitly colored cell. Mapping
/// all cells to reset colors avoids emitting the sequence entirely, so
/// attribute-only styling survives in monochrome mode.
#[derive(Debug)]
struct NoColorBackend<B: Backend> {
    inner: B,
    strip_colors: bool,
}

impl<B: Backend> NoColorBackend<B> {
    fn new(inner: B) -> Self {
        Self {
            inner,
            strip_colors: colors_disabled(),
        }
    }

    fn inner_mut(&mut self) -> &mut B {
        &mut self.inner
    }
}

impl<B: Backend> Backend for NoColorBackend<B> {
    type Error = B::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        if !self.strip_colors {
            return self.inner.draw(content);
        }
        let mut plain = Vec::new();
        for (x, y, cell) in content {
            let mut cell = cell.clone();
            cell.fg = Color::Reset;
            cell.bg = Color::Reset;
            cell.underline_color = Color::Reset;
            plain.push((x, y, cell));
        }
        self.inner
            .draw(plain.iter().map(|(x, y, cell)| (*x, *y, cell)))
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.inner.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()
    }
}

/// OSC 22 pointer-shape request, with names from the standard set
/// kitty's pointer-shape spec requires of every conforming terminal
/// (`ew-resize`/`ns-resize`; CSS's `col-resize`/`row-resize` are not in
/// it). Terminals without OSC 22 ignore the sequence, leaving the seam
/// glow as the only resize cue.
fn pointer_escape(shape: PointerShape) -> &'static [u8] {
    match shape {
        PointerShape::Default => b"\x1b]22;default\x1b\\",
        PointerShape::ColResize => b"\x1b]22;ew-resize\x1b\\",
        PointerShape::RowResize => b"\x1b]22;ns-resize\x1b\\",
    }
}

/// Remembers the pointer shape last sent to the terminal, so the escape
/// is written only when the wanted shape changes rather than per frame.
#[derive(Debug, Default)]
struct PointerTracker {
    /// `None` while the shown shape is unknown: before the first send,
    /// and after a failed one, whose bytes may have reached the terminal
    /// in part.
    shown: Option<PointerShape>,
}

impl PointerTracker {
    /// Show `shape` unless it is already shown.
    fn sync(&mut self, out: &mut impl Write, shape: PointerShape) -> io::Result<()> {
        if self.shown == Some(shape) {
            return Ok(());
        }
        self.shown = None;
        out.write_all(pointer_escape(shape))?;
        out.flush()?;
        self.shown = Some(shape);
        Ok(())
    }

    /// Entering the TUI always sends the default, clearing a shape an
    /// earlier process may have left behind.
    fn enter(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.shown = None;
        self.sync(out, PointerShape::Default)
    }

    /// Leaving the TUI puts the pointer back to the default.
    fn reset(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.sync(out, PointerShape::Default)
    }
}

/// Whether the TUI owns the terminal. Process-wide so the panic hook,
/// which runs outside any `TuiTerminal`, leaves a terminal that was
/// already restored (after quit, or while suspended) alone. Taking it
/// with `swap` makes exactly one of `stop()`, `Drop` and the hook tear
/// down.
static TUI_ACTIVE: AtomicBool = AtomicBool::new(false);

/// The TUI's terminal setup after raw mode, undone by [`teardown`].
fn setup(out: &mut impl Write) -> io::Result<()> {
    execute!(
        out,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableFocusChange
    )
}

/// Undo the TUI's terminal setup. Callers reset the pointer first.
///
/// Attempts every step even when an earlier one fails: skipping the rest
/// would leave raw mode or the alternate screen inconsistent for
/// whoever runs next. The first error is returned.
fn teardown(out: &mut impl Write) -> io::Result<()> {
    let results = [
        execute!(out, DisableMouseCapture),
        execute!(out, DisableFocusChange),
        execute!(out, LeaveAlternateScreen),
        disable_raw_mode(),
        execute!(out, Show),
    ];
    results.into_iter().collect()
}

/// The panic hook's restore: tear down only a TUI that is still up.
fn restore_after_panic(out: &mut impl Write) {
    if TUI_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = out.write_all(pointer_escape(PointerShape::Default));
        let _ = teardown(out);
    }
}

/// Restore the terminal before the previous panic hook reports.
///
/// Only for builds that abort on panic: they skip `Drop`, but the hook
/// still runs first, and restoring before the report keeps the panic
/// message on the normal screen instead of the discarded alternate one.
/// Unwinding builds restore through `Drop`, and must not tear down for
/// a panic in a spawned task, which tokio catches while the TUI runs on.
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_after_panic(&mut io::stdout());
        previous(info);
    }));
}

pub struct TuiTerminal {
    terminal: Terminal<NoColorBackend<CrosstermBackend<Stdout>>>,
    pointer: PointerTracker,
}

impl TuiTerminal {
    /// Creates a new terminal in TUI mode.
    ///
    /// Enables raw mode, enters the alternate screen and captures the
    /// mouse, so borders are draggable and clicks and wheel reach the
    /// app. Focus reporting comes with capture: a drag's button release
    /// can go to another window, so losing focus ends the drag. Both are
    /// released again on [`TuiTerminal::stop`], or by the panic hook this
    /// installs, since release builds abort on panic without running
    /// `Drop`.
    ///
    /// # Errors
    /// Returns an error if enabling raw mode, entering the alternate
    /// screen, capturing the mouse or enabling focus reporting fails.
    /// On failure, everything applied so far is torn down before returning.
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        enable_raw_mode()?;

        let mut stdout = std::io::stdout();
        if let Err(e) = setup(&mut stdout) {
            let _ = teardown(&mut stdout);
            return Err(Box::new(e));
        }

        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(NoColorBackend::new(backend)) {
            Ok(terminal) => {
                let mut tui = Self {
                    terminal,
                    pointer: PointerTracker::default(),
                };
                TUI_ACTIVE.store(true, Ordering::SeqCst);
                tui.enter_pointer();
                if cfg!(panic = "abort") {
                    install_panic_hook();
                }
                Ok(tui)
            }
            Err(e) => {
                let _ = teardown(&mut std::io::stdout());
                Err(Box::new(e))
            }
        }
    }

    /// Starts (or restarts) the TUI mode.
    ///
    /// Re-enables raw mode, re-enters the alternate screen and
    /// re-captures the mouse (with focus reporting) if currently stopped.
    /// This is useful for pausing and resuming the TUI.
    ///
    /// # Errors
    /// Returns an error if enabling raw mode, entering the alternate
    /// screen, capturing the mouse or enabling focus reporting fails.
    /// On failure, everything applied so far is torn down before returning.
    #[cfg(unix)]
    pub fn start(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if !TUI_ACTIVE.load(Ordering::SeqCst) {
            enable_raw_mode()?;

            if let Err(e) = setup(self.backend_mut()) {
                let _ = teardown(self.backend_mut());
                return Err(Box::new(e));
            }

            TUI_ACTIVE.store(true, Ordering::SeqCst);
            self.enter_pointer();
        }
        Ok(())
    }

    /// Stops the TUI mode, restoring the normal terminal state.
    ///
    /// Leaves the alternate screen, releases mouse capture, disables raw
    /// mode, and shows the cursor. After calling `stop()`, the terminal
    /// can be restarted with `start()`.
    ///
    /// # Errors
    /// Returns an error if any cleanup operation fails.
    pub fn stop(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if TUI_ACTIVE.swap(false, Ordering::SeqCst) {
            let pointer = self.pointer.reset(self.terminal.backend_mut().inner_mut());
            let rest = teardown(self.backend_mut());
            pointer.and(rest)?;
        }
        Ok(())
    }

    /// Restores the terminal to its original state.
    ///
    /// This is an alias for `stop()` provided for semantic clarity.
    /// Use this when permanently exiting the TUI application.
    ///
    /// # Errors
    /// Returns an error if any cleanup operation fails.
    pub fn restore(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.stop()
    }

    /// Clears the terminal and forces a full redraw on the next draw call.
    ///
    /// This is needed when the terminal state may be corrupted (e.g., after suspend/resume)
    /// because ratatui uses diff-based rendering and won't repaint unchanged areas.
    ///
    /// # Errors
    /// Returns an error if clearing fails.
    #[cfg(unix)]
    pub fn clear(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.terminal.clear().map_err(Into::into)
    }

    /// Returns the terminal area as a rectangle.
    ///
    /// Convenience method that returns a `Rect` covering the full terminal.
    ///
    /// # Errors
    /// Returns an error if the terminal size cannot be determined.
    pub fn get_area(&self) -> Result<ratatui::layout::Rect, Box<dyn std::error::Error>> {
        let size = self.terminal.size()?;
        Ok(ratatui::layout::Rect::new(0, 0, size.width, size.height))
    }

    /// Draws content to the terminal.
    ///
    /// # Arguments
    /// * `f` - A closure that receives a mutable frame for rendering.
    ///
    /// # Errors
    /// Returns an error if drawing fails.
    pub fn draw<F>(&mut self, f: F) -> Result<(), Box<dyn std::error::Error>>
    where
        F: FnOnce(&mut Frame),
    {
        self.terminal.draw(f)?;
        Ok(())
    }

    /// Show the app's wanted pointer shape, after a frame was drawn.
    ///
    /// # Errors
    /// Returns an error if writing the escape fails; the next call then
    /// sends it again.
    pub fn sync_pointer(&mut self, shape: PointerShape) -> io::Result<()> {
        self.pointer
            .sync(self.terminal.backend_mut().inner_mut(), shape)
    }

    /// Send the default pointer on entering the TUI. A failure is only
    /// logged: the shape is then unknown, so the next sync or reset
    /// sends again.
    fn enter_pointer(&mut self) {
        if let Err(e) = self.pointer.enter(self.terminal.backend_mut().inner_mut()) {
            log::debug!("Failed to reset the mouse pointer shape: {}", e);
        }
    }

    fn backend_mut(&mut self) -> &mut CrosstermBackend<Stdout> {
        self.terminal.backend_mut().inner_mut()
    }
}

impl Drop for TuiTerminal {
    fn drop(&mut self) {
        if TUI_ACTIVE.swap(false, Ordering::SeqCst) {
            let _ = self.pointer.reset(self.terminal.backend_mut().inner_mut());
            let _ = teardown(self.backend_mut());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::RefCell;
    use std::io;
    use std::rc::Rc;

    use ratatui::style::{Modifier, Style};

    use crate::mouse::PointerShape;

    /// Writer that fails every write, standing in for a broken terminal.
    struct FailingWriter;

    impl io::Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("broken pipe"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_panic_restore_tears_down_only_an_active_tui() {
        TUI_ACTIVE.store(true, Ordering::SeqCst);
        let mut out = Vec::new();
        restore_after_panic(&mut out);
        assert!(out.starts_with(pointer_escape(PointerShape::Default)));
        assert!(!TUI_ACTIVE.load(Ordering::SeqCst));

        // Windows consoles without ANSI support get the teardown as
        // console API calls instead of bytes, so only Unix pins them.
        #[cfg(unix)]
        {
            let mut expected = pointer_escape(PointerShape::Default).to_vec();
            crossterm::queue!(
                expected,
                DisableMouseCapture,
                DisableFocusChange,
                LeaveAlternateScreen,
                Show
            )
            .unwrap();
            assert_eq!(out, expected);
        }

        // Already restored (after quit, or while suspended): untouched.
        let mut out = Vec::new();
        restore_after_panic(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn test_pointer_escape_encodes_osc22_shapes() {
        assert_eq!(
            pointer_escape(PointerShape::Default),
            b"\x1b]22;default\x1b\\"
        );
        assert_eq!(
            pointer_escape(PointerShape::ColResize),
            b"\x1b]22;ew-resize\x1b\\"
        );
        assert_eq!(
            pointer_escape(PointerShape::RowResize),
            b"\x1b]22;ns-resize\x1b\\"
        );
    }

    #[test]
    fn test_pointer_tracker_writes_only_on_change() {
        let mut tracker = PointerTracker::default();
        let mut out = Vec::new();
        tracker.enter(&mut out).unwrap();
        assert_eq!(out, pointer_escape(PointerShape::Default));

        out.clear();
        tracker.sync(&mut out, PointerShape::Default).unwrap();
        assert!(out.is_empty(), "unchanged shape must not be resent");

        tracker.sync(&mut out, PointerShape::RowResize).unwrap();
        tracker.sync(&mut out, PointerShape::RowResize).unwrap();
        assert_eq!(out, pointer_escape(PointerShape::RowResize));

        out.clear();
        tracker.sync(&mut out, PointerShape::ColResize).unwrap();
        assert_eq!(out, pointer_escape(PointerShape::ColResize));
    }

    #[test]
    fn test_pointer_tracker_enter_always_sends_default() {
        let mut tracker = PointerTracker::default();
        let mut out = Vec::new();
        tracker.enter(&mut out).unwrap();
        tracker.enter(&mut out).unwrap();
        assert_eq!(out, pointer_escape(PointerShape::Default).repeat(2));
    }

    #[test]
    fn test_pointer_tracker_reset_sends_default_only_when_needed() {
        let mut tracker = PointerTracker::default();
        let mut out = Vec::new();
        tracker.enter(&mut out).unwrap();
        out.clear();
        tracker.reset(&mut out).unwrap();
        assert!(out.is_empty(), "default already shown");

        tracker.sync(&mut out, PointerShape::ColResize).unwrap();
        out.clear();
        tracker.reset(&mut out).unwrap();
        assert_eq!(out, pointer_escape(PointerShape::Default));

        // A fresh tracker has never sent anything: the shown shape is
        // unknown, so reset sends.
        let mut out = Vec::new();
        PointerTracker::default().reset(&mut out).unwrap();
        assert_eq!(out, pointer_escape(PointerShape::Default));
    }

    #[test]
    fn test_pointer_tracker_failed_write_leaves_shape_unknown() {
        let mut tracker = PointerTracker::default();
        let mut out = Vec::new();
        tracker.enter(&mut out).unwrap();
        tracker.sync(&mut out, PointerShape::RowResize).unwrap();

        assert!(
            tracker
                .sync(&mut FailingWriter, PointerShape::Default)
                .is_err()
        );

        // The failed escape may have reached the terminal in part, so
        // the same shape and the reset both send again.
        out.clear();
        tracker.sync(&mut out, PointerShape::Default).unwrap();
        assert_eq!(out, pointer_escape(PointerShape::Default));

        assert!(
            tracker
                .sync(&mut FailingWriter, PointerShape::RowResize)
                .is_err()
        );
        out.clear();
        tracker.reset(&mut out).unwrap();
        assert_eq!(out, pointer_escape(PointerShape::Default));
    }

    #[derive(Debug, Default)]
    struct RecordingBackend {
        drawn: Vec<(u16, u16, Cell)>,
        cursor_positions: Vec<Position>,
        cleared_regions: Vec<ClearType>,
    }

    impl Backend for RecordingBackend {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.drawn
                .extend(content.map(|(x, y, cell)| (x, y, cell.clone())));
            Ok(())
        }

        fn hide_cursor(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        fn show_cursor(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
            Ok(Position::new(0, 0))
        }

        fn set_cursor_position<P: Into<Position>>(
            &mut self,
            position: P,
        ) -> Result<(), Self::Error> {
            self.cursor_positions.push(position.into());
            Ok(())
        }

        fn clear(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
            self.cleared_regions.push(clear_type);
            Ok(())
        }

        fn size(&self) -> Result<Size, Self::Error> {
            Ok(Size::new(80, 24))
        }

        fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
            Ok(WindowSize {
                columns_rows: Size::new(80, 24),
                pixels: Size::new(0, 0),
            })
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    fn selected_cell() -> Cell {
        let mut cell = Cell::default();
        cell.set_symbol("x");
        cell.fg = Color::White;
        cell.bg = Color::DarkGray;
        cell.underline_color = Color::White;
        cell.modifier = Modifier::REVERSED;
        cell
    }

    #[test]
    fn test_no_color_backend_strips_colors_keeps_modifiers() {
        let cell = selected_cell();
        let mut backend = NoColorBackend {
            inner: RecordingBackend::default(),
            strip_colors: true,
        };
        backend.draw([(0u16, 0u16, &cell)].into_iter()).unwrap();

        assert_eq!(backend.inner.drawn.len(), 1);
        let (_, _, drawn) = &backend.inner.drawn[0];
        assert_eq!(drawn.fg, Color::Reset);
        assert_eq!(drawn.bg, Color::Reset);
        assert_eq!(drawn.underline_color, Color::Reset);
        assert_eq!(drawn.modifier, Modifier::REVERSED);
        assert_eq!(drawn.symbol(), "x");
    }

    #[test]
    fn test_no_color_backend_passes_cells_through_when_colors_enabled() {
        let cell = selected_cell();
        let mut backend = NoColorBackend {
            inner: RecordingBackend::default(),
            strip_colors: false,
        };
        backend.draw([(0u16, 0u16, &cell)].into_iter()).unwrap();

        assert_eq!(backend.inner.drawn.len(), 1);
        let (_, _, drawn) = &backend.inner.drawn[0];
        assert_eq!(drawn.fg, Color::White);
        assert_eq!(drawn.bg, Color::DarkGray);
        assert_eq!(drawn.modifier, Modifier::REVERSED);
    }

    #[test]
    fn test_with_monochrome_selection_adds_reversed_without_colors() {
        let base = Style::default().add_modifier(Modifier::BOLD);
        let style = with_monochrome_selection(base, true);
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert!(style.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(style.fg, base.fg);
        assert_eq!(style.bg, base.bg);
    }

    #[test]
    fn test_with_monochrome_selection_keeps_style_with_colors() {
        let base = Style::default().bg(Color::DarkGray).fg(Color::White);
        let style = with_monochrome_selection(base, false);
        assert_eq!(style.fg, Some(Color::White));
        assert_eq!(style.bg, Some(Color::DarkGray));
        assert!(!style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn test_no_color_backend_delegates_terminal_ops() {
        let mut backend = NoColorBackend {
            inner: RecordingBackend::default(),
            strip_colors: true,
        };
        assert!(backend.hide_cursor().is_ok());
        assert!(backend.show_cursor().is_ok());
        assert!(backend.clear().is_ok());
        assert!(backend.flush().is_ok());
        assert_eq!(backend.size().unwrap(), Size::new(80, 24));
        assert_eq!(backend.get_cursor_position().unwrap(), Position::new(0, 0));
        backend.set_cursor_position(Position::new(5, 6)).unwrap();
        assert_eq!(backend.inner.cursor_positions, [Position::new(5, 6)]);
        backend.clear_region(ClearType::All).unwrap();
        assert_eq!(backend.inner.cleared_regions, [ClearType::All]);
        assert_eq!(
            backend.window_size().unwrap(),
            WindowSize {
                columns_rows: Size::new(80, 24),
                pixels: Size::new(0, 0),
            }
        );
    }

    #[test]
    fn test_no_color_backend_new_matches_env_and_exposes_inner_mut() {
        let cell = selected_cell();
        let mut backend = NoColorBackend::new(RecordingBackend::default());
        assert_eq!(backend.strip_colors, colors_disabled());

        backend.inner_mut().drawn.push((1, 2, cell.clone()));
        assert_eq!(backend.inner.drawn.len(), 1);

        backend.draw([(0u16, 0u16, &cell)].into_iter()).unwrap();
        let (_, _, drawn) = &backend.inner.drawn[1];
        if backend.strip_colors {
            assert_eq!(drawn.fg, Color::Reset);
        } else {
            assert_eq!(drawn.fg, Color::White);
        }
    }

    #[test]
    fn test_setup_writes_alternate_screen_mouse_and_focus_sequences() {
        let mut out = Vec::new();

        setup(&mut out).unwrap();

        let written = String::from_utf8(out).unwrap();
        assert!(written.contains("\x1b[?1049h"), "{written:?}");
        assert!(written.contains("\x1b[?1006h"), "{written:?}");
        assert!(written.contains("\x1b[?1004h"), "{written:?}");
    }

    #[test]
    fn test_setup_propagates_writer_error() {
        assert!(setup(&mut FailingWriter).is_err());
    }

    /// End-to-end through the real [`CrosstermBackend`]: under `NO_COLOR`,
    /// crossterm renders an emptied `SetColors` as `ESC[;m`, which terminals
    /// read as SGR reset and which used to wipe the `REVERSED` selection right
    /// before the glyphs. The wrapper must prevent that sequence entirely.
    /// This holds regardless of the process `NO_COLOR` value because the
    /// wrapper strips colors before crossterm ever sees them.
    #[test]
    fn test_no_color_backend_emits_reverse_without_color_reset_wipe() {
        #[derive(Clone, Default)]
        struct SharedBuf(Rc<RefCell<Vec<u8>>>);

        impl io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let shared = SharedBuf::default();
        let mut backend = NoColorBackend {
            inner: CrosstermBackend::new(shared.clone()),
            strip_colors: true,
        };
        let style = Style::default()
            .bg(Color::DarkGray)
            .fg(Color::White)
            .add_modifier(Modifier::REVERSED);
        let cells: Vec<Cell> = "hi"
            .chars()
            .map(|ch| {
                let mut cell = Cell::default();
                cell.set_symbol(&ch.to_string());
                cell.set_style(style);
                cell
            })
            .collect();
        backend
            .draw(
                cells
                    .iter()
                    .enumerate()
                    .map(|(i, cell)| (i as u16, 0u16, cell)),
            )
            .unwrap();
        backend.flush().unwrap();
        let emitted = String::from_utf8_lossy(&shared.0.borrow()).into_owned();
        assert!(
            emitted.contains("\u{1b}[7m"),
            "reverse video must be emitted, got {emitted:?}"
        );
        assert!(
            !emitted.contains(";m"),
            "no emptied SetColors reset may precede the glyphs, got {emitted:?}"
        );
    }
}
