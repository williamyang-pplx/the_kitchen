//! Handle rules shared by the app and offline `kitchenctl`: workspaces by
//! id, `workspace:N` / `N` (the sidebar position in `WorkspaceInfo::index`),
//! or name; tabs by id, `tab:N` / `N`, title, or tmux session name. Matching
//! `index` instead of the slice position keeps a host's mirror, which lists
//! only that host's workspaces, resolving `-w 2` as the full sidebar does.
//! Errors are `String`: kitchen-proto has no anyhow.

use crate::{Caller, TabInfo, WorkspaceInfo};

/// Resolve a workspace handle. `None` means the caller's workspace, then the
/// selected one.
pub fn workspace<'a>(all: &'a [WorkspaceInfo], handle: Option<&str>, caller: &Caller) -> Result<&'a WorkspaceInfo, String> {
    let Some(h) = handle.map(str::trim).filter(|h| !h.is_empty()) else {
        if let Some(w) = caller.workspace_id.as_ref().and_then(|id| all.iter().find(|w| &w.id == id)) {
            return Ok(w);
        }
        return all.iter().find(|w| w.selected).ok_or_else(|| "no workspaces yet; create one with `kitchenctl workspace new`".to_string());
    };
    let idx = h.strip_prefix("workspace:").unwrap_or(h);
    if let Some(w) = idx.parse::<usize>().ok().and_then(|n| all.iter().find(|w| w.index == n)) {
        return Ok(w);
    }
    all.iter().find(|w| w.id == h || w.name == h).ok_or_else(|| format!("no workspace matches {h:?}"))
}

