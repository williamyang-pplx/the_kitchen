//! Read-only code widget with vim navigation, used by the file viewer and
//! the plan reviewer. It paints a [`Doc`], inline blocks (plan
//! comments) and an optional comment editor, and turns plain
//! keys into [`Vim`] motions while focused. Rendered rows (`kitchen.render`)
//! and every card's text are Markdown, rendered as GitHub renders it, by
//! WebKit off screen ([`crate::web`]), and drawn as images.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, CornerRadius, FontId, Galley, Pos2, Rect, Sense, Shape, Stroke, Ui, Vec2};

use super::doc::{Doc, Fold, LineKind};
use super::suggest::{self, Suggest};
use super::vim::{Vim, VimAction, VimCmd, Viewport};
use crate::keybindings::{self, Cmd, FieldCmd, KeyFocus};
use crate::plugins::conversation::Suggestion;
use crate::plugins::decor::Reply;
use crate::theme;
use crate::web;

/// Scroll position; owned by the panel so it survives frames.
#[derive(Debug, Default, Clone)]
pub struct ViewState {
    /// First doc row whose unit (the row, its comment field and its blocks)
    /// is on screen.
    pub(super) top: usize,
    /// Pixels of that unit scrolled above the view's top edge.
    pub(super) offset: f32,
    pub left: usize,
    /// Text rows that fit, from the last frame.
    pub rows: usize,
    /// Cursor row at the end of the last frame: a change means the cursor moved.
    last_line: Option<usize>,
    /// Heights measured invisibly, for the doc length, width and font size
    /// in `md_key`; painting refreshes them, a new key clears them.
    heights: Heights,
    md_key: (usize, u32, u32),
    /// Height of the open comment field, measured as it was last painted (it
    /// grows with its text); `None` until it is painted.
    editor_h: Option<f32>,
    /// Which of the cursor line's boxes x / u / yy act on (an index among
    /// that line's boxes), and the line it was picked on.
    pick: usize,
    pick_line: Option<usize>,
    /// Each shown chat card's scroll, by its `Chat::id`; dropped when the card isn't shown.
    chats: HashMap<u64, ChatScroll>,
    /// Where each chat card's box was painted last frame, by its `Chat::id`:
    /// the wheel over one scrolls it (a frame old if the page scrolled since).
    chat_rects: Vec<(u64, Rect)>,
    /// Whether last frame's comment / ask field was wholly inside the view.
    pub(super) editor_in_view: bool,
}

/// How far a chat card is scrolled inside its box.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct ChatScroll {
    /// Pixels of the turns above the box's top edge.
    offset: f32,
    /// Turns when it was last laid out: one more jumps to the newest.
    turns: usize,
}

impl ChatScroll {
    /// Lay the scroll out for turns `hs` with range end `max`: a new turn puts
    /// the newest question at the box's top; the offset stays in range.
    fn pin(&mut self, hs: &[f32], max: f32) {
        if hs.len() != self.turns {
            self.turns = hs.len();
            self.offset = newest_top(hs);
        }
        self.offset = self.offset.clamp(0.0, max);
    }

    /// Scroll `dy` pixels (down when positive) within `0..=max`; returns the
    /// part it couldn't take, for the page.
    fn scroll(&mut self, dy: f32, max: f32) -> f32 {
        let new = (self.offset + dy).clamp(0.0, max.max(0.0));
        let taken = new - self.offset;
        self.offset = new;
        dy - taken
    }
}

/// A chat box from its turns' heights `hs` and the cap: its height (the
/// newest turn's, at most `cap`) and the scroll range's end.
fn chat_box(hs: &[f32], cap: f32) -> (f32, f32) {
    let content = hs.iter().sum::<f32>() + BLOCK_GAP * hs.len().saturating_sub(1) as f32;
    let height = hs.last().copied().unwrap_or(0.0).min(cap);
    (height, content - height)
}

/// Pixels from a chat's content top to its newest turn's top.
fn newest_top(hs: &[f32]) -> f32 {
    hs.iter().rev().skip(1).map(|h| h + BLOCK_GAP).sum()
}

impl ViewState {
    /// Show row `top` at the view's top edge.
    pub(super) fn scroll_to(&mut self, top: usize) {
        self.top = top;
        self.offset = 0.0;
    }

    /// The picked box on `line`, as an index into `boxes`.
    pub fn picked(&self, boxes: &[BoxSpan], line: usize) -> Option<usize> {
        (self.pick_line == Some(line)).then(|| line_boxes(boxes, line).get(self.pick).copied()).flatten()
    }

    /// The cursor is on `line`: pick its first box, or its last when the
    /// cursor came up from the line below (that box is nearest).
    fn repick(&mut self, boxes: &[BoxSpan], line: usize) {
        if self.pick_line == Some(line) {
            return;
        }
        let from_below = self.pick_line == Some(line + 1);
        self.pick = if from_below { line_boxes(boxes, line).len().saturating_sub(1) } else { 0 };
        self.pick_line = Some(line);
    }
}

/// A box that the line owning it can focus: a review thread, an ask thread
/// (several blocks), or a Comments-page entry (the row itself). Built each
/// frame, in the order they are drawn.
#[derive(Debug, Clone, PartialEq)]
pub struct BoxSpan {
    /// The row that owns it: the row it hangs under; row 0 for one above the first line.
    pub row: usize,
    pub at: BoxAt,
    /// What its pill says, e.g. "x resolve · yy copy link". Empty: no pill.
    pub hint: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoxAt {
    /// These blocks, all under (or, for row 0, above) `row`.
    Blocks(std::ops::Range<usize>),
    /// The row itself (a Comments-page entry card).
    Row,
}

/// The indices in `boxes` of the boxes that `line` owns, in order.
fn line_boxes(boxes: &[BoxSpan], line: usize) -> Vec<usize> {
    boxes.iter().enumerate().filter(|(_, b)| b.row == line).map(|(i, _)| i).collect()
}

/// j (`down`) or k on `line` with its `pick`-th box picked: the next or
/// previous box on the line, or None when the motion leaves the line.
fn step_box(boxes: &[BoxSpan], line: usize, pick: usize, down: bool) -> Option<usize> {
    let n = line_boxes(boxes, line).len();
    if down { (pick + 1 < n).then_some(pick + 1) } else { pick.checked_sub(1).filter(|_| n > 0) }
}

/// Measured heights: Markdown rows by doc row, cards by `card_key`. Cards
/// no longer shown are dropped every frame (a thinking card's text changes
/// every second).
#[derive(Debug, Default, Clone)]
struct Heights {
    rows: HashMap<usize, f32>,
    cards: HashMap<u64, f32>,
}

/// Heights in pixels of one doc row's unit, measured as it is painted.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Extent {
    /// File-level blocks drawn above the row (row 0 only).
    lead: f32,
    /// The row itself.
    row: f32,
    /// lead + row + comment field + the row's blocks.
    unit: f32,
}

/// A note drawn under a line.
#[derive(Debug, Clone, Default)]
pub struct Block {
    /// Doc index it follows; `None` = above the first line (file-level).
    pub after: Option<usize>,
    pub title: String,
    /// Markdown.
    pub body: String,
    pub color: Color32,
    pub dim: bool,
    /// A ⌘⇧A answer: `title` is the question, drawn as the card's heading.
    pub question: bool,
    /// Later comments of its thread, each under its own header.
    pub replies: Vec<Reply>,
    /// `owner/repo` that `#12`, `@al` and SHAs in the text link to.
    pub repo: Option<String>,
    /// A GitHub-style thread card (`cards::thread`): drawn as HTML only,
    /// in place of the title, body and replies.
    pub card: Option<super::cards::Thread>,
    /// A ⌘⇧A thread: its turns, drawn as one box that scrolls (see `Chat`);
    /// `title` and `body` are unused then, `dim` is the newest turn's.
    pub chat: Option<Chat>,
}

/// A ⌘⇧A thread drawn as one chat box: its turns stacked, oldest first, in a
/// box as tall as the newest (capped); the rest scrolls into view.
#[derive(Debug, Clone)]
pub struct Chat {
    /// The thread's id: keys its scroll in `ViewState`.
    pub id: u64,
    /// One question card (`Block::answer`) per turn.
    pub turns: Vec<Block>,
}

impl Block {
    /// A ⌘⇧A question under row `after`, with its answer (`None` while the
    /// model thinks; the card counts the seconds since `asked`).
    pub fn answer(after: usize, question: &str, answer: Option<&Result<String, String>>, asked: Instant) -> Block {
        let (body, color, dim) = match answer {
            None => (format!("thinking… {}s", asked.elapsed().as_secs()), theme::PURPLE, true),
            Some(Ok(t)) => (t.clone(), theme::PURPLE, false),
            Some(Err(e)) => (e.clone(), theme::RED, false),
        };
        Block { after: Some(after), title: question.to_string(), body, color, dim, question: true, ..Default::default() }
    }
}

/// Plugin decorations for one display line, in display (tab-expanded) byte
/// offsets. Applied while painting; never baked into the [`Doc`].
#[derive(Debug, Clone, Default)]
pub struct LineOverlay {
    /// Foreground colors that override the syntax colors.
    pub spans: Vec<(std::ops::Range<usize>, Color32)>,
    /// Underlined ranges (diagnostics).
    pub underlines: Vec<(std::ops::Range<usize>, Color32)>,
    /// Gutter sign.
    pub sign: Option<(char, Color32)>,
    /// Dim text after the line (the first diagnostic's message).
    pub virt: Option<(String, Color32)>,
}

