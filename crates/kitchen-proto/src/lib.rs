//! Wire protocol shared by the kitchen app and `kitchenctl`.
//!
//! Transport: newline-delimited JSON over a unix socket. One request line,
//! one response line, then the connection may carry further requests.
//! Locally the app listens on [`default_socket_path`]; on a devbox the
//! `kitchenctl __relay` process listens on the same path and tunnels every
//! line back to the app over the workspace's ssh connection.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod resolve;
pub mod tmux;

/// Environment variables injected into every kitchen terminal.
pub const ENV_SOCKET: &str = "KITCHEN_SOCKET_PATH";
pub const ENV_WORKSPACE: &str = "KITCHEN_WORKSPACE_ID";
pub const ENV_TAB: &str = "KITCHEN_TAB_ID";
pub const ENV_PLAN_FILE: &str = "KITCHEN_PLAN_FILE";
/// The tab's list of its PRs, one per line (a number or a link); the ⌥S menu shows them.
pub const ENV_PRS_FILE: &str = "KITCHEN_PRS_FILE";
/// Rev the tab's changes are measured against (diff with `git diff $(git merge-base HEAD $KITCHEN_DIFF_BASE)`).
pub const ENV_DIFF_BASE: &str = "KITCHEN_DIFF_BASE";

/// `~/.kitchen` on every host (mac and devbox alike). `KITCHEN_STATE_DIR`
/// overrides it (tests run an isolated kitchen this way).
pub fn state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("KITCHEN_STATE_DIR") {
        return PathBuf::from(d);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join(".kitchen")
}

pub fn default_socket_path() -> PathBuf {
    std::env::var_os(ENV_SOCKET).map(PathBuf::from).unwrap_or_else(|| state_dir().join("kitchen.sock"))
}

/// The host's tab mirror, written by the app beside `socket`: this host's
/// workspaces as `workspace.list` returns them (a JSON array of
/// [`WorkspaceInfo`]), with `selected`, `unread` and `agent_state` blanked.
/// `kitchenctl` reads it to drive the host's tabs while the app is away.
/// Beside the socket, so a test kitchen (`KITCHEN_SOCKET_PATH`) and
/// `kitchenctl --socket` never read the live kitchen's.
pub fn tabs_mirror_path(socket: &Path) -> PathBuf {
    socket.with_file_name("tabs.json")
}

/// Write `msg` as one JSON line and flush.
pub fn write_line(mut w: impl std::io::Write, msg: &impl Serialize) -> std::io::Result<()> {
    let mut s = serde_json::to_string(msg)?;
    s.push('\n');
    w.write_all(s.as_bytes())?;
    w.flush()
}

/// Who is calling: filled from the terminal environment so commands can
/// default to "the workspace/tab I am running in".
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Caller {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
}

impl Caller {
    pub fn from_env() -> Self {
        Self {
            workspace_id: std::env::var(ENV_WORKSPACE).ok().filter(|s| !s.is_empty()),
            tab_id: std::env::var(ENV_TAB).ok().filter(|s| !s.is_empty()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub caller: Caller,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub result: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Self { id, ok: true, result, error: None }
    }
    pub fn err(id: u64, error: impl Into<String>) -> Self {
        Self { id, ok: false, result: Value::Null, error: Some(error.into()) }
    }
}

/// One line on the relay's stdio: `rid` pairs a request with its response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayFrame {
    pub rid: u64,
    pub line: String,
}

// ---------------------------------------------------------------- shared views

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceInfo {
    pub id: String,
    /// 1-based position in the sidebar; `workspace:<index>` is accepted as a handle.
    pub index: usize,
    pub name: String,
    /// `local` or the ssh alias of the devbox.
    pub host: String,
    pub repo_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    /// A devbox that serves the kitchen, listed under Services.
    #[serde(default)]
    pub service: bool,
    pub selected: bool,
    pub tabs: Vec<TabInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TabInfo {
    pub id: String,
    /// 1-based position in the workspace; Cmd+<index> focuses it.
    pub index: usize,
    pub title: String,
    pub worktree: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub tmux_session: String,
    pub selected: bool,
    #[serde(default)]
    pub plan_file: String,
    #[serde(default)]
    pub unread: bool,
    /// None until the tab's agent reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_state: Option<AgentState>,
    /// The harness running in the tab (`None`: no agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// What a tab's agent is doing, as its harness last reported it
/// (`kitchenctl agent state`) or as the kitchen's watcher settled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentState {
    /// Taking a turn: thinking, running tools, or waiting on its subagents.
    Working,
    /// Its turn is over (or it exited); it waits for the next prompt.
    Idle,
    /// Blocked on William: a permission prompt, a question, a plan to approve.
    NeedsYou,
}
