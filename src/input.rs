// Copyright 2026 hrzlgnm
// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]

use ratatui::{
    Frame,
    layout::Rect,
    style::Color,
    style::Style,
    widgets::{Block, Borders, Paragraph},
};

/// Height of the text input overlay at the bottom of the terminal.
/// Covers the same rows as the filter status bar, whose height is
/// `FILTER_STATUS_BAR_HEIGHT` in `tui_app`; keep the two in sync or the
/// mouse will aim presses at rows the overlay does not cover.
pub const INPUT_OVERLAY_HEIGHT: u16 = 3;

/// Rect of the text input overlay: the bottom rows of `area`. Shared by
/// the renderer and the mouse path, so presses aimed at the input do
/// not fall through to the panes behind it.
pub fn input_area(area: Rect) -> Rect {
    let height = area.height.min(INPUT_OVERLAY_HEIGHT);
    Rect::new(
        area.x,
        area.y + area.height.saturating_sub(height),
        area.width,
        height,
    )
}

#[derive(Clone, Debug)]
pub struct InputState {
    active: bool,
    text: String,
    title: String,
}

impl InputState {
    pub fn new(title: &str) -> Self {
        Self {
            active: false,
            text: String::new(),
            title: title.into(),
        }
    }

    pub fn activate(&mut self) {
        self.active = true;
    }

    pub fn deactivate(&mut self) {
        self.active = false;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn clear(&mut self) {
        self.active = false;
        self.text.clear();
    }

    pub fn add_char(&mut self, ch: char) {
        self.text.push(ch);
    }

    pub fn remove_char(&mut self) {
        self.text.pop();
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set_text(&mut self, text: &str) {
        self.text = text.into();
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn title(&self) -> &str {
        &self.title
    }
}

pub fn render_input(
    f: &mut Frame,
    input_state: &InputState,
    area: Rect,
    border_style: Style,
    fg_color: Color,
) {
    let overlay_area = input_area(area);

    let input_text = format!("{}_", input_state.text());

    let input_widget = Paragraph::new(input_text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(input_state.title()),
        )
        .style(Style::default().fg(fg_color));

    f.render_widget(input_widget, overlay_area);
}

#[cfg(test)]
mod tests {
    use super::*;

    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn test_new_input_state_is_inactive_empty_and_titled() {
        let state = InputState::new("Filter");

        assert!(!state.is_active());
        assert!(state.is_empty());
        assert_eq!(state.text(), "");
        assert_eq!(state.title(), "Filter");
    }

    #[test]
    fn test_activate_and_deactivate_toggle_active_flag() {
        let mut state = InputState::new("Filter");

        state.activate();
        assert!(state.is_active());

        state.deactivate();
        assert!(!state.is_active());
    }

    #[test]
    fn test_add_and_remove_char_edit_text_in_order() {
        let mut state = InputState::new("Filter");
        state.activate();
        state.add_char('a');
        state.add_char('b');

        assert_eq!(state.text(), "ab");
        assert!(!state.is_empty());

        state.remove_char();
        assert_eq!(state.text(), "a");
    }

    #[test]
    fn test_remove_char_from_empty_input_stays_empty() {
        let mut state = InputState::new("Filter");

        state.remove_char();

        assert!(state.is_empty());
        assert_eq!(state.text(), "");
    }

    #[test]
    fn test_clear_empties_text_and_deactivates() {
        let mut state = InputState::new("Filter");
        state.activate();
        state.set_text("ssh");

        state.clear();

        assert!(state.is_empty());
        assert!(!state.is_active());
    }

    #[test]
    fn test_set_text_replaces_previous_text() {
        let mut state = InputState::new("Filter");
        state.set_text("ssh");
        state.set_text("http");

        assert_eq!(state.text(), "http");
    }

    #[test]
    fn test_cloned_input_state_edits_independently_of_original() {
        let mut state = InputState::new("Filter");
        state.set_text("ssh");
        let mut clone = state.clone();

        clone.add_char('2');

        assert_eq!(state.text(), "ssh");
        assert_eq!(clone.text(), "ssh2");
    }

    #[test]
    fn test_input_area_takes_bottom_rows_of_area() {
        let area = Rect::new(2, 3, 40, 10);

        assert_eq!(input_area(area), Rect::new(2, 10, 40, 3));
    }

    #[test]
    fn test_input_area_clamps_to_area_shorter_than_overlay() {
        let area = Rect::new(0, 5, 20, 2);

        assert_eq!(input_area(area), area);
    }

    #[test]
    fn test_input_area_of_zero_height_area_is_empty_at_its_bottom() {
        let area = Rect::new(1, 4, 20, 0);

        assert_eq!(input_area(area), Rect::new(1, 4, 20, 0));
    }

    #[test]
    fn test_render_input_draws_title_text_and_cursor_underscore() {
        let mut state = InputState::new("Filter");
        state.set_text("ab");
        let area = Rect::new(0, 0, 20, 10);
        let backend = TestBackend::new(20, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                render_input(f, &state, area, Style::default(), Color::White);
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        let row = |y: u16| -> String {
            (0..area.width)
                .map(|x| buffer.cell((x, y)).unwrap().symbol())
                .collect()
        };
        // The 3-row overlay sits on the bottom rows of the 10-row area:
        // border+title on row 7, text+cursor on row 8, bottom border on 9.
        assert!(row(7).contains("Filter"), "row 7: {:?}", row(7));
        assert!(row(7).contains('┌'), "row 7: {:?}", row(7));
        assert!(row(8).contains("ab_"), "row 8: {:?}", row(8));
        assert!(!row(0).contains("Filter"), "row 0: {:?}", row(0));
    }
}