/// Decorations by 1-based current-file line (`DocLine::new_no`).
#[derive(Debug, Clone, Default)]
pub struct Overlay {
    pub lines: std::collections::HashMap<usize, LineOverlay>,
}

/// The ⌘M comment field.
#[derive(Debug, Clone)]
pub struct Editor {
    /// First and last doc index the comment covers.
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub label: String,
    pub needs_focus: bool,
    /// A ⌘⇧A question: Enter submits it (⇧Enter: a new line).
    pub ask: bool,
    /// A ⌘⇧A follow-up: drawn under the line's cards (the thread), not above them.
    pub follow_up: bool,
    /// The PR's Comments page box: drawn above the first row (over the newest
    /// entry) instead of under row `end`; [`CodeView::suggestions`] drop down under it.
    pub suggest: Option<Suggest>,
}

#[derive(Debug, Default)]
pub struct Output {
    pub actions: Vec<VimAction>,
    pub clicked: bool,
    /// Esc pressed inside the editor.
    pub cancel_editor: bool,
    /// Enter pressed in a question field.
    pub submit_editor: bool,
    /// Links clicked in rendered Markdown, to open with `Link::Url`.
    pub urls: Vec<String>,
    /// Plugin leader maps that fired.
    pub plugin_commands: Vec<String>,
}

impl Output {
    /// After the frame, Esc in the field closes it (`editor`). egui drops
    /// the field's focus on that Esc, so vim saw it too: it must not also
    /// close the thread under the field. Then, on Enter in the field or a
    /// `submit_pending` (taken), whether the field is a question to send.
    pub fn settle_field(&mut self, editor: &mut Option<Editor>, submit_pending: &mut bool) -> Option<bool> {
        if self.cancel_editor {
            *editor = None;
            self.actions.retain(|a| !matches!(a, VimAction::Escape));
        }
        (std::mem::take(submit_pending) || self.submit_editor).then(|| editor.as_ref().is_some_and(|e| e.ask))
    }
}

/// A code view's status line in `rect`: the search prompt, else vim's
/// message, else `status`, else "-- VISUAL --" and `visual` while
/// selecting, else `fallback`'s; `pos` on the right.
pub fn status_line(ui: &mut Ui, rect: Rect, vim: &Vim, status: Option<&(String, bool)>, visual: &str, fallback: impl FnOnce() -> Option<(String, Color32)>, pos: &str) {
    use egui::RichText;
    ui.new_child(egui::UiBuilder::new().max_rect(rect)).horizontal_centered(|ui| {
        ui.add_space(8.0);
        if let Some((q, fwd)) = &vim.search_input {
            ui.label(RichText::new(format!("{}{q}▏", if *fwd { '/' } else { '?' })).monospace().size(12.0));
        } else if let Some(m) = &vim.message {
            ui.label(RichText::new(m).size(11.5).color(theme::YELLOW));
        } else if let Some((s, err)) = status {
            ui.label(RichText::new(s).size(11.5).color(if *err { theme::RED } else { theme::YELLOW }));
        } else if vim.anchor.is_some() {
            ui.label(RichText::new(format!("-- VISUAL --  {visual}")).size(11.5).color(theme::PURPLE));
        } else if let Some((text, color)) = fallback() {
            ui.label(RichText::new(text).size(11.5).color(color));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(8.0);
            ui.label(RichText::new(pos).monospace().size(11.0).color(theme::SUBTLE));
        });
    });
}

pub struct CodeView<'a> {
    pub doc: &'a Doc,
    pub vim: &'a mut Vim,
    pub state: &'a mut ViewState,
    pub blocks: &'a [Block],
    pub editor: Option<&'a mut Editor>,
    pub focused: bool,
    pub font_size: f32,
    /// Show base-side line numbers too (diff mode).
    pub two_gutters: bool,
    /// vim `relativenumber`: other rows show their distance from the cursor
    /// (the count for `5j`); the cursor row shows its real line number.
    pub relative: bool,
    /// Plugin highlights / diagnostics for the current file.
    pub overlay: Option<&'a Overlay>,
    /// `owner/repo` the doc's rendered Markdown links `#12` and `@al` to
    /// (GitHub renders it in that repo's context).
    pub repo: Option<&'a str>,
    /// What the editor's suggestion list offers (with `Editor::suggest`).
    pub suggestions: &'a [Suggestion],
    /// The boxes the cursor line can focus. Empty: none.
    pub boxes: &'a [BoxSpan],
    pub id: egui::Id,
    /// Viewer or Plan: which keys drive `vim`.
    pub focus: KeyFocus,
}

/// Comment field height before it is first painted: its label and four rows.
const EDITOR_HEIGHT: f32 = 118.0;
/// Space above a card or the comment field, and under it.
const BLOCK_TOP: f32 = 4.0;
const BLOCK_GAP: f32 = 12.0;
const EDITOR_GAP: f32 = 12.0;
/// Inside a card: padding around its text, and between its parts.
const CARD_PAD_X: f32 = 12.0;
const CARD_PAD_Y: f32 = 8.0;
const PART_GAP: f32 = 6.0;
/// Widest a card gets, in code columns: prose wider than this is hard to read.
const CARD_COLS: f32 = 100.0;
/// Most of the view's height a chat card's box takes.
const CHAT_VIEW_SHARE: f32 = 0.4;
/// Fewest text rows a chat box may be capped at, in a very short view.
const CHAT_MIN_CAP_ROWS: f32 = 4.0;

/// What painting and measuring share: the frame's metrics and inputs. Built
/// once per frame in `show`.
struct Geometry<'a> {
    doc: &'a Doc,
    blocks: &'a [Block],
    /// `card_key` of each of `blocks` at `block_width`.
    card_keys: &'a [u64],
    /// Doc row the comment field sits under, its height, and whether it sits
    /// above the first row instead (`Editor::top`).
    editor: Option<(usize, f32, bool)>,
    font: FontId,
    font_size: f32,
    cw: f32,
    row_h: f32,
    rect: Rect,
    text_x: f32,
    block_width: f32,
    overlay: Option<&'a Overlay>,
    /// `owner/repo` the doc's rendered Markdown links `#12` and `@al` to.
    repo: Option<&'a str>,
    /// Links in rendered Markdown painted this frame, for clicks.
    links: std::cell::RefCell<Vec<(Rect, String)>>,
}

