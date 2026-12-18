//! Offline mode: `tab list`, `tab send`, `tab send-key` and `tab read-screen`
//! when the app can't be reached. The tab comes from the host's mirror
//! (`kitchen_proto::tabs_mirror_path`, written by the app), resolved by the
//! app's own rules (`kitchen_proto::resolve`), and this host's
//! `tmux -L kitchen` is driven with the app's own calls (`kitchen_proto::tmux`).
//! Results have the shapes the API returns, so rendering and `--json` don't
//! change. Errors are `String`: kitchen-proto has no anyhow.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use kitchen_proto::tmux::{self, TmuxCall};
use kitchen_proto::{Caller, WorkspaceInfo, resolve};
use serde_json::{Value, json};

/// Serve `method` without the app; `None` when offline mode doesn't cover it.
/// `run` runs one tmux call ([`run_tmux`]; tests pass a fake).
pub fn serve(
    method: &str,
    params: &Value,
    caller: &Caller,
    mirror: &Path,
    run: &mut dyn FnMut(&TmuxCall) -> Result<String, String>,
) -> Option<Result<Value, String>> {
    if !matches!(method, "tab.list" | "tab.send" | "tab.send_key" | "tab.read_screen") {
        return None;
    }
    Some(load_mirror(mirror).and_then(|all| serve_from(method, params, caller, &all, run)))
}

fn serve_from(
    method: &str,
    params: &Value,
    caller: &Caller,
    all: &[WorkspaceInfo],
    run: &mut dyn FnMut(&TmuxCall) -> Result<String, String>,
) -> Result<Value, String> {
    let workspace = params["workspace"].as_str();
    // The mirror has no selection: without a handle only the caller's own
    // workspace or tab can be meant.
    let caller_listed = |id: &Option<String>, in_ws: fn(&WorkspaceInfo, &str) -> bool| {
        id.as_deref().is_some_and(|id| all.iter().any(|w| in_ws(w, id)))
    };
    if method == "tab.list" {
        if workspace.is_none() && !caller_listed(&caller.workspace_id, |w, id| w.id == id) {
            return Err("no workspace given and this isn't a kitchen tab on this host; pass --workspace".into());
        }
        let ws = resolve::workspace(all, workspace, caller)?;
        return serde_json::to_value(&ws.tabs).map_err(|e| e.to_string());
    }
    let tab_handle = params["tab"].as_str();
    if tab_handle.is_none() && (workspace.is_some() || !caller_listed(&caller.tab_id, |w, id| w.tabs.iter().any(|t| t.id == id))) {
        return Err("no tab given and this isn't a kitchen tab on this host; pass --tab".into());
    }
    let (_, tab) = resolve::tab(all, tab_handle, workspace, caller)?;
    let session = tab.tmux_session.as_str();
    match method {
        "tab.send" => {
            let text = params["text"].as_str().unwrap_or_default();
            for call in tmux::send_text_calls(session, text, params["enter"].as_bool().unwrap_or(false)) {
                run(&call)?;
            }
            Ok(json!({ "id": tab.id }))
        }
        "tab.send_key" => {
            let keys: Vec<&str> = params["keys"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            run(&tmux::send_keys_call(session, &keys))?;
            Ok(json!({ "id": tab.id }))
        }
        _ => {
            let scrollback = params["scrollback"].as_u64().and_then(|n| u32::try_from(n).ok());
            let text = run(&tmux::capture_call(session, scrollback))?;
            Ok(json!({ "id": tab.id, "text": text }))
        }
    }
}

/// Read the host's mirror. A missing file means the app never wrote one here
/// (an older app, or no workspace on this host yet).
fn load_mirror(path: &Path) -> Result<Vec<WorkspaceInfo>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            format!("no tab list at {}: the app writes it when it has a workspace on this host", path.display())
        }
        _ => format!("read {}: {e}", path.display()),
    })?;
    serde_json::from_str(&text).map_err(|e| format!("unreadable tab list at {}: {e}", path.display()))
}

