//! The box the cursor line has picked (see `code_view::BoxSpan`): a review
//! thread, a ⌘⇧A ask, or a Comments-page entry. x resolves a thread or
//! closes an ask, u unresolves a thread, and yy copies the link of a
//! thread's first comment or of an entry. A key with nothing to do on the
//! box does nothing.

use super::Viewer;
use super::code_view::{BoxAt, BoxSpan};
use super::plugin_glue::ThreadRef;
use super::vim::VimAction;
use crate::ask_thread;

/// What a box is. A Comments-page entry is a `Thread` with only a `url`.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum BoxTarget {
    Thread(ThreadRef),
    Ask(u64),
}

impl Viewer {
    /// The boxes of what the main area shows, in the order they are drawn,
    /// and what each one is. The Comments page has one per entry row; a
    /// file, one per comment block, then one per ask thread (its blocks are
    /// `self.comments.blocks`, then `ask_blocks()`).
    pub(super) fn boxes(&self) -> (Vec<BoxSpan>, Vec<BoxTarget>) {
        if self.describing {
            if self.pr_page != 1 {
                return (Vec::new(), Vec::new());
            }
            return self
                .conv_rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.id.is_some())
                .map(|(i, r)| {
                    let span = BoxSpan { row: i, at: BoxAt::Row, hint: thread_hint(None, r.url.is_some()) };
                    (span, BoxTarget::Thread(ThreadRef { url: r.url.clone(), ..Default::default() }))
                })
                .unzip();
        }
        let mut out: Vec<(BoxSpan, BoxTarget)> = self
            .comments
            .blocks
            .iter()
            .zip(&self.comments.refs)
            .enumerate()
            .map(|(i, (b, r))| {
                let span = BoxSpan { row: b.after.unwrap_or(0), at: BoxAt::Blocks(i..i + 1), hint: thread_hint(r.resolved, r.url.is_some()) };
                (span, BoxTarget::Thread(r.clone()))
            })
            .collect();
        // Boxes above the first line come before row 0's own, as drawn.
        out.sort_by_key(|(s, _)| (s.row, matches!(&s.at, BoxAt::Blocks(r) if self.comments.blocks[r.start].after.is_some())));
        let asks = self.ask_rows();
        let ids = asks.iter().map(|(t, _)| BoxTarget::Ask(t.id));
        out.extend(ask_thread::boxes(self.comments.blocks.len(), &asks).into_iter().zip(ids));
        out.into_iter().unzip()
    }

    /// x / u / yy on the picked box. This runs after the frame's keys: with
    /// `xj` in one frame it acts on the line the cursor ends on.
    pub(super) fn box_action(&mut self, action: VimAction) {
        let (spans, mut targets) = self.boxes();
        let Some(i) = self.view.picked(&spans, self.vim.line) else { return };
        match (action, targets.swap_remove(i)) {
            (VimAction::CloseBox, BoxTarget::Ask(id)) => ask_thread::close(&mut self.asks, &[id], |a| &mut a.thread),
            (VimAction::CloseBox, BoxTarget::Thread(ThreadRef { id: Some(id), resolved: Some(false), .. })) => self.send_resolve(id, true),
            (VimAction::UnresolveBox, BoxTarget::Thread(ThreadRef { id: Some(id), resolved: Some(true), .. })) => self.send_resolve(id, false),
            (VimAction::CopyBoxLink, BoxTarget::Thread(ThreadRef { url: Some(url), .. })) => {
                self.engine.ctx.copy_text(url.clone());
                self.status = Some((format!("copied {url}"), false));
            }
            _ => {}
        }
    }

    /// Hand `resolve` to the plugins: `{ id, resolve, file, tab }`, as
    /// `card_link` hands `react`.
    fn send_resolve(&mut self, id: String, resolve: bool) {
        let ev = serde_json::json!({
            "id": id, "resolve": resolve, "file": self.event_file(),
            "tab": crate::plugins::command_context(&self.engine, &self.tab_id, None),
        });
        let sent = self.engine.plugins().is_some_and(|p| p.emit("resolve", ev));
        self.status = Some(if sent { ((if resolve { "resolving…" } else { "unresolving…" }).into(), false) } else { ("no plugin resolves comments".into(), true) });
    }
}

/// A thread's or an entry's pill: the keys that do something on it.
fn thread_hint(resolved: Option<bool>, link: bool) -> String {
    use super::vim::VimCmd;
    use crate::keybindings::{Place, hint_line};
    let mut keys = Vec::new();
    match resolved {
        Some(false) => keys.push((Place::Vim, VimCmd::CloseBox.into(), "resolve")),
        Some(true) => keys.push((Place::Vim, VimCmd::UnresolveBox.into(), "unresolve")),
        None => {}
    }
    if link {
        keys.push((Place::Vim, VimCmd::CopyBoxLink.into(), "copy link"));
    }
    hint_line(&keys)
}