impl Geometry<'_> {
    /// Plugin decorations of row `idx` (current-file lines only).
    fn over(&self, idx: usize) -> Option<&LineOverlay> {
        let line = &self.doc.lines[idx];
        line.new_no.filter(|_| line.kind != LineKind::Removed).and_then(|n| self.overlay.and_then(|o| o.lines.get(&n)))
    }

    /// Lays out row `idx` with its top at `y`, scrolled `left` columns: its
    /// galley (None for a Markdown row, which draws itself), where the text
    /// goes, and its height. `paint: false` draws a Markdown row invisibly.
    fn layout_row(&self, ui: &mut Ui, idx: usize, y: f32, left: usize, paint: bool) -> (Option<Arc<Galley>>, Pos2, f32) {
        let (rect, cw, font_size) = (self.rect, self.cw, self.font_size);
        let line = &self.doc.lines[idx];
        match line.render.as_deref() {
            Some(r) => {
                // Clear of the diff's +/- marker.
                let at = Pos2::new(self.text_x + cw * 0.8, y + 3.0);
                // A comment card's HTML goes around the Markdown.
                let (before, after) = line.card.as_deref().map_or(("", ""), |c| (c.before.as_str(), c.after.as_str()));
                let part = web::Part { before, markdown: &r.markdown, after };
                let look = web::Look { size: font_size + 1.0, dim: false };
                let mut links = Vec::new();
                let h = web::show(&ui.painter_at(rect), paint, &[part], self.repo, &look, at, rect.right() - at.x - 16.0, &mut links);
                if paint {
                    self.links.borrow_mut().extend(links);
                }
                (None, at, (h + 8.0).max(self.row_h))
            }
            None => {
                let job = match &line.fold {
                    Some(f) => LayoutJob::simple_singleline(fold_label(f), self.font.clone(), theme::SUBTLE),
                    None => line_job(line, left, &self.font, self.over(idx)),
                };
                (Some(ui.fonts_mut(|f| f.layout_job(job))), Pos2::new(self.text_x, y + 1.0), self.row_h)
            }
        }
    }

    /// Height of the blocks drawn after `after`, with their gaps; with
    /// `upto`, only the blocks up to and including block `upto`.
    fn blocks_height(&self, ui: &mut Ui, after: Option<usize>, upto: Option<usize>, heights: &mut Heights) -> f32 {
        let painter = ui.painter();
        self.blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.after == after)
            .take_while(|(i, _)| upto.is_none_or(|u| *i <= u))
            .map(|(i, _)| self.block_height(painter, i, heights) + BLOCK_GAP)
            .sum()
    }

    /// Block `i`'s height on screen: a chat card's box, any other card's `card_height`.
    fn block_height(&self, painter: &egui::Painter, i: usize, heights: &mut Heights) -> f32 {
        let b = &self.blocks[i];
        match &b.chat {
            Some(chat) => chat_box(&self.turn_heights(painter, chat, heights), self.chat_cap()).0,
            None => card_height(painter, b, self.card_keys[i], self.block_width, self.font_size, heights),
        }
    }

    /// Most a chat box may be tall.
    fn chat_cap(&self) -> f32 {
        (self.rect.height() * CHAT_VIEW_SHARE).max(self.row_h * CHAT_MIN_CAP_ROWS)
    }

    /// Heights of a chat card's turns, each its own card in `heights.cards`
    /// (so a "thinking… Ns" turn only re-measures itself).
    fn turn_heights(&self, painter: &egui::Painter, chat: &Chat, heights: &mut Heights) -> Vec<f32> {
        chat.turns.iter().map(|t| card_height(painter, t, card_key(t, self.block_width), self.block_width, self.font_size, heights)).collect()
    }

    /// Chat card `chat`'s turn heights, box height and scroll range end.
    fn chat_layout(&self, painter: &egui::Painter, chat: &Chat, heights: &mut Heights) -> (Vec<f32>, f32, f32) {
        let hs = self.turn_heights(painter, chat, heights);
        let (h, max) = chat_box(&hs, self.chat_cap());
        (hs, h, max)
    }

    /// Pixels from row `row`'s top to the bottom of box `b` under it: the
    /// row, its comment field, and its blocks up to the box's last. A box
    /// above row 0 gives 0; a Row box gives the row.
    fn box_bottom(&self, ui: &mut Ui, b: &BoxSpan, heights: &mut Heights) -> f32 {
        let e = self.extent(ui, b.row, heights);
        let BoxAt::Blocks(range) = &b.at else { return e.row };
        let Some(last) = range.end.checked_sub(1) else { return e.row };
        if self.blocks.get(last).is_some_and(|bl| bl.after.is_none()) {
            return 0.0;
        }
        let field = match self.editor {
            Some((end, h, false)) if end == b.row => h + EDITOR_GAP,
            _ => 0.0,
        };
        e.row + field + self.blocks_height(ui, Some(b.row), Some(last), heights)
    }

    /// Row `idx`'s extent. A Markdown row's height comes from `heights`
    /// when known; otherwise it is measured invisibly and stored.
    fn extent(&self, ui: &mut Ui, idx: usize, heights: &mut Heights) -> Extent {
        let top_field = match self.editor {
            Some((_, h, true)) if idx == 0 => h + EDITOR_GAP,
            _ => 0.0,
        };
        let lead = if idx == 0 { self.blocks_height(ui, None, None, heights) + top_field } else { 0.0 };
        let markdown = self.doc.lines[idx].render.is_some();
        let row = match heights.rows.get(&idx).filter(|_| markdown) {
            Some(h) => *h,
            // A text (or fold) row is always one row tall.
            None if !markdown => self.row_h,
            None => {
                let h = self.layout_row(ui, idx, self.rect.top(), 0, false).2;
                heights.rows.insert(idx, h);
                h
            }
        };
        let field = match self.editor {
            Some((end, h, false)) if end == idx => h + EDITOR_GAP,
            _ => 0.0,
        };
        let below = self.blocks_height(ui, Some(idx), None, heights);
        Extent { lead, row, unit: lead + row + field + below }
    }
}

