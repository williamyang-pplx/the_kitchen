//! ⌥S: the PR menu. Its rows are what plugins gave the tab
//! (`kitchen.views`: the PRs its agent listed, one section per stack), then
//! the tab's own worktree. Picking a row hands its view to the window
//! (`PanelCtx::view`), which shows it from its viewer cache or checks it out.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::picker::{Picker, RowIcon};
use super::{PickerKind, Viewer};
use crate::engine::{Check, FileComments, Label, MenuRow, Reviewer, Shown, View, ViewAt};

/// How long the menu says "loading PRs…" while it waits for a plugin.
const ASK_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a viewer on screen asks for its tab's PR menu again, so the
/// file list's reviewers, checks and merge-queue row keep up with GitHub.
/// Each ask is one GraphQL query (1–2 points of the 5,000 an hour that every
/// gh call as William shares, the agents' on the devboxes too), so it is
/// often only while the viewer shows a PR and the kitchen has focus.
const MENU_REFRESH_PR: Duration = Duration::from_secs(15);
const MENU_REFRESH: Duration = Duration::from_secs(120);

/// The menu's picker items, section headers, each row's PR state and view,
/// and the row on screen.
struct Rows {
    items: Vec<(String, String)>,
    sections: Vec<(usize, String)>,
    icons: Vec<Option<RowIcon>>,
    views: Vec<(View, Shown)>,
    current: Option<usize>,
}

impl Viewer {
    /// (worktree, diff base): what this viewer shows, its cache key.
    pub fn shown(&self) -> Shown {
        (self.worktree.clone(), self.base_ref.clone())
    }

    /// The open file, the cursor's source line and the diff mode, so a
    /// rebuilt viewer opens where this one was.
    pub fn location(&self) -> (Option<String>, Option<usize>, bool) {
        (self.current.clone().filter(|_| !self.browsing), self.current_source_line(), self.diff)
    }

    fn view_menu_rows(&self, menu: Option<&Arc<Vec<MenuRow>>>) -> Rows {
        let shown = self.shown();
        let mut rows = Rows { items: Vec::new(), sections: Vec::new(), icons: Vec::new(), views: Vec::new(), current: None };
        let push = |rows: &mut Rows, section: &str, label: &str, detail: &str, icon: Option<RowIcon>, view: View, at: Shown| {
            if rows.sections.last().is_none_or(|(_, s)| s != section) {
                rows.sections.push((rows.items.len(), section.to_string()));
            }
            let current = at == shown;
            if current {
                rows.current = Some(rows.items.len());
            }
            rows.items.push((format!("{}{label}", if current { "● " } else { "" }), detail.to_string()));
            rows.icons.push(icon);
            rows.views.push((view, at));
        };
        for (e, at) in menu.map(|m| m.as_slice()).unwrap_or_default() {
            let icon = e.state.map(|state| RowIcon { state, approved: e.approved });
            push(&mut rows, &e.section, &e.label, &e.detail, icon, View { tab: self.tab_id.clone(), at: e.view.clone() }, at.clone());
        }
        // The tab's worktree against its diff base, unless a row already is.
        if let Some((ws, tab)) = self.engine.find_tab(&self.tab_id) {
            let own = tab.own_view(&ws);
            if !rows.views.iter().any(|(_, at)| *at == own) {
                let detail = format!("{} vs {}", tab.row.branch.as_deref().unwrap_or("HEAD"), own.1);
                push(&mut rows, "This tab", "worktree", &detail, None, View { tab: self.tab_id.clone(), at: ViewAt::default() }, own);
            }
        }
        rows
    }

