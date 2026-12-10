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
use std::time::SystemTime;

use super::Viewer;
use super::cards::{self, Card, CardLink, Open};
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
    /// The entry's page on GitHub, which yy copies.
    pub url: Option<String>,
}

/// Whether `e` starts clipped: many lines, or a `<details>` block (a
/// snapshot can't open one, so expanding it opens them).
fn long(e: &Entry) -> bool {
    e.body.lines().count() > LONG_LINES || e.body.contains("<details")
}

/// `e` as Markdown: its body (with a card, the header is the card's; else
/// its title in bold over it); expanded, with its `<details>` blocks open.
fn markdown(e: &Entry, expanded: bool) -> String {
    let body = if expanded { e.body.replace("<details>", "<details open>") } else { e.body.clone() };
    match e.post.author {
        Some(_) => body.trim_end().to_string(),
        None => format!("**{}**\n\n{}", e.title, body.trim_end()),
    }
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
/// them): one rendered row per entry, newest first, each in its card (long
/// ones clipped unless `expanded`, the picker as `open` says); one "no
/// comments" row without entries.
pub(super) fn page(conv: Option<&Conversation>, expanded: &HashSet<String>, open: Open, now: SystemTime) -> (Doc, Vec<PageRow>) {
    let entries = conv.map(|c| c.entries.as_slice()).unwrap_or_default();
    let mut parts: Vec<(String, PageRow, Option<Arc<Card>>)> = entries
        .iter()
        .rev()
        .map(|e| {
            let (shown, long) = (expanded.contains(&e.id), long(e));
            let card = e.post.author.as_ref().map(|_| Arc::new(cards::entry(e, long && !shown, open, now)));
            (markdown(e, shown), PageRow { id: Some(e.id.clone()), long, url: e.post.url.clone() }, card)
        })
        .collect();
    if parts.is_empty() {
        parts.push((NO_COMMENTS.to_string(), PageRow { id: None, long: false, url: None }, None));
    }
    // One source text; each part covers its own lines of it.
    let mut text = String::new();
    let mut rows = Vec::new();
    let mut line = 1;
    for (i, (md, _, _)) in parts.iter().enumerate() {
        let n = md.lines().count().max(1);
        if i > 0 {
            text.push('\n');
        }
        text.push_str(md);
        rows.push(RenderRow { line, end_line: Some(line + n - 1), markdown: md.clone() });
        line += n;
    }
    let mut doc = Doc::rendered(&Doc::plain(&text, None), &rows);
    for (l, (_, _, card)) in doc.lines.iter_mut().zip(&parts) {
        l.card = card.clone();
    }
    (doc, parts.into_iter().map(|(_, r, _)| r).collect())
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

    /// Build the PR page's doc, unless it shows what it was built from. On
    /// the Comments page the cursor stays on its entry, or on the newest;
    /// entries that arrive while its box is open show under the box.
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
        // Cards change as pictures land and minutes pass (relative times).
        let now = SystemTime::now();
        let stamp = cards::stamp(now);
        let same = self.doc_key.as_ref() == Some(&key) && self.description_shown == md && super::opt_ptr_eq(&conv, &self.conversation_shown) && self.cards_stamp == stamp;
        // A box under a row waits (its row would move); the page's own box sits atop it.
        if same || (self.conv_doc && self.editor.as_ref().is_some_and(|e| !e.top)) {
            return;
        }
        self.cards_stamp = stamp;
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
        let choices = self.engine.plugins().map(|p| p.conversation.choices()).unwrap_or_default();
        let open = Open { picker: self.react_picker.as_deref(), choices: &choices };
        (self.doc, self.conv_rows) = page(conv.as_deref(), &self.expanded, open, now);
        self.conv_doc = true;
        let row = match &spot {
            Spot::Newest => 0,
            Spot::Entry(id) => self.conv_rows.iter().position(|r| r.id.as_ref() == Some(id)).unwrap_or(0),
        };
        if self.editor.is_none() {
            self.vim.set_cursor(row, 0);
        }
        if let Some(text) = self.compose.take() {
            self.open_pr_box(text);
        }
    }

    /// The file a card event is about, as plugins get it: `{ host, worktree,
    /// path, abs }`, or on the PR's pages the view's `{ host, worktree }`.
    pub(super) fn event_file(&self) -> serde_json::Value {
        match (self.describing, self.current.as_deref()) {
            (true, _) | (_, None) => serde_json::json!({ "host": self.host.label(), "worktree": self.worktree }),
            (false, Some(path)) => {
                let k = self.file_key(path);
                serde_json::json!({ "host": k.host, "worktree": k.worktree, "path": k.path, "abs": k.abs() })
            }
        }
    }

    /// A link clicked in a comment card: the smiley opens (or closes) its
    /// post's reaction picker; a pill or a picker choice hands `react` to
    /// the plugins (on the Comments page with `conversation = true`, on a
    /// file's thread with the file) and closes the picker; a collapsed
    /// thread's header shows or hides the thread.
    pub(super) fn card_link(&mut self, link: CardLink) {
        match link {
            CardLink::Picker(target) => {
                self.react_picker = if self.react_picker.as_deref() == Some(target.as_str()) { None } else { Some(target) };
            }
            CardLink::React { target, key, add } => {
                self.react_picker = None;
                let ev = serde_json::json!({
                    "target": target, "key": key, "add": add, "file": self.event_file(), "conversation": self.describing,
                    "tab": crate::plugins::command_context(&self.engine, &self.tab_id, None),
                });
                let sent = self.engine.plugins().is_some_and(|p| p.emit("react", ev));
                self.status = Some(if sent { ((if add { "reacting…" } else { "removing your reaction…" }).into(), false) } else { ("no plugin takes reactions".into(), true) });
            }
            // A collapsed thread's header shows or hides it.
            CardLink::Thread(id) => {
                if !self.expanded_threads.remove(&id) {
                    self.expanded_threads.insert(id);
                }
            }
        }
        // Cards draw the picker: build them again.
        self.doc_key = None;
        self.comments.key = None;
    }

    /// Show (`Some(true)`), clip (`Some(false)`) or toggle (`None`) the long
    /// entry on row `row`; false when it isn't one.
    pub(super) fn expand_entry(&mut self, row: usize, open: Option<bool>) -> bool {
        let Some(PageRow { id: Some(id), long: true, .. }) = self.conv_rows.get(row).cloned() else { return false };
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

    /// The comment box atop the page, above its newest entry, filled with
    /// `text`; ⌘Enter posts it to the PR's thread.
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
        self.editor = Some(Editor { start: 0, end: 0, text, label, needs_focus: true, ask: false, follow_up: false, suggest: Some(Suggest::default()), top: true });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, body: &str) -> Entry {
        let author = crate::plugins::decor::Author { name: id.into(), ..Default::default() };
        Entry { id: id.into(), title: format!("@{id}"), body: body.into(), post: crate::plugins::decor::Post { author: Some(author), ..Default::default() }, review: None }
    }

    /// Whether row `l` is a card with its body cut off.
    fn clipped(l: &super::super::doc::DocLine) -> bool {
        l.card.as_ref().is_some_and(|c| c.before.contains("kc-clip"))
    }

    #[test]
    fn one_row_for_each_entry() {
        let long_body = (0..40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let conv = Conversation {
            entries: vec![entry("a", "lgtm"), entry("b", &long_body), entry("c", "<details><summary>Show Output</summary>\n\nplan\n</details>")],
            ..Default::default()
        };
        let (doc, rows) = page(Some(&conv), &HashSet::new(), Open::default(), SystemTime::now());
        let md: Vec<&str> = doc.lines.iter().map(|l| l.render.as_ref().unwrap().markdown.as_str()).collect();
        assert_eq!(md.len(), 3, "one row per entry");
        assert_eq!(md[2], "lgtm", "the body: the card has the header");
        assert!(doc.lines.iter().all(|l| l.card.as_ref().is_some_and(|c| c.rail)), "every entry in a card on the timeline");
        assert_eq!(rows.iter().map(|r| r.id.as_deref()).collect::<Vec<_>>(), [Some("c"), Some("b"), Some("a")], "newest first");
        assert_eq!(doc.lines.iter().map(clipped).collect::<Vec<_>>(), [true, true, false], "long and <details> entries clip");
        assert!(md[0].contains("<details>"));

        let expanded: HashSet<String> = ["b".to_string(), "c".to_string()].into();
        let (doc, _) = page(Some(&conv), &expanded, Open::default(), SystemTime::now());
        assert!(!doc.lines.iter().any(clipped), "expanded entries show in full");
        assert!(doc.lines[0].render.as_ref().unwrap().markdown.contains("<details open>"), "and their <details> open");
    }

    /// ⌥K from the first file shows the Comments page, ⌥K again the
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
            entries: ids.iter().map(|id| entry(id, if *id == "b" { &long } else { "hi" })).collect(),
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
        assert!(clipped(&v.doc.lines[0]), "the long entry is clipped");

        // ⌥K: the Description page, just the description; ⌥J: back on the newest comment.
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
        assert!(!clipped(&v.doc.lines[0]), "Enter shows it all");
        v.handle_actions(vec![VimAction::CloseFold]);
        h.frame(&mut v);
        assert!(clipped(&v.doc.lines[0]), "zc clips it again");

        // An entry arrives while the cursor is on "a": it stays there.
        v.vim.set_cursor(1, 0);
        store.set("test", view.clone(), entries(&["a", "b", "c"]));
        h.frame(&mut v);
        assert_eq!((v.doc.lines.len(), v.vim.line), (3, 2));
        assert_eq!(v.conv_rows[0].id.as_deref(), Some("c"), "the new one on top");

        // ⌘M: the box under the newest entry; ⌘Enter posts to the thread.
        v.command(PanelCmd::Comment);
        let ed = v.editor.as_ref().unwrap();
        assert_eq!((ed.end, ed.suggest.is_some(), ed.top), (0, true, true), "atop the page, above the newest entry");
        assert_eq!(v.vim.line, 0);
        h.frame(&mut v);
        // Entries that arrive while the box is open show under it.
        store.set("test", view.clone(), entries(&["a", "b", "c", "d"]));
        h.frame(&mut v);
        assert_eq!((v.doc.lines.len(), v.conv_rows[0].id.as_deref(), v.editor.is_some()), (4, Some("d"), true));
        h.text(&mut v, "atlantis plan");
        v.command(PanelCmd::Submit);
        h.frame(&mut v);
        assert!(v.editor.is_none(), "submitted");
        h.settle(&mut v, &|v| v.conv_rows.iter().any(|r| r.id.as_deref() == Some("mine")));
        assert_eq!(v.conv_rows[0].id.as_deref(), Some("mine"));
        assert_eq!(v.vim.line, 0, "from the newest, the cursor follows to the new one");
        assert!(v.doc.lines[0].render.as_ref().unwrap().markdown.ends_with("atlantis plan"), "a plain entry (no author): its title and body");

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

    /// A card's smiley opens its post's picker (drawn on its card); a pick
    /// hands `react` to the plugins, from the Comments page with
    /// `conversation = true` and from a file's thread with the file. A
    /// collapsed thread's header, or Enter / zc on its row, shows or hides it.
    #[test]
    fn card_clicks_open_the_picker_and_react() {
        use crate::panels::PanelCmd;
        use crate::plugins::conversation::Choice;
        use crate::plugins::decor::{Author, Comment, FileKey, Post};
        use crate::test_util::{Harness, TestRepo};
        use super::super::vim::VimAction;

        let plugins = std::env::temp_dir().join(format!("kt-plugins-{}", kitchen_core::util::new_id()));
        let plug = plugins.join("react");
        std::fs::create_dir_all(&plug).unwrap();
        std::fs::write(plug.join("plugin.toml"), "name = \"react\"\napi = 19\n").unwrap();
        let out = plugins.join("events.txt");
        std::fs::write(
            plug.join("init.lua"),
            format!(
                r#"kitchen.reactions({{ {{ emoji = "👍", key = "THUMBS_UP" }}, {{ emoji = "👀", key = "EYES" }} }})
kitchen.on("react", function(ev)
  local f = io.open({out:?}, "a"); f:write(ev.target .. " " .. ev.key .. " " .. tostring(ev.add) .. " " .. tostring(ev.conversation) .. " " .. tostring(ev.file.path) .. "\n"); f:close()
end)"#
            ),
        )
        .unwrap();
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        h.repo.sh("echo 2 > a && git commit -qam change");
        let engine = &h.engine;
        engine.set_plugins(crate::plugins::PluginHost::start(engine, vec![plugins.clone()]));
        let set: crate::engine::ViewSet = serde_json::from_value(serde_json::json!({ "tab": "t", "entries": [
            { "section": "main ← a", "label": "#8 b", "view": { "base": "origin/main" }, "description": "# b" },
        ] }))
        .unwrap();
        engine.set_views(set).unwrap();
        let host = engine.plugins().unwrap().clone();
        let mut v = h.viewer();
        let mut e = entry("c1", "lgtm");
        e.post.react = Some("IC_1".into());
        host.conversation.set("test", v.pr_view(), Conversation { entries: vec![e], ..Default::default() });
        h.settle(&mut v, &|v| v.current.as_deref() == Some("a") && v.bases.contains_key("a") && !host.conversation.choices().is_empty());
        assert_eq!(*host.conversation.choices(), vec![Choice { emoji: "👍".into(), key: "THUMBS_UP".into() }, Choice { emoji: "👀".into(), key: "EYES".into() }]);
        let events = || std::fs::read_to_string(&out).unwrap_or_default();

        // The Comments page: the smiley opens the picker on that card, a pick reacts.
        v.command(PanelCmd::PrevFile);
        h.settle(&mut v, &|v| v.conv_doc);
        let card = |v: &Viewer| v.doc.lines[0].card.clone().unwrap();
        assert!(card(&v).before.contains("kitchen:pick/IC_1") && !card(&v).after.contains("kc-picker"));
        v.card_link(CardLink::Picker("IC_1".into()));
        h.frame(&mut v);
        assert!(card(&v).after.contains("kitchen:react/add/EYES/IC_1"), "the picker on its card: {}", card(&v).after);
        v.card_link(cards::link("kitchen:react/add/EYES/IC_1").unwrap());
        h.settle(&mut v, &|_| events().lines().count() == 1);
        assert_eq!(events(), "IC_1 EYES true true nil\n");
        h.frame(&mut v);
        assert!(!card(&v).after.contains("kc-picker"), "a pick closes it");

        // A file's thread with a card: a pill toggles yours, with the file.
        v.command(PanelCmd::NextFile);
        h.settle(&mut v, &|v| v.current.as_deref() == Some("a") && !v.describing);
        let k = FileKey { host: "local".into(), worktree: v.worktree.clone(), path: "a".into() };
        let post = Post { author: Some(Author { name: "al".into(), ..Default::default() }), react: Some("RC_1".into()), ..Default::default() };
        let comment = Comment { id: Some("1".into()), line: Some(1), side: Default::default(), title: "@al".into(), body: "hm".into(), dim: false, replies: vec![], repo: None, post, heading: Some("Comment on line +1".into()), tags: vec![], collapsed: false, resolved: None };
        host.decor.set_comments(&k, "test", vec![comment.clone()]);
        h.frame(&mut v);
        let blocks = v.comment_blocks();
        let thread = blocks[0].0.card.clone().expect("a thread card");
        assert!(thread[0].before.contains("Comment on line +1") && thread[0].before.contains("kitchen:pick/RC_1"));
        v.card_link(CardLink::React { target: "RC_1".into(), key: "THUMBS_UP".into(), add: false });
        h.settle(&mut v, &|_| events().lines().count() == 2);
        assert_eq!(events().lines().nth(1), Some("RC_1 THUMBS_UP false false a"));

        // Collapsed threads: under line 1 (2) and above the first line (3).
        let on_line = Comment { id: Some("2".into()), collapsed: true, ..comment.clone() };
        let on_file = Comment { id: Some("3".into()), line: None, collapsed: true, ..comment };
        host.decor.set_comments(&k, "test", vec![on_line, on_file]);
        h.frame(&mut v);
        let card = |v: &Viewer, i: usize| v.comment_blocks()[i].0.card.clone().expect("a thread card");
        let shut = |v: &Viewer, i: usize| card(v, i)[0].before.contains("kc-collapsed");
        assert!(card(&v, 0)[0].before.contains("kitchen:thread/2") && card(&v, 1)[0].before.contains("kitchen:thread/3"));
        assert!(shut(&v, 0) && shut(&v, 1), "they start collapsed");
        v.card_link(cards::link("kitchen:thread/2").unwrap());
        h.frame(&mut v);
        assert!(!shut(&v, 0) && shut(&v, 1), "a click on its header shows it");
        v.card_link(CardLink::Thread("2".into()));
        h.frame(&mut v);
        assert!(shut(&v, 0), "another click hides it");
        // Enter on row 0 shows the thread above the first line; zc hides it.
        let row = v.comment_blocks()[0].0.after.expect("line 1 has a row");
        assert_eq!(v.comment_blocks()[1].0.after, None);
        v.vim.set_cursor(0, 0);
        v.handle_actions(vec![VimAction::Enter]);
        h.frame(&mut v);
        assert!(!shut(&v, 1) && (row == 0) != shut(&v, 0), "{row}");
        v.handle_actions(vec![VimAction::CloseFold]);
        h.frame(&mut v);
        assert!(shut(&v, 0) && shut(&v, 1));
        assert!(!v.toggle_threads_at(v.doc.lines.len() + 1, None), "no collapsed thread on that row");
        v.editor = Some(Editor { start: 0, end: 0, text: String::new(), label: String::new(), needs_focus: false, ask: false, follow_up: false, suggest: None, top: false });
        assert!(!v.toggle_threads_at(0, None), "not while the comment field is open");
        let _ = std::fs::remove_dir_all(&plugins);
    }

    /// ⌘⇧M before the thread has loaded: the box opens atop the page and
    /// stays open when the entries arrive under it.
    #[test]
    fn the_box_stays_open_while_the_thread_loads() {
        use crate::panels::PanelCmd;
        use crate::test_util::{Harness, TestRepo};
        let plugins = std::env::temp_dir().join(format!("kt-plugins-{}", kitchen_core::util::new_id()));
        let plug = plugins.join("thread");
        std::fs::create_dir_all(&plug).unwrap();
        std::fs::write(plug.join("plugin.toml"), "name = \"thread\"\napi = 19\n").unwrap();
        std::fs::write(plug.join("init.lua"), "kitchen.on(\"comment\", function() end)").unwrap();
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        h.repo.sh("echo 2 > a && git commit -qam change");
        let engine = &h.engine;
        engine.set_plugins(crate::plugins::PluginHost::start(engine, vec![plugins.clone()]));
        let set: crate::engine::ViewSet = serde_json::from_value(serde_json::json!({ "tab": "t", "entries": [
            { "section": "main ← a", "label": "#8 b", "view": { "base": "origin/main" }, "description": "# b" },
        ] }))
        .unwrap();
        engine.set_views(set).unwrap();
        let mut v = h.viewer();
        h.settle(&mut v, &|v| v.current.as_deref() == Some("a") && v.bases.contains_key("a") && !engine.plugins().unwrap().listeners("comment").is_empty());
        v.command(PanelCmd::CommentOnPr { text: None });
        h.settle(&mut v, &|v| v.editor.is_some());
        for _ in 0..3 {
            h.frame(&mut v);
        }
        let store = &engine.plugins().unwrap().conversation;
        store.set("test", v.pr_view(), Conversation { entries: vec![entry("a", "hi"), entry("b", "yo")], ..Default::default() });
        for _ in 0..5 {
            h.frame(&mut v);
        }
        assert_eq!(v.doc.lines.len(), 2, "the entries arrived");
        assert!(v.editor.as_ref().is_some_and(|e| e.top), "and the box is still open atop them");
        assert_eq!((v.view.top, v.view.offset), (0, 0.0), "and in view, above the newest");

        // ⌘⇧M again over a tall newest entry: the view goes to the top, so the box shows.
        let long = (0..200).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n\n");
        v.editor = None;
        store.set("test", v.pr_view(), Conversation { entries: vec![entry("a", "hi"), entry("z", &long)], ..Default::default() });
        h.frame(&mut v);
        v.command(PanelCmd::CommentOnPr { text: None });
        for _ in 0..3 {
            h.frame(&mut v);
        }
        assert_eq!((v.view.top, v.view.offset), (0, 0.0), "the box atop a tall entry is in view");
        let _ = std::fs::remove_dir_all(&plugins);
    }

    /// yy on a Comments-page entry copies its link; the entry's pill says so.
    #[test]
    fn yy_copies_an_entrys_link() {
        use crate::panels::PanelCmd;
        use crate::test_util::{Harness, TestRepo};

        let h = Harness::new(TestRepo::new("echo 1 > a"));
        h.repo.sh("echo 2 > a && git commit -qam change");
        let engine = &h.engine;
        engine.set_plugins(crate::plugins::PluginHost::start(engine, vec![]));
        let set: crate::engine::ViewSet = serde_json::from_value(serde_json::json!({ "tab": "t", "entries": [
            { "section": "main ← a", "label": "#8 b", "view": { "base": "origin/main" }, "description": "# b" },
        ] }))
        .unwrap();
        engine.set_views(set).unwrap();
        let mut v = h.viewer();
        let mut linked = entry("a", "hi");
        linked.post.url = Some("https://gh/IC_1".into());
        let conv = Conversation { entries: vec![linked, entry("b", "no link")], ..Default::default() };
        engine.plugins().unwrap().conversation.set("test", v.pr_view(), conv);
        h.settle(&mut v, &|v| v.current.as_deref() == Some("a") && v.bases.contains_key("a"));
        v.command(PanelCmd::PrevFile);
        h.settle(&mut v, &|v| v.conv_doc && v.doc.lines.len() == 2);
        assert_eq!(v.conv_rows.iter().map(|r| r.url.as_deref()).collect::<Vec<_>>(), [None, Some("https://gh/IC_1")], "newest first");
        let hints: Vec<String> = v.boxes().0.into_iter().map(|b| b.hint).collect();
        assert_eq!(hints, ["", "yy copy link"]);
        h.text(&mut v, "yy");
        assert_eq!(v.status, None, "the newest has no link: nothing to copy");
        h.text(&mut v, "j");
        h.text(&mut v, "yy");
        assert_eq!(v.status.as_ref().map(|s| s.0.as_str()), Some("copied https://gh/IC_1"));
    }

    #[test]
    fn an_empty_thread_has_one_row_saying_so() {
        for conv in [None, Some(Conversation::default())] {
            let (doc, rows) = page(conv.as_ref(), &HashSet::new(), Open::default(), SystemTime::now());
            assert_eq!((doc.lines.len(), rows[0].id.clone()), (1, None));
            assert_eq!(doc.lines[0].render.as_ref().unwrap().markdown, NO_COMMENTS);
        }
    }
}
