//! The PR's pages: the file list's Description and Comments rows above the
//! changed files. The Description page is the description, rendered; the
//! Comments page is one rendered row per entry the plugins set
//! (`kitchen.conversation.set`: the PR thread's comments and review
//! summaries), newest first. It opens on the newest entry, at the top, and
//! keeps the cursor on its entry as entries arrive; long entries are
//! clipped until expanded (Enter, zo / zc, zR / zM). ⌘M on either page
//! (⌘⇧M from any page of the PR, `kitchen.conversation.compose` from a
//! plugin) opens a comment box under the newest entry, with the plugins'
//! suggestions below it.

use std::collections::HashSet;
use std::sync::Arc;

use super::Viewer;
use super::code_view::Editor;
use super::doc::Doc;
use super::suggest::Suggest;
use crate::plugins::conversation::{Conversation, Entry, PrView};
use crate::plugins::decor::RenderRow;

/// An entry with more source lines than this starts clipped.
const LONG_LINES: usize = 30;

/// Where the page's cursor goes when it is built again.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) enum Spot {
    /// The newest entry, the top row (and with it, entries that arrive later).
    #[default]
    Newest,
    Entry(String),
}

/// One row of the Comments page: its entry's id (`None`: the "no comments"
/// row) and whether it is long enough to clip.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PageRow {
    pub id: Option<String>,
    pub long: bool,
}

/// Whether `e` starts clipped: many lines, or a `<details>` block (a
/// snapshot can't open one, so expanding it opens them).
fn long(e: &Entry) -> bool {
    e.body.lines().count() > LONG_LINES || e.body.contains("<details")
}

/// `e` as Markdown: its title in bold over its body; expanded, with its
/// `<details>` blocks open.
fn markdown(e: &Entry, expanded: bool) -> String {
    let body = if expanded { e.body.replace("<details>", "<details open>") } else { e.body.clone() };
    format!("**{}**\n\n{}", e.title, body.trim_end())
}

/// What the Comments page shows when the thread is empty (or not read yet).
const NO_COMMENTS: &str = "_No comments yet._";

/// `md` as one rendered row: the Description page.
pub(super) fn description_doc(md: &str) -> Doc {
    let md = md.trim_end();
    let rows = [RenderRow { line: 1, end_line: Some(md.lines().count().max(1)), markdown: md.to_string() }];
    Doc::rendered(&Doc::plain(md, None), &rows)
}

/// The Comments page for `conv` (its entries oldest first, as plugins set
/// them): one rendered row per entry, newest first, long ones clipped
/// unless `expanded`; one "no comments" row without entries.
pub(super) fn page(conv: Option<&Conversation>, expanded: &HashSet<String>) -> (Doc, Vec<PageRow>) {
    let entries = conv.map(|c| c.entries.as_slice()).unwrap_or_default();
    let mut parts: Vec<(String, PageRow)> = entries.iter().rev().map(|e| (markdown(e, expanded.contains(&e.id)), PageRow { id: Some(e.id.clone()), long: long(e) })).collect();
    if parts.is_empty() {
        parts.push((NO_COMMENTS.to_string(), PageRow { id: None, long: false }));
    }
    // One source text; each part covers its own lines of it.
    let mut text = String::new();
    let mut rows = Vec::new();
    let mut line = 1;
    for (i, (md, _)) in parts.iter().enumerate() {
        let n = md.lines().count().max(1);
        if i > 0 {
            text.push('\n');
        }
        text.push_str(md);
        rows.push(RenderRow { line, end_line: Some(line + n - 1), markdown: md.clone() });
        line += n;
    }
    let mut doc = Doc::rendered(&Doc::plain(&text, None), &rows);
    for (l, (_, r)) in doc.lines.iter_mut().zip(&parts) {
        l.clip = r.long && !r.id.as_ref().is_some_and(|id| expanded.contains(id));
    }
    (doc, parts.into_iter().map(|(_, r)| r).collect())
}

impl Viewer {
    /// What the plugins set for this viewer's PR view.
    pub(super) fn conversation(&self) -> Option<Arc<Conversation>> {
        self.engine.plugins()?.conversation.get(&self.pr_view())
    }

    fn pr_view(&self) -> PrView {
        PrView { host: self.host.label().to_string(), worktree: self.worktree.clone() }
    }

    /// The PR view one of whose pages (description, comments) this viewer
    /// shows, if it does: its thread is read while either is on screen.
    pub fn conversation_view(&self) -> Option<PrView> {
        (self.describing && self.described_entry().is_some()).then(|| self.pr_view())
    }