    /// ⌥S: open the PR menu (or close it), asking the plugins to refresh it.
    pub(super) fn open_view_menu(&mut self) {
        if matches!(self.picker, Some((PickerKind::Views { .. }, _))) {
            self.picker = None;
            return;
        }
        self.asked = self.engine.ask_views(&self.tab_id, self.context()).then(Instant::now);
        self.menu_asked = Some((Instant::now(), self.shown()));
        let menu = self.engine.views_of(&self.tab_id);
        let rows = self.view_menu_rows(menu.as_ref());
        let review = self.asked.is_some() || menu.as_ref().is_some_and(|m| !m.is_empty());
        let mut picker = Picker::menu(if review { "PRs" } else { "Views" }, rows.items, rows.sections);
        picker.hint = if review { "The PRs this tab's agent listed, one section per stack" } else { "This tab’s worktree and comparison base" }.into();
        picker.loading_note = "loading PRs…".into();
        picker.loading = self.asked.is_some();
        picker.icons = rows.icons;
        if let Some(i) = rows.current {
            picker.select(i);
        }
        self.picker = Some((PickerKind::Views { menu, views: rows.views }, picker));
    }

    /// An open menu follows `kitchen.views` (keeping a cursor the user
    /// moved on its row), and stops saying "loading" once a plugin answered
    /// or `ASK_TIMEOUT` passed.
    pub(super) fn refresh_view_menu(&mut self, ctx: &egui::Context) {
        let Some((PickerKind::Views { menu, .. }, _)) = &self.picker else { return };
        let latest = self.engine.views_of(&self.tab_id);
        if !super::opt_ptr_eq(menu, &latest) {
            self.asked = None;
            let rows = self.view_menu_rows(latest.as_ref());
            if let Some((PickerKind::Views { menu, views }, picker)) = &mut self.picker {
                // A cursor the user moved stays on its row (the menu may have
                // arrived while they were moving); otherwise it follows the
                // row on screen.
                let keep = if picker.moved {
                    let at = picker.selected_item().and_then(|i| views.get(i)).map(|(_, at)| at);
                    at.and_then(|at| rows.views.iter().position(|(_, a)| a == at))
                } else {
                    rows.current
                };
                picker.set_menu(rows.items, rows.sections);
                picker.icons = rows.icons;
                if let Some(i) = keep {
                    picker.select(i);
                }
                *menu = latest;
                *views = rows.views;
            }
        }
        let left = self.asked.map(|t| ASK_TIMEOUT.saturating_sub(t.elapsed())).filter(|d| !d.is_zero());
        if let Some(d) = left {
            ctx.request_repaint_after(d);
        }
        if let Some((_, picker)) = &mut self.picker {
            picker.loading = left.is_some();
        }
    }

    /// The file list's reviewers and checks come from the tab's menu,
    /// so a viewer on screen asks for it without ⌥S: first, again when it
    /// shows a view the menu lacks (a PR just opened with ⌘⇧P), when it is
    /// back on screen after a pass without it (another PR or the terminal
    /// was shown: the plugin reads a PR's details only while it is shown),
    /// and every [`Self::menu_refresh`] (regaining focus repaints, so a stale
    /// menu is asked for then).
    pub(super) fn keep_menu_fresh(&mut self, ctx: &egui::Context) {
        let every = self.menu_refresh(ctx.input(|i| i.focused));
        // Every pass draws what is on screen: a gap means this viewer wasn't.
        let pass = ctx.cumulative_pass_nr();
        let back = self.drawn_pass.is_some_and(|p| p + 1 < pass);
        self.drawn_pass = Some(pass);
        let shown = self.shown();
        let due = back
            || match &self.menu_asked {
                None => true,
                Some((at, was)) => at.elapsed() >= every || (*was != shown && !self.engine.views_of(&self.tab_id).is_some_and(|m| m.iter().any(|(_, s)| *s == shown))),
            };
        if due {
            self.engine.ask_views(&self.tab_id, self.context());
            self.menu_asked = Some((Instant::now(), shown));
        }
        ctx.request_repaint_after(every);
    }

    /// `MENU_REFRESH_PR` while this viewer shows a PR (a menu row with a
    /// state) and the kitchen has focus; `MENU_REFRESH` otherwise.
    fn menu_refresh(&self, focused: bool) -> Duration {
        let pr = self.shown_entry().is_some_and(|(menu, i)| menu[i].0.state.is_some());
        if pr && focused { MENU_REFRESH_PR } else { MENU_REFRESH }
    }