impl CodeView<'_> {
    pub fn show(self, ui: &mut Ui) -> Output {
        let CodeView { doc, vim, state, blocks, mut editor, focused, font_size, two_gutters, relative, overlay, repo, suggestions, boxes, id, focus } = self;
        let mut out = Output::default();
        let rect = ui.available_rect_before_wrap();
        let resp = ui.interact(rect, id.with("area"), Sense::click());
        let font = FontId::monospace(font_size);
        let (cw, ch) = ui.ctx().fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
        let row_h = ch + 2.0;
        let n = doc.lines.len();
        let height = rect.height();
        state.rows = ((height / row_h).floor() as usize).max(1);
        let md_key = (n, rect.width().to_bits(), font_size.to_bits());
        if state.md_key != md_key {
            state.heights = Heights::default();
            state.md_key = md_key;
        }

        let editor_id = id.with("editor");
        let editor_focused = ui.memory(|m| m.has_focus(editor_id));
        let lines = &doc.lines[..];

        let max_no = doc.lines.iter().filter_map(|l| l.new_no.max(l.old_no)).max().unwrap_or(1);
        let digits = max_no.to_string().len().max(3) as f32;
        // A sign column only when some line has a sign.
        let sign_w = if overlay.is_some_and(|o| o.lines.values().any(|l| l.sign.is_some())) { cw + 6.0 } else { 0.0 };
        let one_gutter = digits * cw + 12.0;
        let gutter = sign_w + if two_gutters { one_gutter * 2.0 } else { one_gutter };
        let text_x = rect.left() + gutter + 6.0;
        let visible_cols = (((rect.right() - text_x) / cw).floor() as usize).max(8);
        let block_width = (rect.width() - gutter - 24.0).min(CARD_COLS * cw + CARD_PAD_X * 2.0);
        // Hashed once a frame: a key covers a card's whole text.
        let card_keys: Vec<u64> = blocks.iter().map(|b| card_key(b, block_width)).collect();
        // A chat card's turns are each measured as a card of their own.
        let chats: Vec<&Chat> = blocks.iter().filter_map(|b| b.chat.as_ref()).collect();
        let turn_keys = chats.iter().flat_map(|c| &c.turns).map(|t| card_key(t, block_width));
        let shown: HashSet<u64> = card_keys.iter().copied().chain(turn_keys).collect();
        state.heights.cards.retain(|k, _| shown.contains(k));
        state.chats.retain(|id, _| chats.iter().any(|c| c.id == *id));
        if editor.is_none() {
            state.editor_h = None;
        }
        let editor_h = state.editor_h.unwrap_or(EDITOR_HEIGHT);
        let geo = Geometry {
            doc,
            blocks,
            card_keys: &card_keys,
            editor: editor.as_deref().map(|ed| (ed.end, editor_h, ed.suggest.is_some())),
            font: font.clone(),
            font_size,
            cw,
            row_h,
            rect,
            text_x,
            block_width,
            overlay,
            repo,
            links: Default::default(),
        };
        let before = (state.top, state.offset);
        // j / k moved between the boxes of the cursor line.
        let mut box_moved = false;

        // ---- keys -> vim
        if focused && !editor_focused && n > 0 {
            let km = keybindings::current();
            let now = Instant::now();
            for press in ui.input(keybindings::presses) {
                let view = Viewport { top: state.top, rows: state.rows };
                let anchored = vim.anchor.is_some();
                // A row taller than the view (a whole rendered document)
                // scrolls under the motion keys until its edge shows.
                let mut tall = |state: &mut ViewState, cmd: VimCmd, count: Option<usize>, cur: usize| -> bool {
                    let row = rows_in_view(state.top, state.offset, height, n, &mut |i| geo.extent(ui, i, &mut state.heights)).into_iter().find(|r| r.0 == cur);
                    let Some((_, top, h)) = row.filter(|r| r.2 > height) else { return false };
                    let (at_top, at_bottom) = (top >= -0.5, top + h <= height + 0.5);
                    let d = match cmd {
                        VimCmd::Down => row_h * 2.0,
                        VimCmd::Up => -row_h * 2.0,
                        VimCmd::ScrollDown => row_h,
                        VimCmd::ScrollUp => -row_h,
                        VimCmd::HalfPageDown => height / 2.0,
                        VimCmd::HalfPageUp => -height / 2.0,
                        VimCmd::PageDown => height,
                        VimCmd::PageUp => -height,
                        VimCmd::GoToLine if count.is_none() => h,
                        VimCmd::GoToTop => -h,
                        _ => return false,
                    };
                    // At the row's edge the motion leaves it, as on any row.
                    if (d > 0.0 && at_bottom) || (d < 0.0 && at_top) {
                        return false;
                    }
                    // No further than the row's edges.
                    let d = d.clamp(top.min(0.0), (top + h - height).max(0.0));
                    (state.top, state.offset) = scroll_px(state.top, state.offset, d, height, n, &mut |i| geo.extent(ui, i, &mut state.heights));
                    true
                };
                // Then j / k step through the line's boxes before leaving it.
                let mut intercept = |cmd: VimCmd, count: Option<usize>, line: usize| -> bool {
                    let cur = line.min(n - 1);
                    if tall(state, cmd, count, cur) {
                        return true;
                    }
                    // Several presses in one frame (jj, gg j) move the line first.
                    state.repick(boxes, cur);
                    if !matches!(cmd, VimCmd::Down | VimCmd::Up) || count.is_some() || anchored {
                        return false;
                    }
                    match step_box(boxes, cur, state.pick, cmd == VimCmd::Down) {
                        Some(p) => {
                            state.pick = p;
                            box_moved = true;
                            true
                        }
                        None => false,
                    }
                };
                let acts = vim.feed(press, &km, focus, now, lines, view, &mut intercept);
                apply(acts, vim.line.min(n - 1), (n, height), state, &geo, boxes, ui, &mut out);
            }
            let acts = vim.tick(&km, now, lines, Viewport { top: state.top, rows: state.rows });
            apply(acts, vim.line.min(n - 1), (n, height), state, &geo, boxes, ui, &mut out);
            if vim.is_pending() {
                ui.ctx().request_repaint_after(km.timeout);
            }
        } else {
            vim.reset_keys();
        }

        // ---- wheel (pixels; egui already eases them). With a zero delta this
        // still settles a unit that shrank or a doc that got shorter.
        let (mut dy, mut dx) = (0.0, 0.0);
        if resp.hovered() || resp.contains_pointer() {
            dy = ui.input(|i| i.smooth_scroll_delta.y);
            dx = ui.input(|i| i.smooth_scroll_delta.x);
        }
        // Over a chat box the box scrolls first; the page takes what it can't.
        let mut page = -dy;
        let hover = ui.input(|i| i.pointer.hover_pos());
        if let Some(id) = hover.filter(|_| dy != 0.0).and_then(|p| state.chat_rects.iter().find(|(_, r)| r.contains(p)).map(|(id, _)| *id)) {
            if let Some(chat) = blocks.iter().filter_map(|b| b.chat.as_ref()).find(|c| c.id == id) {
                let (hs, _, max) = geo.chat_layout(ui.painter(), chat, &mut state.heights);
                let scroll = state.chats.entry(id).or_default();
                scroll.pin(&hs, max);
                page = scroll.scroll(page, max);
            }
        }
        (state.top, state.offset) = scroll_px(state.top, state.offset, page, height, n, &mut |i| geo.extent(ui, i, &mut state.heights));
        if dx.abs() > 4.0 {
            state.left = (state.left as isize - (dx / cw) as isize).max(0) as usize;
        }

        // ---- who leads: a moved (or lost) cursor pulls the view, a moved view
        // pulls the cursor onto its nearest fully visible row.
        if n > 0 {
            let cur = vim.line.min(n - 1);
            let view_moved = (state.top, state.offset) != before;
            let just_opened = editor.as_deref().filter(|ed| ed.needs_focus);
            let cursor_moved = state.last_line != Some(vim.line) || just_opened.is_some() || box_moved;
            let mut ext = |i| geo.extent(ui, i, &mut state.heights);
            let rows = rows_in_view(state.top, state.offset, height, n, &mut ext);
            if view_moved && !cursor_moved {
                let line = nearest_visible(&rows, cur, height);
                if line != vim.line {
                    vim.set_cursor(line, vim.col);
                }
                state.repick(boxes, vim.line);
            } else if just_opened.is_some_and(|ed| ed.suggest.is_some()) {
                // A field above the first row: the view goes to the very top, to show it.
                (state.top, state.offset) = (0, 0.0);
            } else if let Some(pos) = just_opened.filter(|ed| ed.follow_up).and_then(|ed| {
                // A follow-up field under a thread taller than the view: the
                // field's bottom goes to the bottom edge (the thread is cut, not the field).
                let i = ed.end.min(n - 1);
                let e = ext(i);
                let need = e.unit - e.lead;
                (need > height).then(|| anchor(i, height - need, &mut ext))
            }) {
                (state.top, state.offset) = pos;
            } else if cursor_moved || !rows.iter().any(|r| r.0 == cur) {
                let (idx, need) = match just_opened {
                    Some(ed) => {
                        let i = ed.end.min(n - 1);
                        let e = ext(i);
                        // A follow-up field is under the thread: show the thread too.
                        (i, if ed.follow_up { e.unit - e.lead } else { e.row + editor_h + EDITOR_GAP })
                    }
                    None => {
                        // The picked box shows too, as far as the view is tall.
                        let row = ext(cur).row;
                        state.repick(boxes, cur);
                        let need = state.picked(boxes, cur).map_or(row, |i| geo.box_bottom(ui, &boxes[i], &mut state.heights).min(height).max(row));
                        (cur, need)
                    }
                };
                let mut ext = |i| geo.extent(ui, i, &mut state.heights);
                (state.top, state.offset) = follow(state.top, state.offset, height, n, idx, need, &mut ext);
            }
            state.repick(boxes, vim.line);
        } else {
            (state.top, state.offset) = (0, 0.0);
        }

        let cursor_rendered = doc.lines.get(vim.line).is_some_and(|l| l.render.is_some());
        if cursor_rendered {
            // Rendered rows wrap; they never scroll sideways.
        } else if vim.col < state.left {
            state.left = vim.col;
        } else if vim.col >= state.left + visible_cols {
            state.left = vim.col + 1 - visible_cols;
        }

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, theme::BG);

        let visual = vim.anchor.map(|(al, ac, linewise)| {
            let (s, e) = if (al, ac) <= (vim.line, vim.col) { ((al, ac), (vim.line, vim.col)) } else { ((vim.line, vim.col), (al, ac)) };
            (s, e, linewise)
        });

        // The top unit starts `offset` above the view; the painter clips it.
        let mut y = rect.top() - state.offset;
        let mut row_hits: Vec<(Rect, usize)> = Vec::new();
        let mut editor_rect: Option<Rect> = None;
        // Each painted block's rect, by index (for the picked box's outline).
        let mut block_rects: Vec<(usize, Rect)> = Vec::new();

        // Each painted chat box, for next frame's wheel.
        let mut chat_rects: Vec<(u64, Rect)> = Vec::new();

        let draw_blocks = |after: Option<usize>, y: &mut f32, ui: &mut Ui, heights: &mut Heights, rects: &mut Vec<(usize, Rect)>, scrolls: &mut HashMap<u64, ChatScroll>, chat_rects: &mut Vec<(u64, Rect)>| {
            for (i, (b, &key)) in blocks.iter().zip(&card_keys).enumerate().filter(|(_, (b, _))| b.after == after) {
                if *y > rect.bottom() {
                    break;
                }
                let at = Pos2::new(rect.left() + gutter + 10.0, *y + BLOCK_TOP);
                if let Some(chat) = &b.chat {
                    let (hs, h, max) = geo.chat_layout(&painter, chat, heights);
                    let scroll = scrolls.entry(chat.id).or_default();
                    scroll.pin(&hs, max);
                    let painted = draw_chat(&painter, chat, &hs, scroll.offset, at, block_width, h, font_size, &mut geo.links.borrow_mut());
                    // As for a card: a rendered image replaces a turn's stand-in text.
                    for (t, (&was, &now)) in chat.turns.iter().zip(hs.iter().zip(&painted)) {
                        if (now - was).abs() > 0.5 {
                            heights.cards.insert(card_key(t, block_width), now);
                            ui.ctx().request_repaint();
                        }
                    }
                    let r = Rect::from_min_size(at, Vec2::new(block_width, h));
                    rects.push((i, r));
                    chat_rects.push((chat.id, r));
                    *y += h + BLOCK_GAP;
                    continue;
                }
                let h = card_height(&painter, b, key, block_width, font_size, heights);
                let painted = draw_card(&painter, true, b, at, block_width, font_size, h, &mut geo.links.borrow_mut());
                // Painting refreshes the height: the card's rendered image
                // replaces its stand-in text when WebKit has made it.
                if (painted - h).abs() > 0.5 {
                    heights.cards.insert(key, painted);
                    ui.ctx().request_repaint();
                }
                rects.push((i, Rect::from_min_size(at, Vec2::new(block_width, painted))));
                *y += h + BLOCK_GAP;
            }
        };

        if state.top == 0 {
            // A field above the first row comes first.
            if editor.as_deref().is_some_and(|ed| ed.suggest.is_some()) {
                editor_rect = Some(Rect::from_min_size(Pos2::new(rect.left() + gutter + 10.0, y + BLOCK_TOP), Vec2::new(block_width, editor_h)));
                y += editor_h + EDITOR_GAP;
            }
            draw_blocks(None, &mut y, ui, &mut state.heights, &mut block_rects, &mut state.chats, &mut chat_rects);
        }
        for idx in state.top..n {
            if y > rect.bottom() {
                break;
            }
            let line = &doc.lines[idx];
            let rendered = line.render.as_deref();
            let over = geo.over(idx);
            // Backgrounds go under the text, which a Markdown row draws while
            // it is laid out.
            let under = painter.add(Shape::Noop);
            let mut under_shapes: Vec<Shape> = Vec::new();
            // Layout first: a rendered row wraps, so it may be taller than a text row.
            let (galley, text_pos, row_height) = geo.layout_row(ui, idx, y, state.left, true);
            if rendered.is_some() {
                state.heights.rows.insert(idx, row_height);
            }
            // The Comments page's timeline: a rail through every card row, under the cards.
            if line.card.as_ref().is_some_and(|c| c.rail) {
                let x = text_pos.x + super::cards::RAIL_X;
                under_shapes.push(Shape::rect_filled(Rect::from_min_max(Pos2::new(x - 1.0, y), Pos2::new(x + 1.0, y + row_height)), CornerRadius::ZERO, theme::BORDER));
            }
            let row = Rect::from_min_size(Pos2::new(rect.left(), y), Vec2::new(rect.width(), row_height));
            row_hits.push((row, idx));
            let bg = match line.kind {
                LineKind::Added => Some(theme::ADDED_BG),
                LineKind::Removed => Some(theme::REMOVED_BG),
                LineKind::Normal => None,
            };
            if let Some(bg) = bg {
                under_shapes.push(Shape::rect_filled(row, CornerRadius::ZERO, bg));
                // A bar down the left edge marks the change, as on GitHub.
                let bar = if line.kind == LineKind::Added { theme::GREEN } else { theme::RED };
                under_shapes.push(Shape::rect_filled(Rect::from_min_size(row.min, Vec2::new(3.0, row_height)), CornerRadius::ZERO, bar.gamma_multiply(0.8)));
            }
            if line.fold.is_some() {
                under_shapes.push(Shape::rect_filled(row, CornerRadius::ZERO, theme::PANEL));
            }
            if idx == vim.line {
                under_shapes.push(Shape::rect_filled(row, CornerRadius::ZERO, Color32::from_rgba_unmultiplied(0x7a, 0xa2, 0xf7, 18)));
            }
            // Visual selection (whole rows on rendered rows).
            if let Some(((sl, sc), (el, ec), linewise)) = visual {
                if idx >= sl && idx <= el && rendered.is_some() {
                    let r = Rect::from_min_max(Pos2::new(text_pos.x - 4.0, y), Pos2::new(rect.right() - 10.0, y + row_height));
                    under_shapes.push(Shape::rect_filled(r, CornerRadius::ZERO, Color32::from_rgb(0x33, 0x46, 0x7c).gamma_multiply(0.8)));
                } else if idx >= sl && idx <= el {
                    let len = line.text.chars().count().max(1);
                    let (c0, c1) = if linewise {
                        (0, len)
                    } else {
                        (if idx == sl { sc } else { 0 }, if idx == el { ec + 1 } else { len })
                    };
                    let x0 = text_x + (c0.saturating_sub(state.left)) as f32 * cw;
                    let x1 = text_x + (c1.saturating_sub(state.left)) as f32 * cw;
                    under_shapes.push(Shape::rect_filled(
                        Rect::from_min_max(Pos2::new(x0, y), Pos2::new(x1.max(x0 + cw), y + row_h)),
                        CornerRadius::ZERO,
                        Color32::from_rgb(0x33, 0x46, 0x7c),
                    ));
                }
            }
            painter.set(under, Shape::Vec(under_shapes));
            // Gutter numbers.
            let num_color = if idx == vim.line { theme::TEXT } else { theme::DIM };
            let small = FontId::monospace(font_size - 1.0);
            // The current-file gutter; relative rows count doc rows, like vim motions.
            let number = if relative && idx != vim.line {
                Some(idx.abs_diff(vim.line))
            } else {
                line.new_no.or(if relative { line.old_no } else { None })
            };
            // Numbers and signs line up with the text's first row.
            let ty = text_pos.y;
            if two_gutters {
                if let Some(o) = line.old_no.filter(|_| line.kind != LineKind::Added) {
                    painter.text(Pos2::new(rect.left() + sign_w + one_gutter - 6.0, ty), egui::Align2::RIGHT_TOP, o, small.clone(), num_color);
                }
                if let Some(nn) = number {
                    painter.text(Pos2::new(rect.left() + gutter - 6.0, ty), egui::Align2::RIGHT_TOP, nn, small.clone(), num_color);
                }
                let marker = match line.kind {
                    LineKind::Added => "+",
                    LineKind::Removed => "-",
                    LineKind::Normal => "",
                };
                painter.text(Pos2::new(rect.left() + gutter + 1.0, ty), egui::Align2::LEFT_TOP, marker, small, if line.kind == LineKind::Added { theme::GREEN } else { theme::RED });
            } else if let Some(nn) = number {
                painter.text(Pos2::new(rect.left() + gutter - 6.0, ty), egui::Align2::RIGHT_TOP, nn, small, num_color);
            }
            if let Some((c, color)) = over.and_then(|o| o.sign) {
                painter.text(Pos2::new(rect.left() + 3.0, ty), egui::Align2::LEFT_TOP, c, FontId::monospace(font_size - 1.0), color);
            }
            // Text (a Markdown row drew its own).
            if let Some(g) = galley.as_ref() {
                painter.galley(text_pos, g.clone(), theme::TEXT);
            }
            let after_x = text_x + (line.text.chars().count().saturating_sub(state.left) + 2) as f32 * cw;
            if rendered.is_some() {
                // Columns of plugin decorations don't map onto a rendering.
            } else if let Some(suffix) = &line.suffix {
                painter.text(Pos2::new(after_x, y + 1.0), egui::Align2::LEFT_TOP, suffix, FontId::proportional(font_size - 0.5), theme::DIM);
            } else if let Some((text, color)) = over.and_then(|o| o.virt.as_ref()) {
                painter.text(Pos2::new(after_x, y + 1.0), egui::Align2::LEFT_TOP, text, FontId::proportional(font_size - 0.5), color.gamma_multiply(0.75));
            }
            // Cursor: a bar beside a rendered row, a block in a text row.
            if idx == vim.line && rendered.is_some() {
                let bar = Rect::from_min_size(Pos2::new(text_pos.x - 7.0, y + 3.0), Vec2::new(2.0, row_height - 6.0));
                painter.rect_filled(bar, CornerRadius::ZERO, if focused && !editor_focused { theme::TEXT.gamma_multiply(0.9) } else { theme::DIM });
            } else if idx == vim.line && vim.col >= state.left {
                let x = text_x + (vim.col - state.left) as f32 * cw;
                let r = Rect::from_min_size(Pos2::new(x, y + 1.0), Vec2::new(cw, ch));
                if focused && !editor_focused {
                    painter.rect_filled(r, CornerRadius::ZERO, theme::TEXT.gamma_multiply(0.8));
                    if let Some(c) = line.text.chars().nth(vim.col).filter(|c| !c.is_whitespace()) {
                        painter.text(r.min, egui::Align2::LEFT_TOP, c, font.clone(), theme::BG);
                    }
                } else {
                    painter.rect_stroke(r, CornerRadius::ZERO, Stroke::new(1.0, theme::DIM), egui::StrokeKind::Inside);
                }
            }
            y += row_height;
            // The comment field goes right under its line, above the line's
            // blocks (a long thread would push it out of view); a follow-up
            // field under them, like the next message of the thread.
            let field = editor.as_deref().filter(|ed| ed.end == idx && ed.suggest.is_none()).map(|ed| ed.follow_up);
            let mut place_field = |y: &mut f32| {
                editor_rect = Some(Rect::from_min_size(Pos2::new(rect.left() + gutter + 10.0, *y + BLOCK_TOP), Vec2::new(block_width, editor_h)));
                *y += editor_h + EDITOR_GAP;
            };
            if field == Some(false) {
                place_field(&mut y);
            }
            draw_blocks(Some(idx), &mut y, ui, &mut state.heights, &mut block_rects, &mut state.chats, &mut chat_rects);
            if field == Some(true) {
                place_field(&mut y);
            }
        }
        if n == 0 {
            painter.text(Pos2::new(text_x, rect.top() + 8.0), egui::Align2::LEFT_TOP, "(empty)", font.clone(), theme::DIM);
        }

        state.chat_rects = chat_rects;
        state.editor_in_view = editor_rect.is_some_and(|er| rect.contains_rect(er));

        // ---- the picked box: an outline, and its keys on a pill.
        if let Some(b) = state.picked(boxes, vim.line).filter(|_| focused && editor.is_none()).map(|i| &boxes[i]) {
            let r = match &b.at {
                BoxAt::Blocks(range) => block_rects.iter().filter(|(i, _)| range.contains(i)).map(|(_, r)| *r).reduce(|a, r| a.union(r)),
                // The entry card, as its row draws it (`layout_row`).
                BoxAt::Row => row_hits.iter().find(|(_, i)| *i == b.row).map(|(r, _)| Rect::from_min_max(Pos2::new(text_x + cw * 0.8 - 4.0, r.top() + 2.0), Pos2::new(rect.right() - 14.0, r.bottom() - 2.0))),
            };
            if let Some(r) = r {
                draw_box_focus(&painter, r, &b.hint, font_size);
            }
        }

        // ---- editor: it slides under the edges like a block. A focused field
        // scrolled out of view is still laid out (out of sight), since egui
        // drops the focus of a widget that skips a frame.
        if let Some(ed) = editor.as_deref_mut() {
            let er = editor_rect
                .filter(|er| er.intersects(rect))
                .or_else(|| editor_focused.then(|| Rect::from_min_size(Pos2::new(rect.left() + gutter + 10.0, rect.bottom() + 10.0), Vec2::new(block_width, editor_h))));
            if let Some(er) = er {
                painter.rect_filled(er.expand(3.0), 5.0, theme::PANEL);
                painter.rect_stroke(er.expand(3.0), 5.0, Stroke::new(1.0, theme::ACCENT), egui::StrokeKind::Outside);
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(er));
                child.set_clip_rect(rect.intersect(ui.clip_rect()));
                child.label(egui::RichText::new(&ed.label).font(FontId::monospace(font_size - 1.0)).color(theme::ACCENT));
                // Taken before the field sees it, which would add a new line
                // (⇧Enter is let through: a new line).
                let km = keybindings::current();
                let bound = |p: &keybindings::Press, c: FieldCmd| km.lookup(focus.input(), p) == Some(&Cmd::Field(c));
                if ed.ask && editor_focused && ui.input_mut(|i| !i.modifiers.shift && keybindings::presses(i).into_iter().find(|p| bound(p, FieldCmd::Submit)).is_some_and(|p| keybindings::take(i, &p, true))) {
                    out.submit_editor = true;
                }
                // The Comments page box's suggestions take their keys before the field does.
                let mut fill = None;
                let mut list = None;
                if let Some(sg) = ed.suggest.as_mut() {
                    sg.update(&ed.text);
                    let matches = Suggest::matches(suggestions, &ed.text);
                    if editor_focused {
                        let visible = sg.visible(suggestions, &ed.text, &matches);
                        let key_of = |p: &keybindings::Press| match km.lookup(focus.input(), p) {
                            Some(Cmd::Field(FieldCmd::Suggest)) => Some(suggest::Key::Toggle),
                            Some(Cmd::Field(FieldCmd::SuggestionUp)) => Some(suggest::Key::Up),
                            Some(Cmd::Field(FieldCmd::SuggestionDown)) => Some(suggest::Key::Down),
                            Some(Cmd::Field(FieldCmd::AcceptSuggestion | FieldCmd::Submit)) => Some(suggest::Key::Accept),
                            Some(Cmd::Field(FieldCmd::Cancel)) => Some(suggest::Key::Close),
                            _ => None,
                        };
                        let keys: Vec<suggest::Key> = ui.input_mut(|i| {
                            keybindings::presses(i)
                                .into_iter()
                                .filter_map(|p| key_of(&p).filter(|&k| Suggest::wants(k, visible)).filter(|_| keybindings::take(i, &p, true)))
                                .collect()
                        });
                        for k in keys {
                            fill = fill.or(sg.key(k, &matches));
                        }
                    }
                    if fill.is_none() && sg.visible(suggestions, &ed.text, &matches) {
                        list = Some(matches);
                    }
                }
                if let Some(i) = fill {
                    ed.text = suggestions[i].text.clone();
                }
                let te = egui::TextEdit::multiline(&mut ed.text)
                    .id(editor_id)
                    .hint_text(if ed.ask { "Ask about this code…" } else { "Write a comment…" })
                    .desired_rows(3)
                    .desired_width(er.width())
                    .font(FontId::monospace(font_size))
                    .background_color(theme::BG)
                    .text_color(theme::TEXT);
                let r = child.add(te);
                if let (Some(m), Some(sg)) = (&list, ed.suggest.as_mut()) {
                    if let Some(i) = sg.ui(ui.ctx(), editor_id.with("suggest"), er, rect, suggestions, m) {
                        ed.text = suggestions[i].text.clone();
                        fill = Some(i);
                        r.request_focus();
                    }
                }
                if let (Some(_), Some(sg)) = (fill, ed.suggest.as_mut()) {
                    sg.accepted(&ed.text);
                }
                // A filled-in or prefilled box puts the cursor after its text.
                if fill.is_some() || (ed.needs_focus && !ed.text.is_empty()) {
                    let mut st = egui::TextEdit::load_state(ui.ctx(), editor_id).unwrap_or_default();
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(ed.text.chars().count()))));
                    egui::TextEdit::store_state(ui.ctx(), editor_id, st);
                    ui.ctx().request_repaint();
                }
                // The field grows with its text: the rows below move down next frame.
                let h = child.min_rect().height();
                if state.editor_h != Some(h) {
                    state.editor_h = Some(h);
                    ui.ctx().request_repaint();
                }
                if ed.needs_focus {
                    r.request_focus();
                    ed.needs_focus = false;
                }
                if (r.has_focus() || r.lost_focus()) && ui.input(|i| keybindings::presses(i).iter().any(|p| bound(p, FieldCmd::Cancel))) {
                    out.cancel_editor = true;
                }
            }
        }

        // ---- mouse
        if resp.clicked_by(egui::PointerButton::Primary) {
            out.clicked = true;
            let link = resp.interact_pointer_pos().and_then(|pos| geo.links.borrow().iter().find(|(r, _)| r.contains(pos)).map(|(_, href)| href.clone()));
            if let Some(href) = link {
                // A link in rendered Markdown opens; the cursor stays.
                out.urls.push(href);
            } else if let Some(pos) = resp.interact_pointer_pos() {
                if let Some(&(_, idx)) = row_hits.iter().find(|(r, _)| r.contains(pos)) {
                    // A rendered row is clicked as a whole; text at the view's column grid.
                    let col = if doc.lines[idx].render.is_some() { 0 } else { (((pos.x - text_x) / cw).max(0.0) as usize) + state.left };
                    vim.set_cursor(idx, col.min(doc.lines[idx].text.chars().count().saturating_sub(1)));
                }
            }
        }
        state.last_line = Some(vim.line);
        ui.advance_cursor_after_rect(rect);
        out
    }
}