/// Run one call against this host's `tmux -L kitchen`.
pub fn run_tmux(call: &TmuxCall) -> Result<String, String> {
    if let Some(pause) = call.pause_before {
        std::thread::sleep(pause);
    }
    let mut child = Command::new(tmux::TMUX[0])
        .args(&tmux::TMUX[1..])
        .args(&call.args)
        .stdin(if call.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("run tmux: {e}"))?;
    if let (Some(text), Some(mut stdin)) = (&call.stdin, child.stdin.take()) {
        stdin.write_all(text.as_bytes()).map_err(|e| format!("write to tmux: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("run tmux: {e}"))?;
    if !out.status.success() {
        return Err(format!("tmux {}: {}", call.args[0], String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use kitchen_proto::TabInfo;

    use super::*;

    fn mirror(dir: &Path) -> std::path::PathBuf {
        let tab = |id: &str, index: usize, title: &str| TabInfo {
            id: id.into(),
            index,
            title: title.into(),
            worktree: format!("/wt/{id}"),
            branch: None,
            tmux_session: format!("kt_w_{id}"),
            selected: false,
            plan_file: String::new(),
            unread: false,
            agent_state: None,
            harness: None,
        };
        let ws = WorkspaceInfo {
            id: "w".into(),
            index: 2,
            name: "agi".into(),
            host: "box".into(),
            repo_path: "/repo".into(),
            github_slug: None,
            default_branch: None,
            service: false,
            selected: false,
            tabs: vec![tab("a", 1, "ledger PRs"), tab("b", 2, "relay")],
        };
        let path = dir.join("tabs.json");
        std::fs::write(&path, serde_json::to_string(&[ws]).unwrap()).unwrap();
        path
    }

    /// Serve with a fake tmux that records each call and prints `screen`.
    fn serve_fake(method: &str, params: Value, caller: &Caller) -> (Option<Result<Value, String>>, Vec<TmuxCall>) {
        let dir = tempfile::tempdir().unwrap();
        let path = mirror(dir.path());
        let mut calls = Vec::new();
        let out = serve(method, &params, caller, &path, &mut |c| {
            calls.push(c.clone());
            Ok("screen\n".into())
        });
        (out, calls)
    }

    fn inside(tab: &str) -> Caller {
        Caller { workspace_id: Some("w".into()), tab_id: Some(tab.into()) }
    }

    #[test]
    fn other_methods_are_not_served() {
        let (out, calls) = serve_fake("plan.ready", json!({}), &inside("a"));
        assert!(out.is_none());
        assert!(calls.is_empty());
    }

    #[test]
    fn send_runs_shared_calls_on_the_resolved_session() {
        let (out, calls) = serve_fake("tab.send", json!({"tab": "relay", "text": "make test", "enter": true}), &inside("a"));
        assert_eq!(out.unwrap().unwrap(), json!({"id": "b"}));
        assert_eq!(calls, tmux::send_text_calls("kt_w_b", "make test", true));
    }

    #[test]
    fn send_key_and_read_screen_shapes() {
        let (out, calls) = serve_fake("tab.send_key", json!({"tab": "2", "keys": ["C-c"]}), &inside("a"));
        assert_eq!(out.unwrap().unwrap(), json!({"id": "b"}));
        assert_eq!(calls, [tmux::send_keys_call("kt_w_b", &["C-c"])]);
        let (out, calls) = serve_fake("tab.read_screen", json!({"tab": null, "scrollback": 200}), &inside("a"));
        assert_eq!(out.unwrap().unwrap(), json!({"id": "a", "text": "screen\n"}), "no --tab: the caller's own");
        assert_eq!(calls, [tmux::capture_call("kt_w_a", Some(200))]);
    }

    #[test]
    fn list_returns_the_workspaces_tabs() {
        let (out, _) = serve_fake("tab.list", json!({"workspace": "2"}), &Caller::default());
        let tabs = out.unwrap().unwrap();
        assert_eq!(tabs.as_array().unwrap().iter().map(|t| t["title"].as_str().unwrap()).collect::<Vec<_>>(), ["ledger PRs", "relay"]);
        assert!(serve_fake("tab.list", json!({}), &inside("a")).0.unwrap().is_ok(), "the caller's workspace");
    }

    #[test]
    fn unknown_tab_is_an_error() {
        let (out, calls) = serve_fake("tab.send", json!({"tab": "nope", "text": "x"}), &inside("a"));
        assert_eq!(out.unwrap().unwrap_err(), "no tab matches \"nope\" in workspace agi");
        assert!(calls.is_empty());
    }

    #[test]
    fn no_tab_outside_a_kitchen_tab_says_pass_tab() {
        let (out, _) = serve_fake("tab.read_screen", json!({}), &Caller::default());
        assert!(out.unwrap().unwrap_err().contains("pass --tab"));
        let (out, _) = serve_fake("tab.read_screen", json!({"workspace": "agi"}), &inside("a"));
        assert!(out.unwrap().unwrap_err().contains("pass --tab"), "no selection to fall back on");
        let (out, _) = serve_fake("tab.list", json!({}), &Caller::default());
        assert!(out.unwrap().unwrap_err().contains("pass --workspace"));
    }

    #[test]
    fn missing_mirror_says_where_it_looked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tabs.json");
        let out = serve("tab.list", &json!({}), &inside("a"), &path, &mut |_| unreachable!()).unwrap();
        let err = out.unwrap_err();
        assert!(err.starts_with("no tab list at ") && err.contains("tabs.json"), "{err}");
    }
}