    /// The row on screen in the tab's menu, when it has that row.
    fn shown_entry(&self) -> Option<(Arc<Vec<MenuRow>>, usize)> {
        let menu = self.engine.views_of(&self.tab_id)?;
        let shown = self.shown();
        let i = menu.iter().position(|(_, at)| *at == shown)?;
        Some((menu, i))
    }

    /// The header button for the row on screen: "#123 · 2/3" (its place in
    /// its section), when the tab's menu has that row.
    pub(super) fn shown_entry_label(&self) -> Option<String> {
        let (menu, i) = self.shown_entry()?;
        let e = &menu[i].0;
        let section: Vec<_> = menu.iter().filter(|(o, _)| o.section == e.section).collect();
        let at = section.iter().position(|(o, _)| std::ptr::eq(o, e))? + 1;
        let name = e.label.split_whitespace().next().unwrap_or(&e.label);
        Some(if section.len() > 1 { format!("{name} · {at}/{}", section.len()) } else { name.to_string() })
    }

    /// The reviewers, the checks blocking it and the labels of the row on
    /// screen, for the file list.
    pub(super) fn shown_review(&self) -> (Vec<Reviewer>, Vec<Check>, Vec<Label>) {
        self.shown_entry().map(|(menu, i)| (menu[i].0.reviewers.clone(), menu[i].0.gates.clone(), menu[i].0.labels.clone())).unwrap_or_default()
    }

    /// The unresolved review threads per file of the row on screen, for the
    /// bubbles on the file list's changed files.
    pub(super) fn shown_comments(&self) -> Vec<FileComments> {
        self.shown_entry().map(|(menu, i)| menu[i].0.comments.clone()).unwrap_or_default()
    }

    /// The row on screen, when it has a description: the menu, its index.
    pub(super) fn described_entry(&self) -> Option<(Arc<Vec<MenuRow>>, usize)> {
        self.shown_entry().filter(|(menu, i)| menu[*i].0.description.is_some())
    }
}

#[cfg(test)]
impl Viewer {
    /// The PR menu is up.
    pub fn menu_open(&self) -> bool {
        matches!(self.picker, Some((PickerKind::Views { .. }, _)))
    }
}

#[cfg(test)]
mod tests {
    use kitchen_core::host::Host;

    use super::super::PickerKind;
    use super::*;
    use crate::engine::{CheckState, FileComments, PrState, ViewSet};
    use crate::panels::PanelCmd;
    use crate::test_util::{Harness, TestRepo};

    fn set(h: &Harness, entries: serde_json::Value) {
        let set: ViewSet = serde_json::from_value(serde_json::json!({ "tab": "t", "entries": entries })).unwrap();
        h.engine.set_views(set).unwrap();
    }

    fn rows(v: &Viewer) -> Vec<String> {
        match &v.picker {
            Some((PickerKind::Views { .. }, p)) => p.items.iter().map(|(l, _)| l.clone()).collect(),
            _ => panic!("no PR menu"),
        }
    }