/// Moves the view `dy` pixels (down when positive) from `(top, offset)` and
/// returns the new `(top, offset)`, with `offset` inside the top unit. Stops at
/// the start, and at the end once the last row is at the top edge or its unit's
/// end at the bottom edge, whichever scrolls further.
fn scroll_px(top: usize, offset: f32, dy: f32, height: f32, n: usize, extent: &mut dyn FnMut(usize) -> Extent) -> (usize, f32) {
    if n == 0 {
        return (0, 0.0);
    }
    let (mut top, mut offset) = (top.min(n - 1), offset + dy);
    while offset < 0.0 {
        if top == 0 {
            offset = 0.0;
            break;
        }
        top -= 1;
        offset += extent(top).unit;
    }
    while top + 1 < n {
        let unit = extent(top).unit;
        if offset < unit {
            break;
        }
        offset -= unit;
        top += 1;
    }
    if top + 1 == n {
        let e = extent(top);
        offset = offset.min(e.lead.max(e.unit - height).max(0.0));
    }
    (top, offset)
}

/// The `(top, offset)` that puts the top of row `idx` `y` pixels below the
/// view's top edge (clamped: the view can't start above row 0).
fn anchor(idx: usize, y: f32, extent: &mut dyn FnMut(usize) -> Extent) -> (usize, f32) {
    // The unit starts above its row by the file-level blocks.
    let mut y = y - extent(idx).lead;
    let mut i = idx;
    while y > 0.0 && i > 0 {
        i -= 1;
        y -= extent(i).unit;
    }
    if y > 0.0 { (0, 0.0) } else { (i, -y) }
}