    /// Where the cursor is on the page, to come back to.
    fn spot_here(&self) -> Spot {
        match self.conv_rows.get(self.vim.line) {
            Some(PageRow { id: Some(id), .. }) if self.vim.line > 0 => Spot::Entry(id.clone()),
            _ => Spot::Newest,
        }
    }

    /// Leaving the page: remember where it was.
    pub(super) fn leave_conversation(&mut self) {
        if self.conv_doc {
            self.conv_spot = self.spot_here();
            self.conv_doc = false;
        }
    }

    /// Build the PR page's doc, unless it shows what it was built from. The
    /// Comments page waits while its box is open (the box hangs under the
    /// top row); its cursor stays on its entry, or on the newest.
    pub(super) fn rebuild_conversation(&mut self) {
        let entry = self.described_entry();
        let md = entry.as_ref().and_then(|(menu, i)| menu[*i].0.description.clone());
        if self.pr_page == 0 {
            let key = ("\0description".to_string(), false, false, true);
            if self.doc_key.as_ref() == Some(&key) && self.description_shown == md {
                return;
            }
            self.doc_key = Some(key);
            self.doc_rev += 1;
            self.doc_shown = None;
            self.render_shown = None;
            self.doc = md.as_deref().map(description_doc).unwrap_or_default();
            self.description_shown = md;
            return;
        }
        let conv = self.conversation();
        let key = ("\0comments".to_string(), false, false, true);
        let same = self.doc_key.as_ref() == Some(&key) && self.description_shown == md && super::opt_ptr_eq(&conv, &self.conversation_shown);
        if same || (self.conv_doc && self.editor.is_some()) {
            return;
        }
        let spot = if self.conv_doc { self.spot_here() } else { std::mem::take(&mut self.conv_spot) };
        self.doc_key = Some(key);
        self.doc_rev += 1;
        self.doc_shown = None;
        self.render_shown = None;
        self.description_shown = md.clone();
        self.conversation_shown = conv.clone();
        if md.is_none() {
            self.doc = Doc::default();
            self.conv_rows.clear();
            self.conv_doc = false;
            return;
        }
        (self.doc, self.conv_rows) = page(conv.as_deref(), &self.expanded);
        self.conv_doc = true;
        let row = match &spot {
            Spot::Newest => 0,
            Spot::Entry(id) => self.conv_rows.iter().position(|r| r.id.as_ref() == Some(id)).unwrap_or(0),
        };
        self.vim.set_cursor(row, 0);
        if let Some(text) = self.compose.take() {
            self.open_pr_box(text);
        }
    }

    /// Show (`Some(true)`), clip (`Some(false)`) or toggle (`None`) the long
    /// entry on row `row`; false when it isn't one.
    pub(super) fn expand_entry(&mut self, row: usize, open: Option<bool>) -> bool {
        let Some(PageRow { id: Some(id), long: true }) = self.conv_rows.get(row).cloned() else { return false };
        if self.editor.is_some() {
            self.status = Some(("close the comment box first".into(), false));
            return true;
        }
        let open = open.unwrap_or(!self.expanded.contains(&id));
        if open { self.expanded.insert(id) } else { self.expanded.remove(&id) };
        self.doc_key = None;
        true
    }

    /// zR / zM on the page: every long entry shown, or clipped again.
    pub(super) fn expand_all(&mut self, open: bool) {
        if self.editor.is_some() {
            self.status = Some(("close the comment box first".into(), false));
            return;
        }
        for r in self.conv_rows.iter().filter(|r| r.long) {
            let Some(id) = r.id.clone() else { continue };
            if open { self.expanded.insert(id) } else { self.expanded.remove(&id) };
        }
        self.doc_key = None;
    }

    /// ⌘⇧M (`text` empty) or `kitchen.conversation.compose`: the PR's
    /// Comments page with its comment box open, filled with `text`.
    pub(super) fn comment_on_pr(&mut self, text: String) {
        if self.described_entry().is_none() {
            self.status = Some(("the viewer isn't showing a PR (paste a PR link into ⌘⇧P)".into(), false));
            return;
        }
        if self.describing && self.pr_page == 1 && self.conv_doc {
            self.open_pr_box(text);
            return;
        }
        self.leave_conversation();
        self.conv_spot = Spot::Newest;
        self.compose = Some(text);
        self.describe(1, true);
    }

