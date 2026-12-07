//! The suggestion list under a PR's Conversation comment box, as in VS
//! Code: the plugin's suggestions (Atlantis commands) that match the box's
//! first line. It opens as the text changes to something that matches,
//! `input.suggest` (⌃Space) shows or hides it, the suggestion keys move
//! through it and fill the box in, and Esc closes it before it closes the box.

use egui::{Pos2, Rect, Vec2};

use super::picker::Query;
use crate::plugins::conversation::Suggestion;
use crate::theme;

/// Most rows the list shows at once.
const MAX_ROWS: usize = 8;

/// What a key asks of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Toggle,
    Up,
    Down,
    Accept,
    Close,
}

/// The list's state; one per comment box.
#[derive(Debug, Clone, Default)]
pub struct Suggest {
    open: bool,
    /// Selected row among the matches.
    sel: usize,
    /// The text the list last followed: a change reopens it.
    seen: Option<String>,
}

impl Suggest {
    /// Indices of the suggestions matching `text`'s first line, in the
    /// plugin's order: every word of the line is in the suggestion (all of
    /// them for an empty line).
    pub fn matches(items: &[Suggestion], text: &str) -> Vec<usize> {
        let q = Query::new(text.lines().next().unwrap_or(""));
        (0..items.len()).filter(|&i| q.is_empty() || q.score(&items[i].text).is_some()).collect()
    }

    /// Follow the box's text: a new non-empty text opens the list on its
    /// first match; an empty one closes it.
    pub fn update(&mut self, text: &str) {
        if self.seen.as_deref() == Some(text) {
            return;
        }
        self.open = !text.trim().is_empty();
        self.sel = 0;
        self.seen = Some(text.to_string());
    }

    /// Whether the list is up: open, something matches, and the box doesn't
    /// already hold the one match.
    pub fn visible(&self, items: &[Suggestion], text: &str, matches: &[usize]) -> bool {
        self.open && !matches.is_empty() && !(matches.len() == 1 && items[matches[0]].text == text.trim())
    }

    /// Apply `key` (taken only while it means something: see
    /// [`Self::wants`]); returns the suggestion to fill in.
    pub fn key(&mut self, key: Key, matches: &[usize]) -> Option<usize> {
        let n = matches.len().max(1);
        match key {
            Key::Toggle => self.open = !self.open,
            Key::Up => self.sel = (self.sel + n - 1) % n,
            Key::Down => self.sel = (self.sel + 1) % n,
            Key::Close => self.open = false,
            Key::Accept => return matches.get(self.sel.min(n - 1)).copied(),
        }
        None
    }

    /// Whether the list takes `key` now (else the text field gets it):
    /// the toggle always, the rest while the list is up.
    pub fn wants(key: Key, visible: bool) -> bool {
        key == Key::Toggle || visible
    }

    /// `text` was filled in: the list closes until the text changes again.
    pub fn accepted(&mut self, text: &str) {
        self.open = false;
        self.seen = Some(text.to_string());
    }

    /// Draw the list under `field` (over it when `room` lacks the space
    /// below), above everything else; returns the suggestion clicked.
    pub fn ui(&mut self, ctx: &egui::Context, id: egui::Id, field: Rect, room: Rect, items: &[Suggestion], matches: &[usize]) -> Option<usize> {
        let row_h = 26.0;
        let shown = matches.len().min(MAX_ROWS);
        let h = shown as f32 * row_h + 8.0;
        let first = self.sel.saturating_sub(MAX_ROWS - 1);
        let y = if field.bottom() + 6.0 + h <= room.bottom() { field.bottom() + 6.0 } else { field.top() - 30.0 - h };
        let mut clicked = None;
        egui::Area::new(id).order(egui::Order::Foreground).fixed_pos(Pos2::new(field.left(), y)).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).fill(theme::PANEL).show(ui, |ui| {
                ui.set_width(field.width());
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                for (row, &i) in matches.iter().enumerate().skip(first).take(shown) {
                    if suggestion_row(ui, &items[i], row == self.sel).clicked() {
                        clicked = Some(i);
                    }
                }
            });
        });
        clicked
    }
}