/// Scrolls the least needed to show `need` pixels from the top of row `idx`
/// inside a view `height` tall; a row taller than the view goes to the top.
/// Going up to row 0 also shows the file-level blocks above it, if they fit.
fn follow(top: usize, offset: f32, height: f32, n: usize, idx: usize, need: f32, extent: &mut dyn FnMut(usize) -> Extent) -> (usize, f32) {
    let rows = rows_in_view(top, offset, height, n, extent);
    let above = match rows.iter().find(|r| r.0 == idx) {
        Some(&(_, y, _)) if y >= 0.0 && y + need <= height => return (top, offset),
        Some(&(_, y, _)) => y < 0.0,
        None => rows.first().map_or(idx < top, |r| idx < r.0),
    };
    let y = if !above {
        (height - need).max(0.0)
    } else if idx == 0 {
        extent(0).lead.min((height - need).max(0.0))
    } else {
        0.0
    };
    anchor(idx, y, extent)
}

/// The rows whose unit (row, comment field, blocks) has some pixel on screen,
/// top to bottom: `(idx, row top, row height)`, with y measured from the
/// view's top edge (negative above it).
fn rows_in_view(top: usize, offset: f32, height: f32, n: usize, extent: &mut dyn FnMut(usize) -> Extent) -> Vec<(usize, f32, f32)> {
    let mut out = Vec::new();
    let mut y = -offset;
    for idx in top..n {
        if y >= height {
            break;
        }
        let e = extent(idx);
        if y + e.unit > 0.0 {
            out.push((idx, y + e.lead, e.row));
        }
        y += e.unit;
    }
    out
}

/// Where the cursor goes when the view moved under it: `cur` if its row is
/// fully on screen, else the nearest row that is; with none (a row or comment
/// taller than the view), `cur` if its unit shows, else the top row.
fn nearest_visible(rows: &[(usize, f32, f32)], cur: usize, height: f32) -> usize {
    let full: Vec<usize> = rows.iter().filter(|(_, y, h)| *y >= 0.0 && y + h <= height).map(|r| r.0).collect();
    match (full.first(), full.last()) {
        (Some(&first), _) if cur < first => first,
        (_, Some(&last)) if cur > last => last,
        (Some(_), _) => cur,
        _ if rows.iter().any(|r| r.0 == cur) => cur,
        _ => rows.first().map_or(cur, |r| r.0),
    }
}

/// The text of a fold row.
fn fold_label(f: &Fold) -> String {
    format!("⋯  {} unchanged lines  ·  zo shows them", f.last + 1 - f.first)
}