/// Resolve a tab handle. `None` (and no workspace) means the caller's tab,
/// then the workspace's selected tab.
pub fn tab<'a>(
    all: &'a [WorkspaceInfo],
    handle: Option<&str>,
    workspace: Option<&str>,
    caller: &Caller,
) -> Result<(&'a WorkspaceInfo, &'a TabInfo), String> {
    let handle = handle.map(str::trim).filter(|h| !h.is_empty());
    let by_id = |id: &str| all.iter().find_map(|w| w.tabs.iter().find(|t| t.id == id).map(|t| (w, t)));
    if handle.is_none() && workspace.is_none() {
        if let Some(found) = caller.tab_id.as_deref().and_then(by_id) {
            return Ok(found);
        }
    }
    if let Some(found) = handle.and_then(by_id) {
        return Ok(found);
    }
    let ws = self::workspace(all, workspace, caller)?;
    let Some(h) = handle else {
        return ws.tabs.iter().find(|t| t.selected).map(|t| (ws, t)).ok_or_else(|| format!("workspace {} has no tabs", ws.name));
    };
    let idx = h.strip_prefix("tab:").unwrap_or(h);
    if let Some(t) = idx.parse::<usize>().ok().and_then(|n| ws.tabs.iter().find(|t| t.index == n)) {
        return Ok((ws, t));
    }
    ws.tabs
        .iter()
        .find(|t| t.title == h || t.tmux_session == h)
        .map(|t| (ws, t))
        .ok_or_else(|| format!("no tab matches {h:?} in workspace {}", ws.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab_info(id: &str, index: usize, title: &str, selected: bool) -> TabInfo {
        TabInfo {
            id: id.into(),
            index,
            title: title.into(),
            worktree: format!("/wt/{id}"),
            branch: None,
            tmux_session: format!("kt_{id}"),
            selected,
            plan_file: String::new(),
            unread: false,
            agent_state: None,
            harness: None,
        }
    }

    /// Two workspaces with sidebar indexes 1 and 3, as a host's mirror lists them.
    fn sidebar() -> Vec<WorkspaceInfo> {
        let ws = |id: &str, index: usize, name: &str, selected: bool, tabs: Vec<TabInfo>| WorkspaceInfo {
            id: id.into(),
            index,
            name: name.into(),
            host: "box".into(),
            repo_path: "/repo".into(),
            github_slug: None,
            default_branch: None,
            service: false,
            selected,
            tabs,
        };
        vec![
            ws("w1", 1, "agi", false, vec![tab_info("a", 1, "ledger PRs", true), tab_info("b", 2, "2024", false)]),
            ws("w3", 3, "kitchen", true, vec![tab_info("c", 1, "relay", false), tab_info("d", 2, "viewer", true)]),
        ]
    }

    fn caller(ws: Option<&str>, tab: Option<&str>) -> Caller {
        Caller { workspace_id: ws.map(String::from), tab_id: tab.map(String::from) }
    }

    #[test]
    fn workspace_by_id_index_prefix_and_name() {
        let all = sidebar();
        let none = Caller::default();
        for h in ["w1", "1", "workspace:1", "agi", " agi "] {
            assert_eq!(workspace(&all, Some(h), &none).unwrap().id, "w1", "{h}");
        }
    }

    #[test]
    fn workspace_index_matches_field_not_position() {
        let all = sidebar();
        assert_eq!(workspace(&all, Some("3"), &Caller::default()).unwrap().id, "w3");
        assert!(workspace(&all, Some("2"), &Caller::default()).is_err());
    }

    #[test]
    fn workspace_default_is_caller_then_selected() {
        let all = sidebar();
        assert_eq!(workspace(&all, None, &caller(Some("w1"), None)).unwrap().id, "w1");
        assert_eq!(workspace(&all, None, &caller(Some("gone"), None)).unwrap().id, "w3", "a stale caller falls back");
        assert_eq!(workspace(&all, Some(""), &Caller::default()).unwrap().id, "w3", "an empty handle is no handle");
    }

    #[test]
    fn tab_by_id_anywhere_index_title_and_session() {
        let all = sidebar();
        let none = Caller::default();
        let id = |h: &str, ws: Option<&str>| tab(&all, Some(h), ws, &none).map(|(_, t)| t.id.clone());
        assert_eq!(id("c", None).unwrap(), "c", "an id in a workspace that isn't selected");
        assert_eq!(id("tab:2", None).unwrap(), "d", "an index in the selected workspace");
        assert_eq!(id("2", Some("agi")).unwrap(), "b");
        assert_eq!(id("ledger PRs", Some("1")).unwrap(), "a");
        assert_eq!(id("kt_c", None).unwrap(), "c");
    }

    #[test]
    fn tab_default_is_caller_then_selected() {
        let all = sidebar();
        assert_eq!(tab(&all, None, None, &caller(Some("w1"), Some("b"))).unwrap().1.id, "b");
        assert_eq!(tab(&all, None, None, &caller(Some("w1"), Some("gone"))).unwrap().1.id, "a", "the caller workspace's selected tab");
        assert_eq!(tab(&all, None, Some("kitchen"), &caller(Some("w1"), Some("b"))).unwrap().1.id, "d", "a workspace overrides the caller");
    }

    #[test]
    fn numeric_title_falls_through_when_out_of_range() {
        let all = sidebar();
        assert_eq!(tab(&all, Some("2024"), Some("agi"), &Caller::default()).unwrap().1.id, "b");
    }

    #[test]
    fn error_texts_match_the_engine() {
        assert_eq!(workspace(&[], None, &Caller::default()).unwrap_err(), "no workspaces yet; create one with `kitchenctl workspace new`");
        let all = sidebar();
        assert_eq!(workspace(&all, Some("nope"), &Caller::default()).unwrap_err(), "no workspace matches \"nope\"");
        assert_eq!(tab(&all, Some("nope"), Some("agi"), &Caller::default()).unwrap_err(), "no tab matches \"nope\" in workspace agi");
        let mut empty = sidebar();
        empty[1].tabs.clear();
        assert_eq!(tab(&empty, None, Some("kitchen"), &Caller::default()).unwrap_err(), "workspace kitchen has no tabs");
    }
}