/// One row of the list: the suggestion's text, its detail dimmed at the
/// right, both in Menlo like the box above it.
fn suggestion_row(ui: &mut egui::Ui, s: &Suggestion, selected: bool) -> egui::Response {
    let font = egui::FontId::monospace(12.5);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if selected { theme::SELECTED } else if resp.hovered() { theme::HOVER } else { egui::Color32::TRANSPARENT };
        ui.painter().rect_filled(rect, egui::CornerRadius::same(theme::RADIUS), fill);
        let detail = ui.painter().layout_no_wrap(s.detail.clone(), egui::FontId::monospace(11.5), theme::SUBTLE);
        let right = rect.right() - 10.0;
        ui.painter().galley(Pos2::new(right - detail.size().x, rect.center().y - detail.size().y / 2.0), detail.clone(), theme::SUBTLE);
        let width = (right - detail.size().x - 16.0 - (rect.left() + 10.0)).max(20.0);
        let mut job = egui::text::LayoutJob::simple_singleline(s.text.clone(), font, if s.dim { theme::DIM } else { theme::TEXT });
        job.wrap = egui::text::TextWrapping::truncate_at_width(width);
        let text = ui.painter().layout_job(job);
        ui.painter().galley(Pos2::new(rect.left() + 10.0, rect.center().y - text.size().y / 2.0), text, theme::TEXT);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<Suggestion> {
        ["atlantis plan", "atlantis apply -p infra-prod", "atlantis apply -p infra-staging", "atlantis apply", "atlantis unlock"]
            .iter()
            .map(|t| Suggestion { text: t.to_string(), detail: String::new(), dim: false })
            .collect()
    }

    #[test]
    fn matches_every_word_of_the_first_line_in_order() {
        let it = items();
        assert_eq!(Suggest::matches(&it, "atlantis apply "), [1, 2, 3]);
        assert_eq!(Suggest::matches(&it, "apply prod"), [1]);
        assert_eq!(Suggest::matches(&it, "atlantis apply -p infra\nmore text"), [1, 2], "only the first line counts");
        assert_eq!(Suggest::matches(&it, "").len(), 5, "an empty box: all of them");
        assert!(Suggest::matches(&it, "lgtm").is_empty());
    }

    #[test]
    fn opens_on_typing_closes_on_esc_until_the_text_changes() {
        let it = items();
        let mut s = Suggest::default();
        s.update("");
        assert!(!s.visible(&it, "", &Suggest::matches(&it, "")), "an empty box starts closed");
        assert_eq!(s.key(Key::Toggle, &[]), None);
        assert!(s.visible(&it, "", &Suggest::matches(&it, "")), "⌃Space shows every suggestion");

        let text = "atlantis apply ";
        let m = Suggest::matches(&it, text);
        s.update(text);
        assert!(s.visible(&it, text, &m), "a prefilled box opens");
        s.key(Key::Close, &m);
        s.update(text);
        assert!(!s.visible(&it, text, &m), "Esc closes it");
        let text = "atlantis apply -p";
        s.update(text);
        assert!(s.visible(&it, text, &Suggest::matches(&it, text)), "typing reopens it");
        assert!(!Suggest::wants(Key::Down, false) && Suggest::wants(Key::Toggle, false), "a closed list leaves the arrows to the field");
    }

    #[test]
    fn arrows_wrap_and_accept_fills_in() {
        let it = items();
        let mut s = Suggest::default();
        let text = "atlantis apply ";
        let m = Suggest::matches(&it, text);
        s.update(text);
        s.key(Key::Up, &m);
        assert_eq!(s.key(Key::Accept, &m), Some(3), "up from the first wraps to the last");
        s.key(Key::Down, &m);
        assert_eq!(s.key(Key::Accept, &m), Some(1));
        let filled = &it[1].text;
        s.accepted(filled);
        s.update(filled);
        assert!(!s.visible(&it, filled, &Suggest::matches(&it, filled)), "closed after filling in");
    }
}