/// Layout for one line from its spans, starting at char column `left`.
fn line_job(line: &super::doc::DocLine, left: usize, font: &FontId, over: Option<&LineOverlay>) -> LayoutJob {
    let mut job = LayoutJob::default();
    let text = &line.text;
    let start = text.char_indices().nth(left).map(|(b, _)| b).unwrap_or(text.len());
    let base = if line.kind == LineKind::Removed && line.spans.is_empty() { theme::TEXT.gamma_multiply(0.8) } else { theme::TEXT };
    // Segment boundaries from every span edge; each segment takes the last
    // covering color (plugin spans after syntax spans) and any underline.
    let empty = Vec::new();
    let (ospans, ounder) = over.map(|o| (&o.spans, &o.underlines)).unwrap_or((&empty, &empty));
    let mut cuts: Vec<usize> = vec![start, text.len()];
    for (r, _) in line.spans.iter().chain(ospans).chain(ounder) {
        cuts.push(r.start.clamp(start, text.len()));
        cuts.push(r.end.clamp(start, text.len()));
    }
    cuts.sort_unstable();
    cuts.dedup();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a >= b || !text.is_char_boundary(a) || !text.is_char_boundary(b) {
            continue;
        }
        let covers = |r: &std::ops::Range<usize>| r.start <= a && r.end >= b;
        let color = ospans.iter().rev().find(|(r, _)| covers(r)).or_else(|| line.spans.iter().rev().find(|(r, _)| covers(r))).map(|(_, c)| *c).unwrap_or(base);
        let underline = ounder.iter().rev().find(|(r, _)| covers(r)).map(|(_, c)| Stroke::new(1.5, *c)).unwrap_or(Stroke::NONE);
        job.append(&text[a..b], 0.0, TextFormat { font_id: font.clone(), color, underline, ..Default::default() });
    }
    job
}

/// Card `b`'s height at `width` (`key`: its `card_key`): measured
/// invisibly once, then from `heights`.
fn card_height(painter: &egui::Painter, b: &Block, key: u64, width: f32, font_size: f32, heights: &mut Heights) -> f32 {
    if let Some(h) = heights.cards.get(&key) {
        return *h;
    }
    let h = draw_card(painter, false, b, painter.clip_rect().min, width, font_size, 0.0, &mut Vec::new());
    heights.cards.insert(key, h);
    h
}

/// What a card's height depends on: its text, its kind and the width
/// (`dim` only fades it).
fn card_key(b: &Block, width: f32) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&b.title, &b.body, &b.repo, b.question, width.to_bits(), &b.card).hash(&mut h);
    for r in &b.replies {
        (&r.title, &r.body).hash(&mut h);
    }
    h.finish()
}

/// Card `b` at `at`, `height` tall, painted with `painter` when `paint`
/// (else only laid out); returns its laid-out height and adds its links.
/// Comments carry a small colored title (who, which lines, state), a
/// question is the heading of its answer; the body and each reply under its
/// header are one page, rendered as GitHub renders it.
#[allow(clippy::too_many_arguments)]
fn draw_card(painter: &egui::Painter, paint: bool, b: &Block, at: Pos2, width: f32, font_size: f32, height: f32, links: &mut Vec<(Rect, String)>) -> f32 {
    // A thread card brings its own frame.
    if let Some(card) = &b.card {
        let parts: Vec<web::Part> = card.iter().map(|p| web::Part { before: &p.before, markdown: &p.markdown, after: &p.after }).collect();
        let look = web::Look { size: font_size, dim: false };
        return web::show(painter, paint, &parts, b.repo.as_deref(), &look, at, width, links);
    }
    let inner = width - CARD_PAD_X * 2.0;
    let (left, right) = (at.x + CARD_PAD_X, at.x + width - CARD_PAD_X);
    if paint {
        // Faded cards (thinking, resolved) still sit a step above the background.
        let r = Rect::from_min_size(at, Vec2::new(width, height));
        painter.rect_filled(r, 5.0, if b.dim { theme::HOVER } else { theme::SELECTED });
        painter.rect_filled(Rect::from_min_size(r.min, Vec2::new(3.0, height)), 2.0, b.color);
    }
    let hint = b.question.then(|| painter.layout_no_wrap("Esc closes".into(), theme::ui_font(font_size - 2.0), theme::SUBTLE));
    let hint_w = hint.as_ref().map_or(0.0, |h| h.size().x + CARD_PAD_X);
    let (title_font, title_color) = if b.question { (theme::ui_font_semibold(font_size), theme::TEXT) } else { (theme::ui_font(font_size - 1.5), b.color) };
    let title = painter.layout(b.title.clone(), title_font, title_color, inner - hint_w);
    let mut y = at.y + CARD_PAD_Y + title.size().y;
    if paint {
        let first_row = title.rows.first().map_or(0.0, |row| row.height());
        if let Some(hint) = hint {
            let hy = at.y + CARD_PAD_Y + (first_row - hint.size().y) / 2.0;
            painter.galley(Pos2::new(right - hint.size().x, hy), hint, theme::SUBTLE);
        }
        painter.galley(Pos2::new(left, at.y + CARD_PAD_Y), title, theme::TEXT);
    }
    if b.question {
        y += PART_GAP;
        if paint {
            painter.hline(left..=right, y, Stroke::new(1.0, theme::FAINT));
        }
        y += 1.0 + PART_GAP;
    } else {
        y += 4.0;
    }
    let headers: Vec<String> = b.replies.iter().map(|r| web::reply_header(&r.title)).collect();
    let mut parts = Vec::new();
    if !b.body.trim().is_empty() {
        parts.push(web::Part::text(&b.body));
    }
    parts.extend(b.replies.iter().zip(&headers).map(|(r, h)| web::Part { before: h, markdown: &r.body, after: "" }));
    if !parts.is_empty() {
        let look = web::Look { size: font_size, dim: b.dim };
        y += web::show(painter, paint, &parts, b.repo.as_deref(), &look, Pos2::new(left, y), inner, links);
    }
    y + CARD_PAD_Y - at.y
}

/// Chat card `chat` at `at`, `width` × `height`: its turns stacked as question
/// cards (`draw_card`), `offset` px scrolled, clipped to the box; a thin
/// scrollbar at the right edge when they overflow. Links are clipped to the box.
/// Returns each turn's height: as painted for turns in the box, `hs[i]` for the rest.
#[allow(clippy::too_many_arguments)]
fn draw_chat(painter: &egui::Painter, chat: &Chat, hs: &[f32], offset: f32, at: Pos2, width: f32, height: f32, font_size: f32, links: &mut Vec<(Rect, String)>) -> Vec<f32> {
    let boxed = Rect::from_min_size(at, Vec2::new(width, height));
    let clipped = painter.with_clip_rect(boxed.intersect(painter.clip_rect()));
    let mut y = at.y - offset;
    let mut painted = Vec::with_capacity(hs.len());
    for (turn, &h) in chat.turns.iter().zip(hs) {
        if y < boxed.bottom() && y + h > boxed.top() {
            let mut turn_links = Vec::new();
            painted.push(draw_card(&clipped, true, turn, Pos2::new(at.x, y), width, font_size, h, &mut turn_links));
            links.extend(turn_links.into_iter().filter(|(r, _)| r.intersects(boxed)).map(|(r, href)| (r.intersect(boxed), href)));
        } else {
            painted.push(h);
        }
        y += h + BLOCK_GAP;
    }
    let content = hs.iter().sum::<f32>() + BLOCK_GAP * hs.len().saturating_sub(1) as f32;
    if content > height + 0.5 {
        let len = (height * height / content).max(12.0);
        let top = boxed.top() + offset / (content - height) * (height - len);
        painter.rect_filled(Rect::from_min_size(Pos2::new(boxed.right() - 5.0, top), Vec2::new(3.0, len)), 1.5, theme::FAINT);
    }
    painted
}

/// The picked box's outline (`r` grown by 3 px) and `hint` on a pill on its
/// bottom edge, at the right. The pill sits half in the gap under the box, so
/// the box's layout and height don't change.
fn draw_box_focus(painter: &egui::Painter, r: Rect, hint: &str, font_size: f32) {
    let r = r.expand(3.0);
    painter.rect_stroke(r, 6.0, Stroke::new(1.5, theme::ACCENT), egui::StrokeKind::Outside);
    if hint.is_empty() {
        return;
    }
    let galley = painter.layout_no_wrap(hint.to_string(), theme::ui_font(font_size - 2.0), theme::MUTED);
    let size = galley.size() + Vec2::new(12.0, 4.0);
    let pill = Rect::from_min_size(Pos2::new(r.right() - 12.0 - size.x, r.bottom() - size.y / 2.0), size);
    painter.rect_filled(pill, 4.0, theme::PANEL);
    painter.rect_stroke(pill, 4.0, Stroke::new(1.0, theme::ACCENT), egui::StrokeKind::Inside);
    painter.galley(pill.min + Vec2::new(6.0, 2.0), galley, theme::MUTED);
}