    /// The comment box under the page's newest entry, filled with `text`;
    /// ⌘Enter posts it to the PR's thread.
    pub(super) fn open_pr_box(&mut self, text: String) {
        let who = self.engine.plugins().map(|p| p.listeners("comment")).unwrap_or_default();
        if who.is_empty() {
            self.status = Some(("no plugin takes comments (the github plugin does)".into(), false));
            return;
        }
        if self.doc.lines.is_empty() {
            return;
        }
        self.vim.set_cursor(0, 0);
        self.vim.anchor = None;
        self.reply_to = None;
        self.list_focus = false;
        let pr = self.shown_entry_label().map(|l| l.split(" · ").next().unwrap_or(&l).to_string()).unwrap_or_else(|| "the PR".into());
        let label = super::plugin_glue::comment_label(&format!("Comment on {pr}"), &who.join(", "));
        self.editor = Some(Editor { start: 0, end: 0, text, label, needs_focus: true, ask: false, follow_up: false, suggest: Some(Suggest::default()) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, body: &str) -> Entry {
        Entry { id: id.into(), title: format!("@{id}"), body: body.into() }
    }

    #[test]
    fn one_row_for_each_entry() {
        let long_body = (0..40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let conv = Conversation {
            entries: vec![entry("a", "lgtm"), entry("b", &long_body), entry("c", "<details><summary>Show Output</summary>\n\nplan\n</details>")],
            ..Default::default()
        };
        let (doc, rows) = page(Some(&conv), &HashSet::new());
        let md: Vec<&str> = doc.lines.iter().map(|l| l.render.as_ref().unwrap().markdown.as_str()).collect();
        assert_eq!(md.len(), 3, "one row per entry");
        assert_eq!(md[2], "**@a**\n\nlgtm");
        assert_eq!(rows.iter().map(|r| r.id.as_deref()).collect::<Vec<_>>(), [Some("c"), Some("b"), Some("a")], "newest first");
        assert_eq!(doc.lines.iter().map(|l| l.clip).collect::<Vec<_>>(), [true, true, false], "long and <details> entries clip");
        assert!(md[0].contains("<details>"));

        let expanded: HashSet<String> = ["b".to_string(), "c".to_string()].into();
        let (doc, _) = page(Some(&conv), &expanded);
        assert!(doc.lines.iter().all(|l| !l.clip), "expanded entries show in full");
        assert!(doc.lines[0].render.as_ref().unwrap().markdown.contains("<details open>"), "and their <details> open");
    }

    /// ⌘⇧K from the first file shows the Comments page, ⌘⇧K again the
    /// Description page. The Comments page opens on the newest entry, at the
    /// top; Enter /
    /// zc show and clip a long one; an entry that arrives keeps the cursor on
    /// its entry; ⌘M opens the box under the newest entry and ⌘Enter hands
    /// the plugins a `conversation` comment; ⌘⇧M from a file opens the
    /// page with the box, and a plugin's compose fills it.
    #[test]
    fn the_page_scrolls_expands_and_takes_comments() {
        use crate::panels::PanelCmd;
        use crate::plugins::conversation::Conversation;
        use crate::test_util::{Harness, TestRepo};
        use super::super::vim::VimAction;

        let plugins = std::env::temp_dir().join(format!("kt-plugins-{}", kitchen_core::util::new_id()));
        let plug = plugins.join("thread");
        std::fs::create_dir_all(&plug).unwrap();
        std::fs::write(plug.join("plugin.toml"), "name = \"thread\"\napi = 18\n").unwrap();
        std::fs::write(
            plug.join("init.lua"),
            r#"kitchen.on("comment", function(ev)
  if ev.conversation then
    kitchen.conversation.set(ev.file, { entries = { { id = "mine", title = "@me", body = ev.text } } })
  end
end)"#,
        )
        .unwrap();
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        h.repo.sh("echo 2 > a && git commit -qam change");
        let engine = &h.engine;
        engine.set_plugins(crate::plugins::PluginHost::start(engine, vec![plugins.clone()]));
        let set: crate::engine::ViewSet = serde_json::from_value(serde_json::json!({ "tab": "t", "entries": [
            { "section": "main ← a", "label": "#8 b", "view": { "base": "origin/main" }, "description": "# b\n\nwhy" },
        ] }))
        .unwrap();
        engine.set_views(set).unwrap();
        let store = &engine.plugins().unwrap().conversation;
        let long = (0..40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let entries = |ids: &[&str]| Conversation {
            entries: ids.iter().map(|id| Entry { id: id.to_string(), title: format!("@{id}"), body: if *id == "b" { long.clone() } else { "hi".into() } }).collect(),
            ..Default::default()
        };

        let mut v = h.viewer();
        let view = v.pr_view();
        store.set("test", view.clone(), entries(&["a", "b"]));
        h.settle(&mut v, &|v| v.current.as_deref() == Some("a") && v.bases.contains_key("a") && !engine.plugins().unwrap().listeners("comment").is_empty());
        v.command(PanelCmd::PrevFile);
        h.settle(&mut v, &|v| v.conv_doc);
        assert_eq!(v.conversation_view(), Some(view.clone()));
        assert_eq!((v.pr_page, v.doc.lines.len(), v.vim.line), (1, 2, 0), "the Comments page, the cursor on the newest, at the top");
        assert_eq!(v.conv_rows[0].id.as_deref(), Some("b"));
        assert!(v.doc.lines[0].clip, "the long entry is clipped");

        // ⌘⇧K: the Description page, just the description; ⌘⇧J: back on the newest comment.
        v.command(PanelCmd::PrevFile);
        h.frame(&mut v);
        assert_eq!((v.pr_page, v.conv_doc, v.doc.lines.len()), (0, false, 1));
        assert_eq!(v.doc.lines[0].render.as_ref().unwrap().markdown, "# b\n\nwhy");
        assert_eq!(v.conversation_view(), Some(view.clone()), "the thread is read here too");
        v.command(PanelCmd::NextFile);
        h.frame(&mut v);
        assert_eq!((v.pr_page, v.vim.line), (1, 0));

        v.handle_actions(vec![VimAction::Enter]);
        h.frame(&mut v);
        assert!(!v.doc.lines[0].clip, "Enter shows it all");
        v.handle_actions(vec![VimAction::CloseFold]);
        h.frame(&mut v);
        assert!(v.doc.lines[0].clip, "zc clips it again");

        // An entry arrives while the cursor is on "a": it stays there.
        v.vim.set_cursor(1, 0);
        store.set("test", view.clone(), entries(&["a", "b", "c"]));
        h.frame(&mut v);
        assert_eq!((v.doc.lines.len(), v.vim.line), (3, 2));
        assert_eq!(v.conv_rows[0].id.as_deref(), Some("c"), "the new one on top");

        // ⌘M: the box under the newest entry; ⌘Enter posts to the thread.
        v.command(PanelCmd::Comment);
        let ed = v.editor.as_ref().unwrap();
        assert_eq!((ed.end, ed.suggest.is_some()), (0, true));
        assert_eq!(v.vim.line, 0);
        h.frame(&mut v);
        h.text(&mut v, "atlantis plan");
        v.command(PanelCmd::Submit);
        h.frame(&mut v);
        assert!(v.editor.is_none(), "submitted");
        h.settle(&mut v, &|v| v.conv_rows.iter().any(|r| r.id.as_deref() == Some("mine")));
        assert_eq!(v.conv_rows[0].id.as_deref(), Some("mine"));
        assert_eq!(v.vim.line, 0, "from the newest, the cursor follows to the new one");
        assert!(v.doc.lines[0].render.as_ref().unwrap().markdown.ends_with("atlantis plan"));

        // ⌘⇧M from a file, with text (a plugin's compose): the page, the box filled in.
        v.command(PanelCmd::NextFile);
        h.settle(&mut v, &|v| v.current.as_deref() == Some("a"));
        assert!(!v.describing && !v.conv_doc);
        v.command(PanelCmd::CommentOnPr { text: Some("atlantis apply ".into()) });
        h.settle(&mut v, &|v| v.editor.is_some());
        assert!(v.describing && v.pr_page == 1);
        assert_eq!(v.editor.as_ref().unwrap().text, "atlantis apply ");
        assert_eq!(v.vim.line, 0);
        let _ = std::fs::remove_dir_all(&plugins);
    }

    #[test]
    fn an_empty_thread_has_one_row_saying_so() {
        for conv in [None, Some(Conversation::default())] {
            let (doc, rows) = page(conv.as_ref(), &HashSet::new());
            assert_eq!((doc.lines.len(), rows[0].id.clone()), (1, None));
            assert_eq!(doc.lines[0].render.as_ref().unwrap().markdown, NO_COMMENTS);
        }
    }
}