    /// ⌥S lists the tab's entries and its worktree, with the cursor on what
    /// is shown; it follows a new menu; Enter hands the row's view to the
    /// window; ⌥S again closes it.
    #[test]
    fn view_menu_lists_entries_and_marks_the_shown_one() {
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        let stack = serde_json::json!([
            { "section": "main ← a", "label": "#7 a", "state": "merged", "url": "https://github.com/o/r/pull/7", "view": { "rev": "refs/kitchen/pr/7", "name": "kitchen-pr-7", "base": "origin/main" } },
            { "section": "main ← a", "label": "#8 b", "state": "open", "approved": true, "view": { "base": "origin/a" } },
        ]);
        let icon = |state, approved| Some(RowIcon { state, approved });
        set(&h, stack.clone());
        let mut v = h.viewer();
        v.command(PanelCmd::ViewMenu);
        h.frame(&mut v);
        // The worktree row stays: the live row diffs against origin/a, the viewer against origin/main.
        assert_eq!(rows(&v), vec!["#7 a", "#8 b", "● worktree"]);
        let Some((_, p)) = &v.picker else { unreachable!() };
        assert_eq!(p.filtered[p.selected].0, 2, "cursor on the row shown");
        assert_eq!(p.icons, vec![icon(PrState::Merged, false), icon(PrState::Open, true), None], "each PR's state as its icon, a check once approved");
        assert_eq!(v.context()["menu"], serde_json::json!({}), "the worktree row is no entry");

        let mut more = stack.as_array().unwrap().clone();
        more.push(serde_json::json!({ "section": "Reviewing", "label": "#9 c", "state": "merging", "view": { "rev": "refs/kitchen/pr/9", "name": "kitchen-pr-9" } }));
        set(&h, serde_json::Value::Array(more));
        h.frame(&mut v);
        assert_eq!(rows(&v), vec!["#7 a", "#8 b", "#9 c", "● worktree"], "an open menu follows kitchen.views");
        let Some((_, p)) = &v.picker else { unreachable!() };
        assert_eq!(p.icons, vec![icon(PrState::Merged, false), icon(PrState::Open, true), icon(PrState::Merging, false), None], "…its icons too");

        for _ in 0..3 {
            h.frame_with(&mut v, vec![key(egui::Key::K), egui::Event::Text("k".into())]);
        }
        assert_eq!(
            v.context()["menu"],
            serde_json::json!({ "label": "#7 a", "section": "main ← a", "url": "https://github.com/o/r/pull/7" }),
            "commands see the entry under the cursor"
        );
        let picked = h.frame_with(&mut v, vec![key(egui::Key::Enter)]).expect("a view for the window");
        assert_eq!(picked.at.name.as_deref(), Some("kitchen-pr-7"));
        assert!(!v.menu_open());
        assert_eq!(v.context()["menu"], serde_json::Value::Null, "no menu, no row");
        v.command(PanelCmd::ViewMenu);
        assert!(v.menu_open());
        v.command(PanelCmd::ViewMenu);
        assert!(!v.menu_open(), "⌥S again closes it");
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }
    }

    fn cursor(v: &Viewer) -> String {
        match &v.picker {
            Some((PickerKind::Views { .. }, p)) => p.items[p.selected_item().unwrap()].0.clone(),
            _ => panic!("no PR menu"),
        }
    }

    /// The menu is asked for every 15 s only while the viewer shows a PR
    /// and the kitchen has focus; every 2 minutes otherwise.
    #[test]
    fn menu_refresh_is_fast_only_for_a_pr_on_screen() {
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        let at = |base: &str| Viewer::listed(&h.engine, Host::Local, "t", h.repo.path(), base.into(), None);
        set(
            &h,
            serde_json::json!([
                { "section": "main ← a", "label": "#8 b", "state": "open", "view": { "base": "origin/a" } },
                { "section": "other", "label": "no state", "view": { "base": "origin/b" } },
            ]),
        );
        assert_eq!(at("origin/a").menu_refresh(true), MENU_REFRESH_PR);
        assert_eq!(at("origin/a").menu_refresh(false), MENU_REFRESH, "behind other windows");
        assert_eq!(at("origin/b").menu_refresh(true), MENU_REFRESH, "a row that isn't a PR");
        assert_eq!(at("origin/main").menu_refresh(true), MENU_REFRESH, "not a row of the menu");
    }

    /// A viewer drawn on every pass asks only on its timer; one back on
    /// screen after passes without it (another PR was shown) asks at once,
    /// since the plugin reads a PR's details only while it is shown.
    #[test]
    fn a_viewer_back_on_screen_asks_for_its_menu() {
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        let mut a = h.viewer();
        let mut b = Viewer::listed(&h.engine, Host::Local, "t", h.repo.path(), "origin/x".into(), None);
        let asked = |v: &Viewer| v.menu_asked.as_ref().map(|(at, _)| *at).expect("asked");
        h.frame(&mut a);
        let first = asked(&a);
        h.frame(&mut a);
        assert_eq!(asked(&a), first, "drawn on every pass: no new ask");
        h.frame(&mut b);
        h.frame(&mut b);
        h.frame(&mut a);
        assert!(asked(&a) > first, "back on screen: it asks again");
    }

    /// The plugin's menu arrives a second or two after ⌥S: a cursor the
    /// user already moved stays on its row (by what it shows, though the
    /// rows moved); one they didn't move goes to the row on screen.
    #[test]
    fn a_late_menu_keeps_the_cursor_the_user_moved() {
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        let pr = |n: u32| serde_json::json!({ "section": "main ← a", "label": format!("#{n}"), "view": { "rev": format!("refs/kitchen/pr/{n}"), "name": format!("kitchen-pr-{n}") } });
        set(&h, serde_json::json!([pr(7), pr(8)]));
        let mut v = h.viewer();
        v.command(PanelCmd::ViewMenu);
        h.frame(&mut v);
        assert_eq!(cursor(&v), "● worktree");
        h.frame_with(&mut v, vec![key(egui::Key::K), egui::Event::Text("k".into())]);
        assert_eq!(cursor(&v), "#8");
        set(&h, serde_json::json!([pr(6), pr(7), pr(8)]));
        h.frame(&mut v);
        assert_eq!(cursor(&v), "#8", "the plugin's answer doesn't take the cursor back");

        v.command(PanelCmd::ViewMenu);
        v.command(PanelCmd::ViewMenu);
        h.frame(&mut v);
        set(&h, serde_json::json!([pr(7)]));
        h.frame(&mut v);
        assert_eq!(cursor(&v), "● worktree", "an unmoved cursor follows the row on screen");
    }

    /// Picking the row on screen says it is on screen, rather than closing
    /// as if a switch had failed.
    #[test]
    fn picking_the_shown_row_says_so() {
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        let mut v = h.viewer();
        v.command(PanelCmd::ViewMenu);
        h.frame(&mut v);
        assert!(h.frame_with(&mut v, vec![key(egui::Key::Enter)]).is_none(), "nothing to switch to");
        assert!(!v.menu_open());
        assert_eq!(v.status.as_ref().map(|(s, _)| s.as_str()), Some("this view is already on screen"));
    }

    /// The header names the row on screen and its place in its stack.
    #[test]
    fn header_label_names_the_shown_row() {
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        set(
            &h,
            serde_json::json!([
                { "section": "main ← a", "label": "#7 a", "view": { "rev": "refs/kitchen/pr/7", "name": "kitchen-pr-7", "base": "origin/main" } },
                { "section": "main ← a", "label": "#8 b", "view": { "base": "origin/a" },
                  "reviewers": [{ "state": "waiting", "name": "team-x", "team": true, "status": "requested", "members": ["Al", "@bo"] }, { "state": "done", "name": "@cy", "status": "approved", "members": {} }],
                  "gates": [{ "state": "merging", "label": "merging · #1 in the queue", "note": "queued by @al" }, { "state": "failed", "label": "lint", "note": "2 errors" }],
                  "labels": [{ "name": "run-ci", "color": "#0e8a16", "description": "Override the CI skip" }, { "name": "wip" }],
                  "comments": [{ "path": "a", "count": 2 }] },
                { "section": "main ← c", "label": "#9 c", "view": { "base": "origin/c" }, "reviewers": {}, "gates": {}, "labels": {}, "comments": {} },
            ]),
        );
        let at = |base: &str| Viewer::listed(&h.engine, Host::Local, "t", h.repo.path(), base.into(), None);
        assert_eq!(at("origin/a").shown_entry_label().as_deref(), Some("#8 · 2/2"));
        assert_eq!(at("origin/c").shown_entry_label().as_deref(), Some("#9"), "a stack of one");
        assert_eq!(at("origin/main").shown_entry_label(), None, "not a row of the menu");

        // The file list's reviewers, checks and labels are the shown row's.
        let (reviewers, gates, labels) = at("origin/a").shown_review();
        let reviewers: Vec<(CheckState, String, bool, String, Vec<String>)> = reviewers.into_iter().map(|r| (r.state, r.name, r.team, r.status, r.members)).collect();
        assert_eq!(
            reviewers,
            vec![
                (CheckState::Waiting, "team-x".into(), true, "requested".into(), vec!["Al".into(), "@bo".into()]),
                (CheckState::Done, "@cy".into(), false, "approved".into(), vec![]),
            ]
        );
        assert_eq!(gates.into_iter().map(|g| (g.state, g.label, g.note)).collect::<Vec<_>>(), vec![(CheckState::Merging, "merging · #1 in the queue".into(), "queued by @al".into()), (CheckState::Failed, "lint".into(), "2 errors".into())]);
        assert_eq!(
            labels.into_iter().map(|l| (l.name, l.color, l.description)).collect::<Vec<_>>(),
            vec![("run-ci".into(), "#0e8a16".into(), "Override the CI skip".into()), ("wip".into(), String::new(), String::new())]
        );
        let (reviewers, gates, labels) = at("origin/c").shown_review();
        assert!(reviewers.is_empty() && gates.is_empty() && labels.is_empty(), "an empty Lua table is none");
        assert_eq!(at("origin/main").shown_review(), (vec![], vec![], vec![]), "not a row of the menu");
        // The bubbles on the file list's changed files are the shown row's too.
        assert_eq!(at("origin/a").shown_comments(), vec![FileComments { path: "a".into(), count: 2 }]);
        assert!(at("origin/c").shown_comments().is_empty(), "an empty Lua table is none");
        assert!(at("origin/main").shown_comments().is_empty(), "not a row of the menu");
    }

    /// A PR's description and comments are the file list's two rows above
    /// its changed files: ⌥K from the first file shows the comments, again
    /// the description; ⌥J from the last wraps to the description, and the
    /// tree's and the folder list's keys reach both.
    #[test]
    fn the_description_and_comments_come_before_the_changed_files() {
        let h = Harness::new(TestRepo::new("echo 1 > a && echo 1 > b"));
        h.repo.sh("echo 2 > a && echo 2 > b && git commit -qam change");
        let entry = |description: Option<&str>| serde_json::json!([{ "section": "main ← a", "label": "#8 b", "view": { "base": "origin/main" }, "description": description }]);
        set(&h, entry(Some("# b\n\nwhy")));
        let mut v = h.viewer();
        let settle = |v: &mut Viewer| {
            h.settle(v, &|v| v.describing || v.current.as_ref().is_some_and(|p| v.files.contains_key(p) && v.bases.contains_key(p) && v.hunk_goto.is_none()));
            h.frame(v);
        };
        let shown = |v: &Viewer| match (v.describing, v.pr_page) {
            (true, 0) => "description".to_string(),
            (true, _) => "comments".to_string(),
            _ => v.current.clone().unwrap_or_default(),
        };
        settle(&mut v);
        assert_eq!(shown(&v), "a", "a PR still opens on its first changed file");

        v.command(PanelCmd::PrevFile);
        settle(&mut v);
        assert_eq!(shown(&v), "comments");
        let rows: Vec<Option<String>> = v.doc.lines.iter().map(|l| l.render.as_ref().map(|r| r.markdown.clone())).collect();
        assert_eq!(rows, vec![Some("_No comments yet._".to_string())], "no thread yet: one row saying so");
        v.command(PanelCmd::PrevFile);
        settle(&mut v);
        assert_eq!(shown(&v), "description");
        assert!(v.current.is_none(), "no file is open");
        let rows: Vec<Option<String>> = v.doc.lines.iter().map(|l| l.render.as_ref().map(|r| r.markdown.clone())).collect();
        assert_eq!(rows, vec![Some("# b\n\nwhy".to_string())], "one row, rendered");
        for want in ["comments", "a", "b", "description"] {
            v.command(PanelCmd::NextFile);
            settle(&mut v);
            assert_eq!(shown(&v), want, "⌥J from the last file wraps to the description");
        }

        // The tree: j/k move between the PR's rows and the files.
        v.command(PanelCmd::FocusList);
        h.text(&mut v, "j");
        assert_eq!(shown(&v), "comments");
        h.text(&mut v, "j");
        assert_eq!(shown(&v), "a");
        h.text(&mut v, "k");
        h.text(&mut v, "k");
        assert_eq!(shown(&v), "description");
        // The folder list: its first two rows.
        h.text(&mut v, "a");
        assert!(!v.tree_mode());
        assert_eq!(v.list_cursor, 0, "the cursor starts on the description");
        h.text(&mut v, "j");
        h.text(&mut v, "l");
        settle(&mut v);
        assert_eq!(shown(&v), "comments");
        v.command(PanelCmd::FocusList);
        h.text(&mut v, "j");
        h.text(&mut v, "l");
        settle(&mut v);
        assert_eq!(shown(&v), "a");
        v.command(PanelCmd::FocusList);
        h.text(&mut v, "k");
        h.text(&mut v, "k");
        h.text(&mut v, "l");
        settle(&mut v);
        assert_eq!(shown(&v), "description");

        // Without a description there is no row: ⌥K from the first file wraps to the last.
        set(&h, entry(None));
        v.command(PanelCmd::Open { path: Some("a".into()), line: None, diff: None });
        settle(&mut v);
        v.command(PanelCmd::PrevFile);
        settle(&mut v);
        assert_eq!(shown(&v), "b");
    }

    /// Hovering a reviewer team in the file list shows its members.
    #[test]
    fn hovering_a_team_lists_its_members() {
        let h = Harness::new(TestRepo::new("echo 1 > a"));
        set(
            &h,
            serde_json::json!([{ "section": "main ← a", "label": "#8 b", "view": { "base": "origin/a" },
              "reviewers": [{ "state": "waiting", "name": "team-x", "team": true, "status": "requested", "members": ["Zed Member", "@bo"] }] }]),
        );
        let mut v = Viewer::listed(&h.engine, Host::Local, "t", h.repo.path(), "origin/a".into(), None);
        // A frame `dt` seconds after the last, with `events`; whether any
        // painted text has `needle`.
        let mut now = 0.0;
        let mut frame = |dt: f64, events: Vec<egui::Event>, needle: &str| -> bool {
            now += dt;
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0))), time: Some(now), events, ..Default::default() };
            let mut out = h.ctx.run_ui(input, |ui| {
                let mut cx = crate::panels::PanelCtx { engine: &h.engine, focused: true, clicked: false, view: None };
                v.ui(ui, &mut cx);
            });
            out.textures_delta.clear();
            out.shapes.iter().any(|c| matches!(&c.shape, egui::Shape::Text(t) if t.galley.text().contains(needle)))
        };
        for _ in 0..5 {
            frame(0.1, vec![], "");
        }
        // Whether hovering `pos` (coming from the code, still for 2 s) shows
        // the team's members.
        let shows = |frame: &mut dyn FnMut(f64, Vec<egui::Event>, &str) -> bool, pos: egui::Pos2| {
            frame(0.1, vec![egui::Event::PointerMoved(egui::pos2(700.0, 600.0))], "");
            frame(2.0, vec![], "");
            frame(0.1, vec![egui::Event::PointerMoved(pos)], "");
            frame(0.1, vec![], "");
            frame(2.0, vec![], "");
            // A tooltip's first frame only sizes it; the next one paints it.
            frame(0.1, vec![], "Zed Member")
        };
        // Find the team's name: sweep the top of the file list.
        let y = (30..200).step_by(4).map(|y| y as f32).find(|&y| shows(&mut frame, egui::pos2(60.0, y))).expect("hovering the team's name lists its members");
        assert!(frame(0.1, vec![], "team-x"), "the team row is drawn");
        // The rest of its row works too: the state icon, the empty space after
        // the status, and the member count under it.
        assert!(shows(&mut frame, egui::pos2(18.0, y)), "hovering the team's icon lists its members");
        assert!(shows(&mut frame, egui::pos2(230.0, y)), "and the space right of its status");
        assert!(shows(&mut frame, egui::pos2(18.0, y + 18.0)), "and the line under it");
    }
}