/// What the vim actions of one press do to the view; the rest go to the owner.
#[allow(clippy::too_many_arguments)]
fn apply(acts: Vec<VimAction>, cur: usize, (n, height): (usize, f32), state: &mut ViewState, geo: &Geometry, boxes: &[BoxSpan], ui: &mut Ui, out: &mut Output) {
    for a in acts {
        match a {
            // Keys scroll by whole rows.
            VimAction::ScrollBy(d) => state.scroll_to((state.top as isize + d).clamp(0, n as isize - 1) as usize),
            VimAction::Center | VimAction::Top | VimAction::Bottom => {
                let mut ext = |i| geo.extent(ui, i, &mut state.heights);
                let row = ext(cur).row;
                let y = match a {
                    VimAction::Center => (height - row) / 2.0,
                    VimAction::Top => 0.0,
                    _ => height - row,
                };
                (state.top, state.offset) = anchor(cur, y.max(0.0), &mut ext);
            }
            // J / K: half the picked chat box per step; nothing passes to the page.
            VimAction::ScrollBox(d) => {
                state.repick(boxes, cur);
                let Some(i) = state.picked(boxes, cur) else { continue };
                let BoxAt::Blocks(r) = &boxes[i].at else { continue };
                let Some(chat) = geo.blocks.get(r.start).and_then(|b| b.chat.as_ref()) else { continue };
                let (hs, h, max) = geo.chat_layout(ui.painter(), chat, &mut state.heights);
                let scroll = state.chats.entry(chat.id).or_default();
                scroll.pin(&hs, max);
                scroll.scroll(d as f32 * h / 2.0, max);
            }
            VimAction::Plugin(p) => out.plugin_commands.push(p),
            other => out.actions.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ten 20 px rows; row 3 carries a 300 px comment, row 0 a 50 px
    /// file-level block above it.
    fn ext(i: usize) -> Extent {
        let lead = if i == 0 { 50.0 } else { 0.0 };
        let below = if i == 3 { 300.0 } else { 0.0 };
        Extent { lead, row: 20.0, unit: lead + 20.0 + below }
    }

    const N: usize = 10;
    const H: f32 = 200.0;

    #[test]
    fn scroll_px_moves_through_a_tall_comment_pixel_by_pixel() {
        // Row 3's unit starts at 50 + 3 * 20 = 110 px.
        let mut at = (0, 0.0);
        for _ in 0..200 {
            at = scroll_px(at.0, at.1, 1.0, H, N, &mut ext);
        }
        assert_eq!(at, (3, 90.0), "200 px down is 90 px into row 3's comment");
        at = scroll_px(at.0, at.1, 1.0, H, N, &mut ext);
        assert_eq!(at, (3, 91.0));
    }

    #[test]
    fn scroll_px_crosses_units_both_ways_and_stops_at_both_ends() {
        assert_eq!(scroll_px(3, 10.0, 320.0, H, N, &mut ext), (4, 10.0));
        assert_eq!(scroll_px(4, 10.0, -320.0, H, N, &mut ext), (3, 10.0));
        assert_eq!(scroll_px(2, 0.0, -1000.0, H, N, &mut ext), (0, 0.0));
        // The end: the last row reaches the top edge, no further.
        assert_eq!(scroll_px(0, 0.0, 10_000.0, H, N, &mut ext), (N - 1, 0.0));
        // A doc that shrank under the view.
        assert_eq!(scroll_px(40, 5.0, 0.0, H, N, &mut ext), (N - 1, 0.0));
        assert_eq!(scroll_px(4, 5.0, 0.0, H, 0, &mut ext), (0, 0.0));
    }

    #[test]
    fn scroll_px_reaches_the_end_of_a_tall_comment_on_the_last_row() {
        let mut tall_last = |i: usize| Extent { lead: 0.0, row: 20.0, unit: if i == 1 { 520.0 } else { 20.0 } };
        // Its unit's end may reach the bottom edge: 520 - 200.
        assert_eq!(scroll_px(0, 0.0, 10_000.0, H, 2, &mut tall_last), (1, 320.0));
    }

    #[test]
    fn anchor_puts_a_tall_units_end_at_the_bottom() {
        // Row 3's unit is 320 px in a 200 px view: its end at the bottom edge.
        assert_eq!(anchor(3, H - 320.0, &mut ext), (3, 120.0));
    }

    #[test]
    fn chat_box_is_the_newest_turn_capped() {
        assert_eq!(chat_box(&[300.0, 120.0], 200.0), (120.0, 300.0 + BLOCK_GAP));
        assert_eq!(chat_box(&[900.0], 200.0), (200.0, 700.0));
        assert_eq!(chat_box(&[60.0], 200.0), (60.0, 0.0));
    }

    #[test]
    fn a_new_turn_puts_the_newest_question_on_top() {
        let mut s = ChatScroll::default();
        let one = [300.0];
        s.pin(&one, chat_box(&one, 200.0).1);
        assert_eq!(s.offset, 0.0);
        let two = [300.0, 120.0];
        s.pin(&two, chat_box(&two, 200.0).1);
        assert_eq!(s.offset, 300.0 + BLOCK_GAP);
        // A long newest answer: its question on top, the rest below.
        let mut s = ChatScroll::default();
        let long = [300.0, 400.0];
        let max = chat_box(&long, 200.0).1;
        s.pin(&long, max);
        assert_eq!(s.offset, 300.0 + BLOCK_GAP);
        s.scroll(1000.0, max);
        assert_eq!(s.offset, 300.0 + BLOCK_GAP + 200.0);
        // Laid out again with the same turns, it stays where it was scrolled.
        s.pin(&long, max);
        assert_eq!(s.offset, max);
    }

    #[test]
    fn scroll_passes_the_rest_on_at_the_edge() {
        let mut s = ChatScroll::default();
        assert_eq!(s.scroll(50.0, 30.0), 20.0);
        assert_eq!(s.offset, 30.0);
        assert_eq!(s.scroll(-100.0, 30.0), -70.0);
        assert_eq!(s.offset, 0.0);
    }

    #[test]
    fn anchor_counts_file_level_blocks_and_clamps_at_the_start() {
        // Row 0's row is 50 px into its unit.
        assert_eq!(anchor(0, 0.0, &mut ext), (0, 50.0));
        assert_eq!(anchor(0, 80.0, &mut ext), (0, 0.0));
        // Row 4 at 100 px: row 3's unit (320) is cut 220 px.
        assert_eq!(anchor(4, 100.0, &mut ext), (3, 220.0));
        assert_eq!(anchor(4, 0.0, &mut ext), (4, 0.0));
    }

    #[test]
    fn follow_scrolls_just_enough_and_leaves_a_visible_row_alone() {
        // Row 2 is on screen at the start.
        assert_eq!(follow(0, 0.0, H, N, 2, 20.0, &mut ext), (0, 0.0));
        // Row 4 is below row 3's comment: it ends up at the bottom edge.
        assert_eq!(follow(0, 0.0, H, N, 4, 20.0, &mut ext), (3, 140.0));
        // Back up to row 1 from below: it goes to the top edge.
        assert_eq!(follow(5, 0.0, H, N, 1, 20.0, &mut ext), (1, 0.0));
        // Up to row 0: the file-level blocks above it show too.
        assert_eq!(follow(5, 0.0, H, N, 0, 20.0, &mut ext), (0, 0.0));
        // A row cut by the top edge comes fully into view.
        assert_eq!(follow(4, 5.0, H, N, 4, 20.0, &mut ext), (4, 0.0));
    }

    #[test]
    fn rows_in_view_includes_rows_cut_by_either_edge() {
        // 200 px into row 3's unit: its row is above the edge, its comment on screen.
        let rows = rows_in_view(3, 200.0, H, N, &mut ext);
        assert_eq!(rows.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>(), vec![(3, -200.0), (4, 120.0), (5, 140.0), (6, 160.0), (7, 180.0)]);
        // 10 px into row 1: rows 1 (cut) and 2 show, then row 3 and part of its comment.
        let rows = rows_in_view(1, 10.0, H, N, &mut ext);
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(rows[0].1, -10.0);
    }

    #[test]
    fn nearest_visible_prefers_fully_shown_rows() {
        let rows = rows_in_view(1, 10.0, H, N, &mut ext);
        assert_eq!(nearest_visible(&rows, 1, H), 2, "row 1 is cut by the top edge");
        assert_eq!(nearest_visible(&rows, 2, H), 2);
        assert_eq!(nearest_visible(&rows, 8, H), 3);
        // Only row 3's comment on screen: the cursor stays on row 3, or goes there.
        let rows = rows_in_view(3, 100.0, H, N, &mut ext);
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), vec![3]);
        assert_eq!(nearest_visible(&rows, 3, H), 3);
        assert_eq!(nearest_visible(&rows, 7, H), 3);
        assert_eq!(nearest_visible(&rows, 1, H), 3);
    }

    #[test]
    fn j_and_k_walk_a_lines_boxes() {
        let span = |row| BoxSpan { row, at: BoxAt::Row, hint: String::new() };
        // Row 3 owns two boxes, row 5 one.
        let boxes = [span(3), span(3), span(5)];
        assert_eq!((step_box(&boxes, 3, 0, true), step_box(&boxes, 3, 1, true)), (Some(1), None), "j: the next box, then off the line");
        assert_eq!((step_box(&boxes, 3, 1, false), step_box(&boxes, 3, 0, false)), (Some(0), None), "k: the box before, then off the line");
        assert_eq!((step_box(&boxes, 5, 0, true), step_box(&boxes, 4, 0, false)), (None, None));

        let mut st = ViewState::default();
        assert_eq!(st.picked(&boxes, 3), None, "nothing picked before the cursor is there");
        st.repick(&boxes, 2);
        st.repick(&boxes, 3);
        assert_eq!(st.picked(&boxes, 3), Some(0), "down onto a line: its first box");
        st.repick(&boxes, 4);
        assert_eq!(st.picked(&boxes, 4), None, "a line without boxes");
        st.repick(&boxes, 3);
        assert_eq!(st.picked(&boxes, 3), Some(1), "up from the line below: its last box");
        st.repick(&boxes, 5);
        assert_eq!(st.picked(&boxes, 5), Some(2));
    }
}
