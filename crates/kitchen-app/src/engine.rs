//! The kitchen's state and every action on it.
//!
//! The engine is shared (`Arc<Engine>`) between the UI thread, the socket
//! API threads and background jobs. State sits behind short-lived locks;
//! slow work (git, ssh, gh) runs on the calling thread *without* holding a
//! lock, so a slow devbox never freezes the window. Keyboard shortcuts and
//! `kitchenctl` commands end up calling the same methods here.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, anyhow, bail, ensure};
use kitchen_core::db::{Db, PlanComment, TabRow, WorkspaceGroup, WorkspaceRow};
use kitchen_core::git::{Checkout, Listing, ListingMemo, Repo, branch_refspec};
use kitchen_core::host::Host;
use kitchen_core::tmux::{self, Tmux};
use kitchen_core::util::{new_id, shell_quote, slugify};
use kitchen_core::plan;
use kitchen_proto::{AgentState, Caller, TabInfo, WorkspaceInfo};

use crate::links::Link;
use crate::settings::Settings;
use crate::terminal::InputClock;

/// How often each workspace's warmer fetches `origin/<default>` and
/// fast-forwards its spares (opening the ⌘T dialog also does it once).
const SPARE_REFRESH: std::time::Duration = std::time::Duration::from_secs(300);

/// How often the agent watcher ([`Engine::watch_agents`]) wakes, in seconds.
const AGENT_POLL_SECS: u64 = 5;
/// A working agent's pane redraws its spinner every second, through long
/// commands too; one this long without output is no longer working (an Esc
/// interrupt or `/exit` fires no Stop). Seconds, to compare with tmux's.
const AGENT_QUIET_SECS: u64 = 20;
/// Output this soon after William's own input to a tab (keys, pastes,
/// focus, wheel) is its echo or a redraw it caused, not the agent: a poll
/// (how old printing output can be), a second of tmux's rounding, and a
/// second for the echo to come back over ssh.
const AGENT_TYPED_SECS: u64 = AGENT_POLL_SECS + 2;
/// How long the watcher leaves a host alone after it couldn't reach it.
const AGENT_HOST_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// What the agent watcher does with a tab after one look at its pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Watch {
    Leave,
    /// Working, but its pane has been quiet: interrupted or exited.
    Idle,
    /// Idle or never reported, but its pane keeps printing: a turn that
    /// started without a hook (a message from another session or a finished
    /// background task fires no UserPromptSubmit), or one the watcher idled
    /// wrongly.
    Working,
}

/// The watcher's verdict on one tab, and whether its pane printed since the
/// last look. `state`: the tab's agent state and how long ago it arrived
/// (None: never reported). `gap`: seconds since the pane last printed (None:
/// tmux doesn't list the session). `was_printing`: the last look saw it
/// printing. `typed`: William sent the tab input within [`AGENT_TYPED_SECS`],
/// so its output proves nothing (typing into a prompt and deleting it again
/// is not a turn).
///
/// Printing means output within the last poll; looks are at least a poll
/// apart, so two looks in a row see two separate bursts, never one redraw
/// twice. An idle tab needs both, and output in the first poll after its
/// report doesn't count (the agent draws its last lines as Stop fires). A
/// tab that needs you is left alone: moving through its prompt prints.
///
/// `quiet` is how long a Working tab stays quiet before it counts as idle:
/// [`AGENT_QUIET_SECS`] for harnesses whose TUI redraws while it works, 10×
/// that for the others (their own hooks report idle; this is the fallback).
fn watch(state: Option<(AgentState, std::time::Duration)>, gap: Option<u64>, was_printing: bool, typed: bool, quiet: u64) -> (Watch, bool) {
    let Some(gap) = gap else { return (Watch::Leave, false) };
    let printing = gap < AGENT_POLL_SECS && !typed;
    let poll = std::time::Duration::from_secs(AGENT_POLL_SECS);
    let verdict = match state {
        Some((AgentState::Working, age)) if age.as_secs() >= quiet && gap >= quiet => Watch::Idle,
        Some((AgentState::Idle, age)) if age < poll => return (Watch::Leave, false),
        None | Some((AgentState::Idle, _)) if printing && was_printing => Watch::Working,
        _ => Watch::Leave,
    };
    (verdict, printing)
}

#[derive(Debug, Clone)]
pub struct Workspace {
    pub row: WorkspaceRow,
    pub tabs: Vec<Tab>,
    pub selected_tab: Option<String>,
    /// Transient status shown under the workspace name ("bootstrapping…").
    pub status: Option<String>,
    pub error: Option<String>,
    /// Tabs being created right now, shown in the tab strip immediately.
    pub pending: Vec<PendingTab>,
}

#[derive(Debug, Clone)]
pub struct PendingTab {
    pub id: String,
    pub title: String,
    /// The new tab will take focus; the terminal area shows its progress.
    pub focus: bool,
}

impl Workspace {
    pub fn host(&self) -> Host {
        Host::parse(&self.row.host)
    }

    pub fn repo_name(&self) -> &str {
        self.row.repo_path.trim_end_matches('/').rsplit('/').next().unwrap_or(&self.row.repo_path)
    }

    pub fn tab(&self, id: &str) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.row.id == id)
    }

    pub fn selected(&self) -> Option<&Tab> {
        self.selected_tab.as_deref().and_then(|id| self.tab(id)).or(self.tabs.first())
    }
}

#[derive(Debug, Clone)]
pub struct Tab {
    pub row: TabRow,
    pub unread: bool,
    /// The agent's last state and when it arrived (this mac's clock); None
    /// until it reports. In memory only: after a restart it is None until
    /// the next hook.
    pub agent_state: Option<(AgentState, std::time::Instant)>,
}

impl Tab {
    /// What the tab's viewer shows until one is picked: its worktree vs the diff base.
    pub fn own_view(&self, ws: &Workspace) -> Shown {
        (self.row.worktree.clone(), self.diff_base(ws))
    }

    pub fn diff_base(&self, ws: &Workspace) -> String {
        diff_base_of(&ws.row, &self.row)
    }

    /// The tab runs in the workspace's main checkout (⌘I), not a worktree of
    /// its own. Accept both macOS spellings of /private/tmp.
    pub fn in_main_checkout(&self, ws: &Workspace) -> bool {
        fn canonical(p: &str) -> &str {
            let path = p.trim_end_matches('/');
            path.strip_prefix("/private/").unwrap_or_else(|| path.trim_start_matches('/'))
        }
        canonical(&self.row.worktree) == canonical(&ws.row.repo_path)
    }
}

fn diff_base_of(ws: &WorkspaceRow, tab: &TabRow) -> String {
    tab.local_base.clone().or_else(|| ws.default_branch.as_ref().map(|b| format!("origin/{b}"))).unwrap_or_else(|| "HEAD".into())
}

/// Environment of a tab's shell (same for a new and a re-created session).
fn tab_env(ws: &WorkspaceRow, tab: &TabRow, host: &Host) -> Vec<(String, String)> {
    let mut env = vec![
        (kitchen_proto::ENV_WORKSPACE.to_string(), ws.id.clone()),
        (kitchen_proto::ENV_TAB.to_string(), tab.id.clone()),
        (kitchen_proto::ENV_DIFF_BASE.to_string(), diff_base_of(ws, tab)),
    ];
    env.extend(local_socket_env(host));
    // A test kitchen's tabs keep their harness folders and asks in its state dir.
    if host.is_local()
        && let Some(dir) = std::env::var_os("KITCHEN_STATE_DIR")
    {
        env.push(("KITCHEN_STATE_DIR".to_string(), dir.to_string_lossy().into_owned()));
    }
    env.push((kitchen_proto::ENV_PLAN_FILE.to_string(), tab.plan_file()));
    env.push((kitchen_proto::ENV_PRS_FILE.to_string(), tab.prs_file()));
    env
}

/// Requests for the UI thread (it owns terminals and viewer state).
#[derive(Debug, Clone)]
pub enum UiCommand {
    OpenViewer { tab_id: String, path: Option<String>, line: Option<usize>, diff: Option<bool> },
    OpenPlan { tab_id: String },
    /// Toggle whether the tab's viewer shows plugin renderings (`kitchen.render.show`).
    Render { tab_id: String },
    ReloadPlan { tab_id: String },
    /// Show `view` in the tab's viewer (a cached viewer of it, or a new one,
    /// starting from `listing` when the checkout listed it), unless the UI
    /// has since shown a view with a later `seq`.
    ShowViewer { tab_id: String, view: Shown, seq: u64, listing: Option<Box<(Listing, ListingMemo)>> },
    /// `view` is checked out (and listed): load a viewer of it off screen, so
    /// picking it in the PR menu shows it at once.
    WarmViewer { tab_id: String, view: Shown, listing: Option<Box<(Listing, ListingMemo)>> },
    /// Warming `view` failed (already logged).
    WarmFailed { tab_id: String, view: Shown },
    /// `worktree` moved under the tab's viewers of it (shown or cached):
    /// rebuild them at the same file and line.
    ReloadViewer { tab_id: String, worktree: String },
    /// The switch numbered `seq` failed (already toasted): stop showing it as loading.
    ViewFailed { tab_id: String, seq: u64 },
    /// Show a plugin's picker (`kitchen.pick`) in the palette's place.
    Pick { pick: crate::plugins::PluginPick, spec: crate::plugins::PickSpec },
    Screenshot { path: String, reply: std::sync::mpsc::Sender<Result<(), String>> },
    /// Feed input events to the window (`kitchenctl debug keys`).
    Keys(Vec<egui::Event>),
    /// `kitchen.conversation.compose`: the tab's viewer opens its PR's
    /// Comments page with the comment box filled with `text`.
    Compose { tab_id: String, text: String },
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub error: bool,
    pub at: std::time::Instant,
}

#[derive(Default)]
pub struct State {
    pub workspaces: Vec<Workspace>,
    pub selected: Option<String>,
    pub toasts: Vec<Toast>,
    /// PR menus by tab id (`kitchen.views`); not persisted.
    pub views: std::collections::HashMap<String, Arc<Vec<MenuRow>>>,
    /// The worktree each tab's viewer shows, by tab id (set by the UI).
    pub shown: std::collections::HashMap<String, String>,
}

/// Options for a new tab (from ⌘T, plugins or `kitchenctl tab new`).
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct NewTab {
    /// Ticket / task description. The agent starts planning on it.
    pub task: Option<String>,
    /// First message for the agent, sent as is (no planning phase).
    pub prompt: Option<String>,
    /// Existing branch to check out (where it is already checked out, if it is).
    pub branch: Option<String>,
    pub title: Option<String>,
    /// Command typed into the new shell instead of the default agent.
    pub command: Option<String>,
    /// Start no agent at all.
    pub no_agent: bool,
    /// Run in the workspace's main checkout: no worktree or branch of its own.
    pub main_checkout: bool,
    pub focus: Option<bool>,
    /// Harness to start (`harnesses/<name>`); `None`: the default harness.
    pub harness: Option<String>,
}

/// What a viewer shows: (worktree, diff base). Also the viewer cache key.
pub type Shown = (String, String);

/// What `kitchen.view` shows in a tab's viewer instead of the tab's worktree.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct View {
    pub tab: String,
    #[serde(flatten)]
    pub at: ViewAt,
}

/// Where a view points: a rev checked out in `<repo>-<name>`, or (no rev) the
/// tab's own worktree, and what it diffs against.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
pub struct ViewAt {
    /// Checked out detached in `<repo>-<name>`. None: the tab's own worktree.
    pub rev: Option<String>,
    pub name: Option<String>,
    /// Refspecs fetched from origin first (same round trip as the checkout).
    #[serde(default, deserialize_with = "crate::plugins::decor::list_or_empty_table")]
    pub fetch: Vec<String>,
    /// What the viewer diffs against (default `origin/<default>`).
    pub base: Option<String>,
    /// Revs and the commits they must name for `fetch` to be skipped (a PR's
    /// ref and base branch at the commits GitHub reports): a switch back to a
    /// PR that hasn't moved costs no fetch.
    #[serde(default, deserialize_with = "crate::plugins::decor::list_or_empty_table")]
    pub have: Vec<Have>,
}

/// `rev` names `commit` (see [`ViewAt::have`]).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Have {
    pub rev: String,
    pub commit: String,
}

/// One row of a tab's PR menu (⌥S), from `kitchen.views`.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct ViewEntry {
    /// Header the row sits under ("main ← william/a", "Reviewing").
    #[serde(default)]
    pub section: String,
    /// e.g. "#123 add retries"
    pub label: String,
    /// Dimmed, e.g. "2/3 · william/a ← william/b · +40 −3 · live"
    #[serde(default)]
    pub detail: String,
    /// The PR's state, drawn as GitHub's icon before the label.
    #[serde(default)]
    pub state: Option<PrState>,
    /// The PR's page; `ctx.viewer.menu` hands it back to plugin commands.
    #[serde(default)]
    pub url: Option<String>,
    /// Its code owners approved it: the menu draws a check after its icon.
    #[serde(default)]
    pub approved: bool,
    /// Its reviewers, listed atop the viewer's file list while it is on screen.
    #[serde(default, deserialize_with = "crate::plugins::decor::list_or_empty_table")]
    pub reviewers: Vec<Reviewer>,
    /// The checks blocking its merge (or one saying they all passed), listed
    /// under its reviewers.
    #[serde(default, deserialize_with = "crate::plugins::decor::list_or_empty_table")]
    pub gates: Vec<Check>,
    /// Its labels, as pills under its checks in the viewer's file list.
    #[serde(default, deserialize_with = "crate::plugins::decor::list_or_empty_table")]
    pub labels: Vec<Label>,
    /// Its unresolved, current review threads per file: a comment bubble on
    /// each such changed file's row in the viewer's file list.
    #[serde(default, deserialize_with = "crate::plugins::decor::list_or_empty_table")]
    pub comments: Vec<FileComments>,
    /// Its description (Markdown): a row above the file list's changed
    /// files shows it rendered, as GitHub does.
    #[serde(default)]
    pub description: Option<String>,
    pub view: ViewAt,
}

/// One reviewer of a PR, as the file list shows it: the state's icon, the
/// name, the status, and a team's members (whom to ping) on hover.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Reviewer {
    /// Waiting: asked to review; done: approved; needed: asked for changes.
    pub state: CheckState,
    /// e.g. "pplx_aster", "@al"
    pub name: String,
    /// A team: its name is drawn in a color of its own.
    #[serde(default)]
    pub team: bool,
    /// e.g. "requested · code owner", "approved"
    #[serde(default)]
    pub status: String,
    /// A team's members, e.g. "Paul Fryzel", "@max".
    #[serde(default, deserialize_with = "crate::plugins::decor::list_or_empty_table")]
    pub members: Vec<String>,
}

/// A PR's label, as the file list's Labels show it: a pill in its color,
/// the description on hover.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Label {
    /// e.g. "run-ci"
    pub name: String,
    /// "#rrggbb"; "" or anything else: the theme's text color.
    #[serde(default)]
    pub color: String,
    /// e.g. "Override the deep-stack CI skip"
    #[serde(default)]
    pub description: String,
}

/// How many unresolved review threads a file has.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct FileComments {
    /// Repo-relative, as the changed files list has it.
    pub path: String,
    pub count: u32,
}

/// A check on a PR, as the file list's Checks show it: the state's icon,
/// the label, and the note on hover.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Check {
    pub state: CheckState,
    /// e.g. "atlantis/apply-gate", "all 4 required checks passed"
    pub label: String,
    /// e.g. the status's "Waiting for team review: team-sonar"
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckState {
    /// Nothing left to do.
    Done,
    /// Others (reviewers, a running plan) have to act.
    Waiting,
    /// The author has to act.
    Needed,
    /// The PR is in a merge queue (a check's state only).
    Merging,
    /// A CI check not started yet, or gone stale (a check's state only).
    Queued,
    /// A CI check in progress (a check's state only).
    Running,
    /// A CI check that failed (a check's state only).
    Failed,
}

/// A PR's state on GitHub, as a menu row's icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrState {
    Open,
    Draft,
    /// Open and in a merge queue.
    Merging,
    Merged,
    Closed,
}

/// `kitchen.views{tab, entries}`: a tab's whole PR menu, replacing the last.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ViewSet {
    pub tab: String,
    #[serde(default, deserialize_with = "crate::plugins::decor::list_or_empty_table")]
    pub entries: Vec<ViewEntry>,
}

/// A menu row and the (worktree, base) it shows. A whole menu is one
/// `Arc<Vec<MenuRow>>`: readers clone the Arc, and a new menu is told apart
/// by `Arc::ptr_eq`.
pub type MenuRow = (ViewEntry, Shown);

/// Releases a key from [`Engine::opening`] when its checkout is done.
struct OpeningGuard<'a> {
    engine: &'a Engine,
    key: String,
}

impl OpeningGuard<'_> {
    /// The key was already released under the `opening` lock; don't remove it
    /// again on drop, where it may be a newer thread's.
    fn disarm(&mut self) {
        self.key.clear();
    }
}

impl Drop for OpeningGuard<'_> {
    fn drop(&mut self) {
        self.engine.opening.lock().unwrap().remove(&self.key);
    }
}

type SetupResult = Result<kitchen_core::bootstrap::Tools, String>;

pub struct Engine {
    pub ctx: egui::Context,
    db: Mutex<Db>,
    state: Mutex<State>,
    ui_cmds: Mutex<Vec<UiCommand>>,
    settings: Settings,
    /// Tabs whose tmux session was just created: the first attach can skip
    /// the "does the session still exist?" round trip.
    fresh_sessions: Mutex<std::collections::HashSet<String>>,
    /// Worktrees of rev tabs being opened (a second open waits its turn).
    opening: Mutex<std::collections::HashSet<String>>,
    /// Tabs closed since launch, newest last: ⌘⇧T reopens them.
    closed: Mutex<Vec<TabRow>>,
    /// Each tab's terminal [`InputClock`], for the agent watcher.
    input_clocks: Mutex<HashMap<String, InputClock>>,
    plugins: std::sync::OnceLock<Arc<crate::plugins::PluginHost>>,
    /// Numbers each viewer switch, so the UI drops a `ShowViewer` that a later
    /// switch overtook.
    view_seq: std::sync::atomic::AtomicU64,
    /// Tab mirrors are written only once `start_tab_mirror` ran (the app's
    /// startup), so test engines never write one.
    mirror_on: AtomicBool,
    /// Each host's tab mirror as last written there; an unchanged one is skipped.
    mirror_sent: Mutex<HashMap<Host, Vec<u8>>>,
    /// Entries are absent before setup, None while running, then the shared result.
    bootstrapped: (Mutex<HashMap<Host, Option<SetupResult>>>, std::sync::Condvar),
    /// The harness new tabs run: settings.toml's `default_harness`, switched
    /// live from ⌘⇧P or `kitchenctl harness use`.
    default_harness: Mutex<String>,
    /// Where a switch of the default harness is saved (settings.toml).
    settings_path: std::path::PathBuf,
}

/// Longest a new SSH agent tab waits for the host's CLI installation.
const BOOTSTRAP_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

impl Engine {
    /// An engine with the default settings, never reading ~/.kitchen.
    #[cfg(test)]
    pub fn new(ctx: egui::Context, db: Db) -> Result<Arc<Engine>> {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("kitchen-test-{}-{n}/settings.toml", std::process::id()));
        Self::with_settings(ctx, db, Settings::default(), path)
    }

    /// The engine, with `settings` as main.rs loaded them from `settings_path`.
    pub fn with_settings(ctx: egui::Context, db: Db, settings: Settings, settings_path: std::path::PathBuf) -> Result<Arc<Engine>> {
        let mut state = State::default();
        for row in db.workspaces()? {
            let tabs = db.tabs(&row.id)?.into_iter().map(|row| Tab { row, unread: false, agent_state: None }).collect();
            let selected_tab = db.setting(&format!("selected_tab:{}", row.id))?;
            state.workspaces.push(Workspace { row, tabs, selected_tab, status: None, error: None, pending: Vec::new() });
        }
        state.selected = db.setting("selected_workspace")?.filter(|id| state.workspaces.iter().any(|w| &w.row.id == id));
        if state.selected.is_none() {
            state.selected = state.workspaces.first().map(|w| w.row.id.clone());
        }
        Ok(Arc::new(Engine {
            ctx,
            db: Mutex::new(db),
            state: Mutex::new(state),
            ui_cmds: Mutex::new(Vec::new()),
            fresh_sessions: Mutex::new(Default::default()),
            opening: Mutex::new(Default::default()),
            closed: Mutex::new(Vec::new()),
            input_clocks: Default::default(),
            view_seq: Default::default(),
            plugins: std::sync::OnceLock::new(),
            mirror_on: AtomicBool::new(false),
            mirror_sent: Default::default(),
            bootstrapped: Default::default(),
            default_harness: Mutex::new(settings.default_harness.clone()),
            settings,
            settings_path,
        }))
    }

    pub fn set_plugins(&self, host: Arc<crate::plugins::PluginHost>) {
        let _ = self.plugins.set(host);
    }

    /// The plugin host (absent only before startup finished, and in tests).
    pub fn plugins(&self) -> Option<&Arc<crate::plugins::PluginHost>> {
        self.plugins.get()
    }

    pub fn db(&self) -> MutexGuard<'_, Db> {
        self.db.lock().unwrap()
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The harness ⌘T, ⌘I and `kitchenctl tab new` run.
    pub fn default_harness(&self) -> String {
        self.default_harness.lock().unwrap().clone()
    }

    pub fn host_tools(&self, host: &Host) -> Option<kitchen_core::bootstrap::Tools> {
        self.bootstrapped.0.lock().unwrap().get(host)?.as_ref()?.as_ref().ok().cloned()
    }

    /// Auto is a preference for new tabs only. An explicit choice never changes on its own.
    pub fn preferred_harness(&self, host: &Host) -> Option<String> {
        let preferred = self.default_harness();
        if preferred == "auto" {
            self.host_tools(host)?.harnesses.into_iter().next()
        } else {
            Some(preferred)
        }
    }

    /// Recheck locally (a user may just have installed tmux). On SSH reuse setup's
    /// result rather than paying a round trip for every new tab.
    fn preflight(&self, host: &Host, opts: &NewTab) -> Result<Option<String>> {
        let agent = !opts.no_agent && opts.command.is_none();
        if agent {
            self.wait_bootstrapped(host)?;
        }
        let tools = match self.host_tools(host) {
            Some(t) if !host.is_local() && t.git && t.tmux => t,
            _ => {
                let tools = kitchen_core::bootstrap::probe_tools(host)?;
                if host.is_local() {
                    let mut results = self.bootstrapped.0.lock().unwrap();
                    if !matches!(results.get(host), Some(None)) {
                        results.insert(host.clone(), Some(Ok(tools.clone())));
                    }
                }
                tools
            }
        };
        ensure!(tools.git, "Install Git on {} before opening a tab", host.label());
        ensure!(tools.tmux, "Install tmux on {} before opening a tab", host.label());
        if !agent {
            return Ok(None);
        }
        let preferred = opts.harness.clone().unwrap_or_else(|| self.default_harness());
        let selected = if preferred == "auto" && opts.harness.is_none() {
            tools.harnesses.first().cloned()
        } else {
            let h = kitchen_harness::get_or_err(&preferred)?;
            if !tools.harnesses.contains(&preferred) {
                // An agent installed by a shell version manager may be available only interactively.
                let probe = format!("command -v {} >/dev/null && echo KITCHEN_FOUND", shell_quote(&h.manifest.binary));
                let found = host.sh(&format!("\"${{SHELL:-/bin/sh}}\" -ic {}", shell_quote(&probe)), None)?.stdout.lines().any(|l| l == "KITCHEN_FOUND");
                ensure!(found, "{} not found on {}; choose another agent or open a shell", h.manifest.label, host.label());
            }
            Some(preferred)
        };
        ensure!(selected.is_some() || (opts.prompt.is_none() && opts.task.is_none()), "A prompt or task needs an installed agent on {}", host.label());
        Ok(selected)
    }

    /// Make new tabs run harness `name`: saved in settings.toml, applied at once.
    pub fn set_default_harness(&self, name: &str) -> Result<()> {
        let label = if name == "auto" { "the detected agent or shell" } else { &kitchen_harness::get_or_err(name)?.manifest.label };
        Settings::write_default_harness(&self.settings_path, name)?;
        *self.default_harness.lock().unwrap() = name.to_string();
        self.toast(format!("New tabs run {label}"));
        self.repaint();
        Ok(())
    }

    /// Who answers ⌘⇧A questions, with the harness new tabs run as the default.
    pub fn ask_settings(&self, host: &Host) -> kitchen_core::ask::AskSettings {
        kitchen_core::ask::AskSettings { default_harness: self.preferred_harness(host).unwrap_or_default(), ..self.settings.ask() }
    }

    fn repaint(&self) {
        self.ctx.request_repaint();
    }

    pub fn push_ui(&self, cmd: UiCommand) {
        self.ui_cmds.lock().unwrap().push(cmd);
        self.repaint();
    }

    pub fn take_ui_commands(&self) -> Vec<UiCommand> {
        std::mem::take(&mut *self.ui_cmds.lock().unwrap())
    }

    pub fn toast(&self, text: impl Into<String>) {
        self.push_toast(text.into(), false);
    }

    pub fn toast_err(&self, text: impl Into<String>) {
        self.push_toast(text.into(), true);
    }

    fn push_toast(&self, text: String, error: bool) {
        if error {
            log::warn!("{text}");
        }
        let mut st = self.state();
        st.toasts.push(Toast { text, error, at: std::time::Instant::now() });
        let n = st.toasts.len();
        if n > 20 {
            st.toasts.drain(..n - 20);
        }
        drop(st);
        self.repaint();
    }

    /// Run `f` on a background thread; errors become red toasts.
    pub fn spawn<F>(self: &Arc<Self>, what: &'static str, f: F)
    where
        F: FnOnce(&Arc<Engine>) -> Result<()> + Send + 'static,
    {
        let me = self.clone();
        std::thread::Builder::new()
            .name(what.into())
            .spawn(move || {
                if let Err(e) = f(&me) {
                    me.toast_err(format!("{what}: {e:#}"));
                }
                me.repaint();
            })
            .expect("spawn thread");
    }

    // ================================================================ lookup

    pub fn workspaces(&self) -> Vec<Workspace> {
        self.state().workspaces.clone()
    }

    pub fn workspace(&self, id: &str) -> Option<Workspace> {
        self.state().workspaces.iter().find(|w| w.row.id == id).cloned()
    }

    pub fn selected_workspace(&self) -> Option<Workspace> {
        let st = self.state();
        let id = st.selected.clone()?;
        st.workspaces.iter().find(|w| w.row.id == id).cloned()
    }

    pub fn find_tab(&self, tab_id: &str) -> Option<(Workspace, Tab)> {
        let st = self.state();
        for w in &st.workspaces {
            if let Some(t) = w.tab(tab_id) {
                return Some((w.clone(), t.clone()));
            }
        }
        None
    }

    /// Resolve a workspace handle: id, `workspace:N`, `N` (1-based), or name.
    /// `None` means the caller's workspace, then the selected one. (Builds
    /// `workspace_info()` per call, small next to the API call it serves.)
    pub fn resolve_workspace(&self, handle: Option<&str>, caller: &Caller) -> Result<String> {
        kitchen_proto::resolve::workspace(&self.workspace_info(), handle, caller).map(|w| w.id.clone()).map_err(|e| anyhow!(e))
    }

    /// Resolve a tab handle: id, `tab:N`, `N` (1-based within the workspace),
    /// or title. `None` means the caller's tab, then the workspace's selected tab.
    pub fn resolve_tab(&self, handle: Option<&str>, workspace: Option<&str>, caller: &Caller) -> Result<String> {
        kitchen_proto::resolve::tab(&self.workspace_info(), handle, workspace, caller).map(|(_, t)| t.id.clone()).map_err(|e| anyhow!(e))
    }

    pub fn workspace_info(&self) -> Vec<WorkspaceInfo> {
        let st = self.state();
        st.workspaces
            .iter()
            .enumerate()
            .map(|(i, w)| WorkspaceInfo {
                id: w.row.id.clone(),
                index: i + 1,
                name: w.row.name.clone(),
                host: w.row.host.clone(),
                repo_path: w.row.repo_path.clone(),
                github_slug: w.row.github_slug.clone(),
                default_branch: w.row.default_branch.clone(),
                service: w.row.service,
                selected: st.selected.as_deref() == Some(&w.row.id),
                tabs: tab_infos(w),
            })
            .collect()
    }

    // ================================================================ workspaces

    /// Create a workspace for `repo_path` on `host` ("local" or an ssh alias).
    /// Verifies the repo, then bootstraps the host in the background.
    /// Add a workspace; a `service` one (a devbox that serves the kitchen)
    /// goes to the bottom of the sidebar, under Services.
    pub fn create_workspace(self: &Arc<Self>, name: &str, host: &str, repo_path: &str, service: bool) -> Result<WorkspaceRow> {
        let h = Host::parse(host);
        let repo_path = h.expand_home(repo_path.trim())?;
        ensure!(repo_path.starts_with('/'), "use an absolute repository path or ~/… on {}", h.label());
        let repo_path = Repo::new(&h, &repo_path).root().with_context(|| format!("cannot open {repo_path} on {} as a Git checkout", h.label()))?;
        let repo = Repo::new(&h, &repo_path);
        let github_slug = repo.github_slug();
        let default_branch = repo.default_branch().ok();
        let name = if name.trim().is_empty() {
            match &h {
                Host::Local => repo.repo_name().to_string(),
                Host::Ssh(a) => format!("{} @ {a}", repo.repo_name()),
            }
        } else {
            name.trim().to_string()
        };
        let row = {
            let st = self.state();
            WorkspaceRow {
                id: new_id(),
                name,
                host: h.label().to_string(),
                repo_path,
                github_slug,
                default_branch,
                position: st.workspaces.iter().map(|w| w.row.position).max().unwrap_or(0) + 1,
                pinned: false,
                service,
            }
        };
        self.db().insert_workspace(&row)?;
        {
            let mut st = self.state();
            st.workspaces.push(Workspace {
                row: row.clone(),
                tabs: Vec::new(),
                selected_tab: None,
                status: Some("setting up…".into()),
                error: None,
                pending: Vec::new(),
            });
        }
        // Last in its group: a plain workspace stays above the services.
        self.rearrange_workspace(&row.id, |_, group| group.end, None)?;
        self.select_workspace(&row.id);
        let id = row.id.clone();
        self.spawn("bootstrap", move |me| me.bootstrap_workspace(&id));
        Ok(row)
    }

    pub fn setup_host(self: &Arc<Self>, host: &Host) -> Result<()> {
        let (done, cv) = &self.bootstrapped;
        // Multiple workspaces can open on one host at startup. Only one may
        // update the shared CLI, dotfiles and guide at a time.
        let previous = done.lock().unwrap().insert(host.clone(), None);
        if matches!(previous, Some(None)) {
            return self.await_setup(host);
        }
        let result = kitchen_core::bootstrap::bootstrap_host(host, &self.settings.bootstrap_options());
        done.lock().unwrap().insert(host.clone(), Some(result.as_ref().map(|(tools, _)| tools.clone()).map_err(|e| format!("{e:#}"))));
        cv.notify_all();
        let (_, warnings) = result?;
        for warning in warnings {
            self.toast_err(format!("{}: {warning}", host.label()));
        }
        if let Host::Ssh(alias) = host {
            crate::relay::ensure_relay(self, alias);
        }
        Ok(())
    }

    pub fn bootstrap_workspace(self: &Arc<Self>, ws_id: &str) -> Result<()> {
        let ws = self.workspace(ws_id).context("no such workspace")?;
        self.set_ws_status(ws_id, Some("checking host tools…"), None);
        let result = self.setup_host(&ws.host());
        self.set_ws_status(ws_id, None, result.as_ref().err().map(|e| format!("{e:#}")));
        result?;
        self.keep_spares_warm(ws_id);
        if !self.settings.large_repo_optimizations {
            return Ok(());
        }
        let host = ws.host();
        match Repo::new(&host, &ws.row.repo_path).tune() {
            Ok(done) => done.iter().for_each(|d| log::info!("{}: {d}", ws.row.name)),
            Err(e) => log::warn!("{}: repo tuning: {e:#}", ws.row.name),
        }
        Ok(())
    }

    /// Bring the workspace's spare worktrees to `origin/<default>` in the
    /// background (create missing ones, fast-forward stale ones); `fetch`
    /// fetches it first, in the same round trip. Called by the workspace's
    /// warmer, when the ⌘T dialog opens, after other fetches of the default
    /// branch and whenever a spare was taken over. One refresh per repo at a
    /// time; a request during one makes it run once more when it is done (a
    /// spare may have been taken meanwhile), fetching if any request asked to.
    pub fn refill_spare(self: &Arc<Self>, ws_id: &str, fetch: bool) {
        if !fetch && !self.settings.large_repo_optimizations {
            return;
        }
        let Some(ws) = self.workspace(ws_id) else { return };
        let key = format!("spares:{}:{}", ws.row.host, ws.row.repo_path);
        // Two flags: one plain "again" would lose a fetch asked for while a
        // refill-only run was going.
        let (again, again_fetch) = (format!("{key}:again"), format!("{key}:again-fetch"));
        {
            let mut opening = self.opening.lock().unwrap();
            if !opening.insert(key.clone()) {
                opening.insert(again);
                if fetch {
                    opening.insert(again_fetch);
                }
                return;
            }
        }
        let me = self.clone();
        std::thread::Builder::new()
            .name("spare worktrees".into())
            .spawn(move || {
                let _guard = OpeningGuard { engine: &me, key };
                let host = ws.host();
                let repo = Repo::new(&host, &ws.row.repo_path).with_spares(me.settings.large_repo_optimizations);
                // Local-only workspaces have nothing to fetch.
                let Some(base) = ws.row.default_branch.clone().or_else(|| repo.default_branch().ok()) else {
                    return;
                };
                let mut fetch = fetch;
                loop {
                    if let Err(e) = repo.ensure_spare_worktree(&base, fetch) {
                        log::warn!("{}: spare worktrees: {e:#}", ws.row.name);
                    }
                    let (more, more_fetch) = {
                        let mut opening = me.opening.lock().unwrap();
                        (opening.remove(&again), opening.remove(&again_fetch))
                    };
                    if !more {
                        break;
                    }
                    fetch = more_fetch;
                }
            })
            .expect("spawn thread");
    }

    /// Keep the workspace's spares hot so a new tab never waits on the
    /// network: fetch and refresh them now and every [`SPARE_REFRESH`] until
    /// the workspace is closed, and keep the repo's packs indexed. One warmer
    /// per workspace; repeat calls do nothing.
    pub fn keep_spares_warm(self: &Arc<Self>, ws_id: &str) {
        let key = format!("warm:{ws_id}");
        if !self.opening.lock().unwrap().insert(key.clone()) {
            return;
        }
        let me = self.clone();
        let ws_id = ws_id.to_string();
        std::thread::Builder::new()
            .name("spare warmer".into())
            .spawn(move || {
                let _guard = OpeningGuard { engine: &me, key };
                while let Some(ws) = me.workspace(&ws_id) {
                    me.refill_spare(&ws_id, true);
                    // A partial clone gains a pack per fetch and on-demand
                    // download; roll them up, or every git command slows down.
                    if me.settings.large_repo_optimizations {
                        match Repo::new(&ws.host(), &ws.row.repo_path).compact_packs() {
                            Ok(Some(done)) => log::info!("{}: {done}", ws.row.name),
                            Ok(None) => {}
                            Err(e) => log::warn!("{}: compacting packs: {e:#}", ws.row.name),
                        }
                    }
                    std::thread::sleep(SPARE_REFRESH);
                }
            })
            .expect("spawn thread");
    }

    fn set_pending(&self, ws_id: &str, tab: PendingTab) {
        let mut st = self.state();
        if let Some(w) = st.workspaces.iter_mut().find(|w| w.row.id == ws_id) {
            w.pending.push(tab);
        }
        drop(st);
        self.repaint();
    }

    fn clear_pending(&self, ws_id: &str, tab_id: &str) {
        let mut st = self.state();
        if let Some(w) = st.workspaces.iter_mut().find(|w| w.row.id == ws_id) {
            w.pending.retain(|p| p.id != tab_id);
        }
        drop(st);
        self.repaint();
    }

    fn set_ws_status(&self, ws_id: &str, status: Option<&str>, error: Option<String>) {
        let mut st = self.state();
        if let Some(w) = st.workspaces.iter_mut().find(|w| w.row.id == ws_id) {
            w.status = status.map(String::from);
            w.error = error;
        }
        drop(st);
        self.repaint();
    }

    pub fn select_workspace(&self, id: &str) {
        let mut st = self.state();
        if st.workspaces.iter().any(|w| w.row.id == id) {
            st.selected = Some(id.to_string());
        }
        drop(st);
        let _ = self.db().set_setting("selected_workspace", id);
        self.repaint();
    }

    /// Cmd+J / Cmd+K: move the selection down/up the sidebar, wrapping.
    pub fn cycle_workspace(&self, delta: isize) {
        let next = {
            let st = self.state();
            let n = st.workspaces.len();
            if n == 0 {
                return;
            }
            let cur = st.selected.as_ref().and_then(|id| st.workspaces.iter().position(|w| &w.row.id == id)).unwrap_or(0);
            st.workspaces[((cur as isize + delta).rem_euclid(n as isize)) as usize].row.id.clone()
        };
        self.select_workspace(&next);
    }

    /// Sidebar drag: move workspace `id` to insertion slot `to` (0..=len, in
    /// the current order). Each group (pinned, workspaces, services) keeps its
    /// own, so a drop past a boundary lands at the group's edge.
    pub fn move_workspace(self: &Arc<Self>, id: &str, to: usize) -> Result<()> {
        self.rearrange_workspace(id, |from, _| if to > from { to - 1 } else { to }, None)
    }

    /// Pin a workspace (it joins the bottom of the pinned group at the top of
    /// the sidebar) or unpin it (it becomes the first unpinned workspace).
    pub fn set_workspace_pinned(self: &Arc<Self>, id: &str, pinned: bool) -> Result<()> {
        let group = if pinned { WorkspaceGroup::Pinned } else { WorkspaceGroup::Workspaces };
        self.rearrange_workspace(id, |_, group| if pinned { group.end } else { group.start }, Some(group))
    }

    /// Move a workspace into Services (the bottom of the sidebar, last there)
    /// or back out (the last of the plain workspaces, just above Services).
    pub fn set_workspace_service(self: &Arc<Self>, id: &str, service: bool) -> Result<()> {
        let group = if service { WorkspaceGroup::Services } else { WorkspaceGroup::Workspaces };
        self.rearrange_workspace(id, |_, group| group.end, Some(group))
    }

    /// Remove `id`, optionally move it to another group, re-insert it at
    /// `slot(from, its group's range without it)` clamped to that range, then
    /// persist every position.
    fn rearrange_workspace(self: &Arc<Self>, id: &str, slot: impl FnOnce(usize, std::ops::Range<usize>) -> usize, group: Option<WorkspaceGroup>) -> Result<()> {
        let order = {
            let mut st = self.state();
            let from = st.workspaces.iter().position(|w| w.row.id == id).context("no such workspace")?;
            let mut ws = st.workspaces.remove(from);
            if let Some(g) = group {
                ws.row.set_group(g);
            }
            let range = group_range(st.workspaces.iter().map(|w| w.row.group()), ws.row.group());
            let to = slot(from, range.clone()).clamp(range.start, range.end);
            st.workspaces.insert(to, ws);
            for (i, w) in st.workspaces.iter_mut().enumerate() {
                w.row.position = i as i64;
            }
            st.workspaces.iter().map(|w| (w.row.id.clone(), w.row.position, w.row.group())).collect::<Vec<_>>()
        };
        self.repaint();
        self.db().reorder_workspaces(&order)?;
        self.tabs_changed();
        Ok(())
    }

    pub fn rename_workspace(self: &Arc<Self>, id: &str, name: &str) -> Result<()> {
        let row = {
            let mut st = self.state();
            let w = st.workspaces.iter_mut().find(|w| w.row.id == id).context("no such workspace")?;
            w.row.name = name.to_string();
            w.row.clone()
        };
        self.db().update_workspace(&row)?;
        self.tabs_changed();
        Ok(())
    }

    /// Remove a workspace from the kitchen and end its tmux sessions.
    /// Worktrees stay on disk.
    pub fn close_workspace(self: &Arc<Self>, id: &str) -> Result<()> {
        let ws = self.workspace(id).context("no such workspace")?;
        let host = ws.host();
        let t = Tmux::new(&host);
        for tab in &ws.tabs {
            let _ = t.kill_session(&tab.row.tmux_session);
        }
        self.db().delete_workspace(id)?;
        let mut st = self.state();
        st.workspaces.retain(|w| w.row.id != id);
        let State { workspaces, views, shown, .. } = &mut *st;
        let open = |tab: &String| workspaces.iter().any(|w| w.tabs.iter().any(|t| &t.row.id == tab));
        views.retain(|tab, _| open(tab));
        shown.retain(|tab, _| open(tab));
        if st.selected.as_deref() == Some(id) {
            st.selected = st.workspaces.first().map(|w| w.row.id.clone());
        }
        drop(st);
        // (its host stays in mirror_sent, so it gets an empty mirror)
        self.tabs_changed();
        self.repaint();
        Ok(())
    }

    // ================================================================ tabs

    /// Create a tab: worktree + tmux session + agent. Opening a branch that
    /// a tab already has moves that tab forward instead. With
    /// `opts.main_checkout` the tab runs in the main checkout instead, which
    /// any number of tabs can share. Blocking; call from a background thread.
    pub fn create_tab(self: &Arc<Self>, ws_id: &str, opts: NewTab) -> Result<TabRow> {
        let ws = self.workspace(ws_id).context("no such workspace")?;
        let host = ws.host();
        let repo = Repo::new(&host, &ws.row.repo_path).with_spares(self.settings.large_repo_optimizations);
        let branch = opts.branch.as_deref().filter(|b| !b.is_empty());
        if opts.main_checkout && branch.is_some() {
            bail!("a main-checkout tab can't check out a branch");
        }
        let prompt = opts.prompt.as_deref().filter(|p| !p.trim().is_empty());
        if prompt.is_some() && (opts.task.is_some() || opts.command.is_some() || opts.no_agent) {
            bail!("a prompt starts the default agent: no task, command or no-agent with it");
        }
        let agent = !opts.no_agent && opts.command.is_none();
        if opts.harness.is_some() && !agent {
            bail!("--harness conflicts with --command and --no-agent");
        }
        ensure!(agent || opts.task.is_none(), "a task needs an agent");
        // What names the tab when no title is given.
        let label = opts.task.as_deref().or(prompt).and_then(|t| t.lines().map(str::trim).find(|l| !l.is_empty()));
        // Where a branch goes: a worktree named after it. `kitchen-*` names
        // are the kitchen's (spares, PR views).
        let target = branch.map(|b| {
            let slug = slugify(b.rsplit('/').next().unwrap_or(b), 40);
            let slug = if slug.starts_with("kitchen") { format!("tab-{slug}") } else { slug };
            (Checkout::Branch(b), unique_path(&host, &repo.sibling_path(&slug)))
        });
        let fetch: Vec<String> = branch.map(branch_refspec).into_iter().collect();
        let _guard = match &target {
            Some((to, path)) => {
                let key = format!("open:{ws_id}:{}", branch.unwrap_or_default());
                if !self.opening.lock().unwrap().insert(key.clone()) {
                    bail!("{} is already being opened", opts.title.as_deref().unwrap_or(path));
                }
                let guard = OpeningGuard { engine: self, key };
                // Same sibling dir of this workspace's repo (stored paths are
                // resolved, e.g. /private/tmp, so compare the name), or the
                // same branch.
                let dir_name = |p: &str| p.trim_end_matches('/').rsplit('/').next().map(str::to_string);
                let open = ws.tabs.iter().find(|t| dir_name(&t.row.worktree) == dir_name(path) || t.row.branch.as_deref() == branch);
                if let Some(tab) = open {
                    ensure!(tab.row.has_agent() || (prompt.is_none() && opts.task.is_none()), "Branch already open in shell tab {}; no agent received the message", tab.row.id);
                    return self.reopen_tab(&ws, tab, *to, &fetch, &opts);
                }
                Some(guard)
            }
            None => None,
        };
        let focus = opts.focus.unwrap_or(true);
        let settings = self.settings();
        let tab_id = new_id();
        let pending_title = opts
            .title
            .clone()
            .or_else(|| label.map(String::from))
            .or_else(|| branch.map(String::from))
            .unwrap_or_else(|| "new tab".into());
        self.set_pending(ws_id, PendingTab { id: tab_id.clone(), title: pending_title, focus });
        let result = (|| -> Result<TabRow> {
            let harness = self.preflight(&host, &opts)?;
            // New-branch tabs start from origin/<default> as the spare warmer
            // last fetched it (at most SPARE_REFRESH old, usually fresher:
            // opening ⌘T fetches), so they never wait on the network.
            // Existing branches are fetched in the same host round trip as
            // their checkout.
            let mut local_base = if ws.row.default_branch.is_none() {
                Some(match repo.default_branch() {
                    Ok(branch) => format!("origin/{branch}"),
                    Err(_) => repo.local_base()?,
                })
            } else {
                None
            };
            let (wt, title) = match &target {
                None if opts.main_checkout => {
                    repo.exclude_metadata()?;
                    let main = repo.worktrees()?.into_iter().find(|w| w.path == ws.row.repo_path)
                        .context("workspace checkout no longer exists")?;
                    (main, label.unwrap_or(ws.repo_name()).to_string())
                }
                Some((to, path)) => {
                    let checked = repo.checkout_worktree(path, *to, &fetch);
                    // The fetch may have moved origin/<default>, and the checkout
                    // may have taken over a spare (even if it failed after).
                    self.refill_spare(ws_id, false);
                    (checked?.0, branch.unwrap_or_default().to_string())
                }
                None => {
                    let base = ws.row.default_branch.as_deref()
                        .or_else(|| local_base.as_deref()?.strip_prefix("origin/"))
                        .unwrap_or("HEAD");
                    let first = opts.title.as_deref().or(label).map(String::from).unwrap_or_else(|| format!("tab-{tab_id}"));
                    let first = first.lines().next().unwrap_or_default().to_string();
                    let mut slug = slugify(&first, 40);
                    if slug.is_empty() {
                        slug = format!("tab-{tab_id}");
                    }
                    let wt = repo.create_edit_worktree(base, &settings.branch_prefix, &slug);
                    self.refill_spare(ws_id, false);
                    let wt = wt?;
                    if base == "HEAD" && !wt.head.is_empty() {
                        local_base = Some(wt.head.clone());
                    }
                    (wt, first)
                }
            };
            let title = opts.title.clone().unwrap_or(title);

            let session = tmux::session_name(ws_id, &tab_id);
            let row = TabRow {
                id: tab_id.clone(),
                workspace_id: ws_id.to_string(),
                title,
                worktree: wt.path,
                branch: wt.branch,
                tmux_session: session,
                position: ws.tabs.iter().map(|t| t.row.position).max().unwrap_or(0) + 1,
                harness,
                agent_session: None,
                local_base,
            };
            let worktree = &row.worktree;
            let env = tab_env(&ws.row, &row, &host);
            let mut setup = None;
            let command = if let Some(name) = row.harness.as_deref() {
                let h = kitchen_harness::get_or_err(name)?;
                let first_message = match opts.task.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                    Some(task) => {
                        let skill = settings.planning_skill.trim();
                        let invoke = if skill.is_empty() { String::new() } else { h.invoke_skill(skill) };
                        Some(plan::planning_prompt(&invoke, task, &row.plan_file()))
                    }
                    None => prompt.map(String::from),
                };
                let (cmd, prompt_setup) = agent_command(&host, &row, "", first_message.as_deref());
                setup = prompt_setup;
                Some(cmd)
            } else {
                opts.command.clone()
            };
            Tmux::new(&host).new_session_with_setup(&row.tmux_session, worktree, &env, command.as_deref(), setup.as_deref())
                .with_context(|| match row.branch.as_deref().filter(|_| !opts.main_checkout) {
                    Some(branch) => format!("Checkout kept at {worktree}; reopen with kitchenctl tab new --branch {}", shell_quote(branch)),
                    None => format!("Could not open a terminal in {worktree}"),
                })?;
            self.fresh_sessions.lock().unwrap().insert(tab_id.clone());
            self.db().insert_tab(&row)?;
            Ok(row)
        })();
        self.clear_pending(ws_id, &tab_id);
        let row = result?;
        {
            let mut st = self.state();
            if let Some(w) = st.workspaces.iter_mut().find(|w| w.row.id == ws_id) {
                w.tabs.push(Tab { row: row.clone(), unread: false, agent_state: None });
            }
        }
        self.tabs_changed();
        if focus {
            self.select_tab(&row.id);
        }
        self.repaint();
        Ok(row)
    }

    /// Act on a ⌘-clicked terminal link of `tab_id`.
    pub fn open_link(self: &Arc<Self>, tab_id: &str, link: Link) {
        let tab_id = tab_id.to_string();
        match link {
            Link::File(f) => self.spawn("open link", move |engine| {
                let (ws, tab) = engine.find_tab(&tab_id).context("the tab is gone")?;
                let host = ws.host();
                let path = file_link_path(&host, &tab.row.worktree, &f.path)?;
                let path = path.trim_end_matches('/');
                if host.is_dir(path) {
                    // The folder view lists the worktree's files only.
                    let wt = tab.row.worktree.trim_end_matches('/');
                    if path != wt && !path.starts_with(&format!("{wt}/")) {
                        bail!("{path} is a folder outside the worktree");
                    }
                    // A trailing `/` tells the viewer to browse the folder.
                    engine.push_ui(UiCommand::OpenViewer { tab_id, path: Some(format!("{path}/")), line: None, diff: None });
                    return Ok(());
                }
                // A relative path not under the worktree root: the worktree's
                // file whose path ends with it, nearest the root.
                let path = if host.exists(path) {
                    path.to_string()
                } else if is_searchable(&f.path) {
                    let wt = tab.row.worktree.trim_end_matches('/');
                    let matches = Repo::new(&host, wt).find_by_suffix(wt, f.path.trim_start_matches("./"))?;
                    let m = closest(&matches).with_context(|| format!("no such file {}", f.path))?;
                    format!("{wt}/{m}")
                } else {
                    bail!("no such file {path}");
                };
                engine.push_ui(UiCommand::OpenViewer { tab_id, path: Some(path), line: f.line, diff: None });
                Ok(())
            }),
            // Opened on this Mac, devbox tabs included.
            Link::Url(url) => self.spawn("open url", move |_| {
                let status = std::process::Command::new("open").arg(&url).status()?;
                if !status.success() {
                    bail!("open {url} failed");
                }
                Ok(())
            }),
        }
    }

    /// Re-open of a branch tab: move its worktree forward to the
    /// (re-fetched) branch, keep the session, and refresh the viewer if HEAD
    /// moved.
    fn reopen_tab(self: &Arc<Self>, ws: &Workspace, tab: &Tab, to: Checkout, fetch: &[String], opts: &NewTab) -> Result<TabRow> {
        let (wt, moved) = Repo::new(&ws.host(), &ws.row.repo_path).with_spares(self.settings.large_repo_optimizations).checkout_worktree(&tab.row.worktree, to, fetch)?;
        self.refill_spare(&ws.row.id, false);
        if moved {
            self.push_ui(UiCommand::ReloadViewer { tab_id: tab.row.id.clone(), worktree: tab.row.worktree.clone() });
            self.toast(format!("{} updated to {}", tab.row.title, &wt.head[..wt.head.len().min(10)]));
        }
        if opts.focus.unwrap_or(true) {
            self.select_tab(&tab.row.id);
        }
        Ok(tab.row.clone())
    }

    /// The (worktree, base) `v` shows: `<repo>-<slug(name)>` for a rev, else
    /// the tab's worktree; the base is `v.at.base` or the tab's diff base.
    /// No I/O, so the UI uses it to look up its viewer cache. Every
    /// `ShowViewer` carries this value (never git's spelling of the path), so
    /// cache keys and menu rows match. None: no such tab, or a rev without a
    /// name.
    pub fn shown_by(&self, v: &View) -> Option<Shown> {
        let (ws, tab) = self.find_tab(&v.tab)?;
        let worktree = match &v.at.rev {
            Some(_) => {
                let name = v.at.name.as_deref().filter(|n| !n.is_empty())?;
                Repo::new(&ws.host(), &ws.row.repo_path).sibling_path(&slugify(name, 60))
            }
            None => tab.row.worktree.clone(),
        };
        Some((worktree, v.at.base.clone().unwrap_or_else(|| tab.diff_base(&ws))))
    }

    /// A spare refill is running (tests wait for it before cleaning up).
    #[cfg(test)]
    pub fn refilling_spares(&self) -> bool {
        self.opening.lock().unwrap().iter().any(|k| k.starts_with("spares:"))
    }

    /// A fresh number for a switch of a tab's viewer (later switches win).
    pub fn next_view_seq(&self) -> u64 {
        self.view_seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }

    /// Show `v` in its tab's viewer: `v.at.rev` checked out detached in the
    /// sibling worktree `<repo>-<name>` (taking over a spare when new), or the
    /// tab's own worktree. `seq` is the switch's number, taken by the UI when
    /// the row was picked; plugin calls pass None and get one here. Blocking;
    /// call from a background thread.
    pub fn view(self: &Arc<Self>, v: View, seq: Option<u64>) -> Result<()> {
        let seq = seq.unwrap_or_else(|| self.next_view_seq());
        let (ws, _) = self.find_tab(&v.tab).context("no such tab")?;
        let Some(rev) = v.at.rev.clone() else {
            let shown = self.shown_by(&v).context("no such tab")?;
            self.push_ui(UiCommand::ShowViewer { tab_id: v.tab, view: shown, seq, listing: None });
            return Ok(());
        };
        let shown = self.shown_by(&v).context("kitchen.view needs a name with a rev")?;
        let (_, listing) = self.checkout_view(&ws, &shown, &rev, &v.at)?;
        self.push_ui(UiCommand::ShowViewer { tab_id: v.tab, view: shown, seq, listing: Some(Box::new(listing)) });
        Ok(())
    }

    /// Check out the PR menu row `v` and list it, then have the UI load its
    /// viewer off screen (see [`UiCommand::WarmViewer`]). Blocking.
    pub fn warm_view(self: &Arc<Self>, v: View) {
        let Some(shown) = self.shown_by(&v) else { return };
        let listed = match (v.at.rev.clone(), self.find_tab(&v.tab)) {
            (Some(rev), Some((ws, _))) => self.checkout_view(&ws, &shown, &rev, &v.at).map(|(_, l)| Some(Box::new(l))),
            (None, _) => Ok(None),
            (_, None) => return,
        };
        match listed {
            Ok(listing) => self.push_ui(UiCommand::WarmViewer { tab_id: v.tab, view: shown, listing }),
            Err(e) => {
                log::warn!("warming {}: {e:#}", shown.0);
                self.push_ui(UiCommand::WarmFailed { tab_id: v.tab, view: shown });
            }
        }
    }

    /// A view the UI already shows from its cache: fetch and check out its rev
    /// again, and rebuild its viewers only if HEAD moved. No-op without a rev.
    /// (A failure is toasted by `spawn`; the cached view stays up.)
    pub fn refresh_view(self: &Arc<Self>, v: View) -> Result<()> {
        let (Some(rev), Some((ws, _))) = (v.at.rev.clone(), self.find_tab(&v.tab)) else { return Ok(()) };
        let Some(shown) = self.shown_by(&v) else { return Ok(()) };
        if self.checkout_view(&ws, &shown, &rev, &v.at)?.0 {
            self.push_ui(UiCommand::ReloadViewer { tab_id: v.tab, worktree: shown.0 });
        }
        Ok(())
    }

    /// Check `rev` out detached at `shown`'s worktree beside `ws`'s repo,
    /// after any other checkout of that path finished, and list it against
    /// `shown`'s base in the same round trip. Whether HEAD moved, and the
    /// listing.
    fn checkout_view(self: &Arc<Self>, ws: &Workspace, shown: &Shown, rev: &str, at: &ViewAt) -> Result<(bool, (Listing, ListingMemo))> {
        let (path, base) = (shown.0.as_str(), shown.1.as_str());
        let key = format!("open:{}:{path}", ws.row.id);
        // A refresh, or the same row picked twice: wait for it, then this
        // checkout is quick and its caller still shows its own view.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !self.opening.lock().unwrap().insert(key.clone()) {
            ensure!(std::time::Instant::now() < deadline, "{path} is still being opened");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _guard = OpeningGuard { engine: self, key };
        let host = ws.host();
        let have: Vec<(String, String)> = at.have.iter().map(|h| (h.rev.clone(), h.commit.clone())).collect();
        let checked = Repo::new(&host, &ws.row.repo_path).with_spares(self.settings.large_repo_optimizations).checkout_and_list(path, Checkout::Detached(rev), &at.fetch, &have, base, ListingMemo::tracked_only());
        // The checkout may have taken over a spare (even if it failed after).
        self.refill_spare(&ws.row.id, false);
        let (_, moved, listing, memo) = checked?;
        Ok((moved, (listing, memo)))
    }

    /// ⌥S: on a background thread, read the tab's PR list and checked-out
    /// branch, then emit `views` with the tab's command ctx plus `viewer` (the
    /// viewer's context), `prs` and `branch`. Whether some plugin listens (the
    /// menu then waits for an answer).
    pub fn ask_views(self: &Arc<Self>, tab_id: &str, viewer: serde_json::Value) -> bool {
        if !self.plugins().is_some_and(|p| p.listens("views")) {
            return false;
        }
        let tab_id = tab_id.to_string();
        self.spawn("views", move |e| {
            // An unreadable list still asks: the plugin's answer ends the wait.
            let (prs, branch) = e.read_prs(&tab_id).unwrap_or_default();
            let mut ev = crate::plugins::command_context(e, &tab_id, Some(viewer));
            ev["prs"] = prs.into();
            ev["branch"] = branch.into();
            if let Some(p) = e.plugins() {
                p.emit("views", ev);
            }
            Ok(())
        });
        true
    }

    /// The tab's PR list (its non-blank lines, trimmed; none without the
    /// file) and the branch checked out in its worktree (None when detached),
    /// in one round trip on its host. Blocking.
    fn read_prs(&self, tab_id: &str) -> Result<(Vec<String>, Option<String>)> {
        let (ws, tab) = self.find_tab(tab_id).context("no such tab")?;
        let script = format!(
            "cat {} 2>/dev/null; printf '\\036'; git -C {} symbolic-ref --short -q HEAD || true",
            shell_quote(&tab.row.prs_file()),
            shell_quote(&tab.row.worktree)
        );
        let out = ws.host().sh_ok(&script, None)?;
        let (list, branch) = out.split_once('\u{1e}').unwrap_or((&out, ""));
        let prs = list.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
        Ok((prs, Some(branch.trim().to_string()).filter(|b| !b.is_empty())))
    }

    /// Replace `set.tab`'s PR menu (`kitchen.views`), resolving what each row
    /// shows. The tab is looked up again under the lock that stores the menu,
    /// so a menu can't outlive its tab.
    pub fn set_views(&self, set: ViewSet) -> Result<()> {
        let rows: Vec<MenuRow> = set
            .entries
            .into_iter()
            .filter_map(|e| {
                let shown = self.shown_by(&View { tab: set.tab.clone(), at: e.view.clone() })?;
                Some((e, shown))
            })
            .collect();
        let mut st = self.state();
        ensure!(st.workspaces.iter().any(|w| w.tabs.iter().any(|t| t.row.id == set.tab)), "no such tab: {}", set.tab);
        st.views.insert(set.tab, Arc::new(rows));
        drop(st);
        self.repaint();
        Ok(())
    }

    /// The tab's PR menu, if a plugin has filled it.
    pub fn views_of(&self, tab_id: &str) -> Option<Arc<Vec<MenuRow>>> {
        self.state().views.get(tab_id).cloned()
    }

    /// The UI put `worktree` on screen in `tab_id`'s viewer.
    pub fn set_shown(&self, tab_id: &str, worktree: &str) {
        self.state().shown.insert(tab_id.to_string(), worktree.to_string());
    }

    /// The worktrees of `ws`'s repo that a viewer may be reading, whatever
    /// their tab: each tab's open PRs (its menu's rows the UI keeps checked
    /// out and loaded, see `KitchenApp::warm_views`) and what its viewer
    /// shows. prune-worktrees leaves them alone (`worktree.list` marks them
    /// `viewed`). A merged or closed PR's checkout goes when it is off screen.
    pub fn viewed_worktrees(&self, ws: &Workspace) -> HashSet<String> {
        let st = self.state();
        let host = ws.host();
        let tabs = st.workspaces.iter().filter(|w| w.host() == host && w.row.repo_path == ws.row.repo_path).flat_map(|w| &w.tabs);
        let mut out = HashSet::new();
        for t in tabs {
            let menu = st.views.get(&t.row.id).into_iter().flat_map(|m| m.iter());
            let open = menu.filter(|(e, _)| e.view.rev.is_some() && !matches!(e.state, Some(PrState::Merged | PrState::Closed)));
            out.extend(open.map(|(_, s)| s.0.clone()));
            out.extend(st.shown.get(&t.row.id).cloned());
        }
        out
    }

    pub fn select_tab(&self, tab_id: &str) {
        let mut ws_id = None;
        {
            let mut st = self.state();
            for w in st.workspaces.iter_mut() {
                if let Some(t) = w.tabs.iter_mut().find(|t| t.row.id == tab_id) {
                    t.unread = false;
                    w.selected_tab = Some(tab_id.to_string());
                    ws_id = Some(w.row.id.clone());
                }
            }
            if let Some(id) = &ws_id {
                st.selected = Some(id.clone());
            }
        }
        if let Some(ws) = ws_id {
            let db = self.db();
            let _ = db.set_setting(&format!("selected_tab:{ws}"), tab_id);
            let _ = db.set_setting("selected_workspace", &ws);
            let _ = db.mark_notifications_read(Some(tab_id));
        }
        self.repaint();
    }

    /// Clear the unread dot on every tab of workspace `ws_id` (all
    /// workspaces when `None`) and mark their notifications read.
    pub fn mark_read(&self, ws_id: Option<&str>) -> Result<()> {
        let tabs: Vec<String> = {
            let mut st = self.state();
            if let Some(id) = ws_id {
                ensure!(st.workspaces.iter().any(|w| w.row.id == id), "no such workspace");
            }
            st.workspaces
                .iter_mut()
                .filter(|w| ws_id.is_none_or(|id| w.row.id == id))
                .flat_map(|w| w.tabs.iter_mut())
                .map(|t| {
                    t.unread = false;
                    t.row.id.clone()
                })
                .collect()
        };
        let db = self.db();
        match ws_id {
            Some(_) => tabs.iter().try_for_each(|t| db.mark_notifications_read(Some(t)))?,
            None => db.mark_notifications_read(None)?,
        }
        self.repaint();
        Ok(())
    }

    /// Cmd+<n>: focus the n-th (1-based) tab of the selected workspace.
    pub fn select_tab_index(&self, n: usize) {
        let id = self.selected_workspace().and_then(|w| w.tabs.get(n.wrapping_sub(1)).map(|t| t.row.id.clone()));
        if let Some(id) = id {
            self.select_tab(&id);
        }
    }

    /// ⌘9: focus the selected workspace's rightmost tab.
    pub fn select_last_tab(&self) {
        let id = self.selected_workspace().and_then(|w| w.tabs.last().map(|t| t.row.id.clone()));
        if let Some(id) = id {
            self.select_tab(&id);
        }
    }

    /// ⌘H / ⌘L: previous / next tab of the selected workspace, wrapping.
    pub fn cycle_tab(&self, delta: isize) {
        let Some(ws) = self.selected_workspace() else { return };
        let n = ws.tabs.len();
        if n == 0 {
            return;
        }
        let cur = ws.selected().and_then(|t| ws.tabs.iter().position(|x| x.row.id == t.row.id)).unwrap_or(0);
        let next = ws.tabs[((cur as isize + delta).rem_euclid(n as isize)) as usize].row.id.clone();
        self.select_tab(&next);
    }

    /// Tab strip drag: move tab `id` to insertion slot `to` (0..=len, in its
    /// workspace's current order), then persist every tab's position.
    pub fn move_tab(self: &Arc<Self>, id: &str, to: usize) -> Result<()> {
        let order = {
            let mut st = self.state();
            let w = st.workspaces.iter_mut().find(|w| w.tabs.iter().any(|t| t.row.id == id)).context("no such tab")?;
            let from = w.tabs.iter().position(|t| t.row.id == id).context("no such tab")?;
            let tab = w.tabs.remove(from);
            w.tabs.insert(if to > from { to - 1 } else { to }.min(w.tabs.len()), tab);
            for (i, t) in w.tabs.iter_mut().enumerate() {
                t.row.position = i as i64;
            }
            w.tabs.iter().map(|t| (t.row.id.clone(), t.row.position)).collect::<Vec<_>>()
        };
        self.repaint();
        self.db().reorder_tabs(&order)?;
        self.tabs_changed();
        Ok(())
    }

    pub fn rename_tab(self: &Arc<Self>, tab_id: &str, title: &str) -> Result<()> {
        let row = {
            let mut st = self.state();
            let t = st
                .workspaces
                .iter_mut()
                .flat_map(|w| w.tabs.iter_mut())
                .find(|t| t.row.id == tab_id)
                .context("no such tab")?;
            t.row.title = title.to_string();
            t.row.clone()
        };
        self.db().update_tab(&row)?;
        self.tabs_changed();
        Ok(())
    }

    /// Close a tab: end its tmux session. The worktree stays on disk (it may
    /// hold unpushed work); remove it with `kitchenctl worktree remove`.
    pub fn close_tab(self: &Arc<Self>, tab_id: &str) -> Result<()> {
        let (ws, tab) = self.find_tab(tab_id).context("no such tab")?;
        let _ = Tmux::new(&ws.host()).kill_session(&tab.row.tmux_session);
        self.db().delete_tab(tab_id)?;
        self.closed.lock().unwrap().push(tab.row.clone());
        let mut st = self.state();
        if let Some(w) = st.workspaces.iter_mut().find(|w| w.row.id == ws.row.id) {
            let idx = w.tabs.iter().position(|t| t.row.id == tab_id).unwrap_or(0);
            w.tabs.retain(|t| t.row.id != tab_id);
            if w.selected_tab.as_deref() == Some(tab_id) {
                w.selected_tab = w.tabs.get(idx.min(w.tabs.len().saturating_sub(1))).map(|t| t.row.id.clone());
            }
        }
        st.views.remove(tab_id);
        st.shown.remove(tab_id);
        drop(st);
        self.tabs_changed();
        self.repaint();
        Ok(())
    }

    /// ⌘⇧T: bring back the workspace's most recently closed tab, in its old
    /// place: a new tmux session in its worktree, the agent resuming its
    /// conversation. Blocking; call from a background thread.
    pub fn reopen_closed_tab(self: &Arc<Self>, ws_id: &str) -> Result<()> {
        let ws = self.workspace(ws_id).context("no such workspace")?;
        let row = self.take_closed(&ws).context("no closed tab to reopen")?;
        let host = ws.host();
        if !host.is_dir(&row.worktree) {
            bail!("the worktree of {} is gone ({})", row.title, row.worktree);
        }
        if row.worktree == ws.row.repo_path {
            Repo::new(&host, &row.worktree).exclude_metadata()?;
        }
        let command = self.revive_command(&host, &row);
        let env = tab_env(&ws.row, &row, &host);
        self.set_pending(ws_id, PendingTab { id: row.id.clone(), title: row.title.clone(), focus: true });
        let started = Tmux::new(&host).new_session_with_setup(&row.tmux_session, &row.worktree, &env, command.as_deref(), None);
        self.clear_pending(ws_id, &row.id);
        if let Err(e) = started {
            self.closed.lock().unwrap().push(row);
            return Err(e);
        }
        self.fresh_sessions.lock().unwrap().insert(row.id.clone());
        self.restore_tab(row)
    }

    /// Pop the workspace's newest closed tab, skipping edit tabs whose
    /// worktree a tab has open again (read tabs share the main checkout).
    fn take_closed(&self, ws: &Workspace) -> Option<TabRow> {
        let mut closed = self.closed.lock().unwrap();
        loop {
            let i = closed.iter().rposition(|t| t.workspace_id == ws.row.id)?;
            let tab = Tab { row: closed.remove(i), unread: false, agent_state: None };
            if tab.in_main_checkout(ws) || !ws.tabs.iter().any(|t| t.row.worktree == tab.row.worktree) {
                return Some(tab.row);
            }
        }
    }

    /// Put a closed tab back where it was in the tab strip and select it.
    fn restore_tab(self: &Arc<Self>, row: TabRow) -> Result<()> {
        self.db().insert_tab(&row)?;
        let mut st = self.state();
        if let Some(w) = st.workspaces.iter_mut().find(|w| w.row.id == row.workspace_id) {
            let at = w.tabs.iter().position(|t| t.row.position > row.position).unwrap_or(w.tabs.len());
            w.tabs.insert(at, Tab { row: row.clone(), unread: false, agent_state: None });
        }
        drop(st);
        self.tabs_changed();
        self.select_tab(&row.id);
        Ok(())
    }

    // ================================================================ tab mirror

    /// Start writing tab mirrors (app startup): every host's now, then after
    /// each change. Engines that never call this (tests) never write one.
    pub fn start_tab_mirror(self: &Arc<Self>) {
        self.mirror_on.store(true, Ordering::Relaxed);
        self.tabs_changed();
    }

    /// The tabs changed: rewrite every host's mirror (`tabs.json` beside the
    /// kitchen socket there, read by `kitchenctl` while the app is away) that
    /// now reads differently. Each host is written on its own thread
    /// (`opening` key `mirror:<host>`), so an unreachable devbox delays only
    /// its own; a change during a write sets `mirror:<host>:again` and the
    /// thread writes once more from a fresh snapshot. The thread checks
    /// `:again` and releases its key under one lock, so no change slips in
    /// between and is lost. Cheap on the caller's thread.
    pub fn tabs_changed(self: &Arc<Self>) {
        if !self.mirror_on.load(Ordering::Relaxed) {
            return;
        }
        let mut hosts = vec![Host::Local];
        for host in self.state().workspaces.iter().map(|w| w.host()) {
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
        for host in self.mirror_sent.lock().unwrap().keys() {
            if !hosts.contains(host) {
                hosts.push(host.clone());
            }
        }
        for host in hosts {
            let key = format!("mirror:{}", host.label());
            let again = format!("{key}:again");
            {
                let mut opening = self.opening.lock().unwrap();
                if !opening.insert(key.clone()) {
                    opening.insert(again);
                    continue;
                }
            }
            let me = self.clone();
            std::thread::Builder::new()
                .name("tab mirror".into())
                .spawn(move || {
                    // Releases the key if mirror_host panics.
                    let mut guard = OpeningGuard { engine: &me, key: key.clone() };
                    loop {
                        me.mirror_host(&host);
                        let mut opening = me.opening.lock().unwrap();
                        if opening.remove(&again) {
                            continue;
                        }
                        opening.remove(&key);
                        guard.disarm();
                        break;
                    }
                })
                .expect("spawn thread");
        }
    }

    /// The relay to `host` (re)connected: write its mirror even if unchanged,
    /// since the box may have lost it or missed a failed write.
    pub fn resend_tabs(self: &Arc<Self>, host: &Host) {
        self.mirror_sent.lock().unwrap().remove(host);
        self.tabs_changed();
    }

    /// Write `host`'s mirror if it differs from the last one written there.
    fn mirror_host(&self, host: &Host) {
        let bytes = match serde_json::to_vec(&self.tabs_mirror(host)) {
            Ok(b) => b,
            Err(e) => return log::warn!("{}: tab mirror: {e}", host.label()),
        };
        if self.mirror_sent.lock().unwrap().get(host) == Some(&bytes) {
            return;
        }
        match write_tabs_mirror(host, &bytes) {
            Ok(()) => {
                self.mirror_sent.lock().unwrap().insert(host.clone(), bytes);
            }
            Err(e) => log::warn!("{}: tab mirror: {e:#}", host.label()),
        }
    }

    /// `host`'s mirror as it should read now: its workspaces as
    /// [`Self::workspace_info`] lists them (keeping their sidebar `index`),
    /// with `selected`, `unread` and `agent_state` blanked, since the mirror is
    /// only rewritten on structural changes.
    fn tabs_mirror(&self, host: &Host) -> Vec<WorkspaceInfo> {
        let mut all = self.workspace_info();
        all.retain(|w| Host::parse(&w.host) == *host);
        for w in &mut all {
            w.selected = false;
            for t in &mut w.tabs {
                t.selected = false;
                t.unread = false;
                t.agent_state = None;
            }
        }
        all
    }

    /// (host, tmux session) for a tab.
    pub fn tab_target(&self, tab_id: &str) -> Result<(Host, String)> {
        let (ws, tab) = self.find_tab(tab_id).context("no such tab")?;
        Ok((ws.host(), tab.row.tmux_session))
    }

    pub fn send_text(&self, tab_id: &str, text: &str, enter: bool) -> Result<()> {
        let (host, session) = self.tab_target(tab_id)?;
        Tmux::new(&host).send_text(&session, text, enter)
    }

    pub fn send_keys(&self, tab_id: &str, keys: &[&str]) -> Result<()> {
        let (host, session) = self.tab_target(tab_id)?;
        Tmux::new(&host).send_keys(&session, keys)
    }

    pub fn read_screen(&self, tab_id: &str, scrollback: Option<u32>) -> Result<String> {
        let (host, session) = self.tab_target(tab_id)?;
        Tmux::new(&host).capture(&session, scrollback)
    }

    /// Make sure a tab's tmux session exists, recreating a dead one (the
    /// host restarted, e.g. a devbox resumed from pause) in the same worktree
    /// with its agent resuming its conversation. Returns false when the
    /// worktree itself is gone.
    pub fn ensure_session(&self, tab_id: &str) -> Result<bool> {
        if self.fresh_sessions.lock().unwrap().remove(tab_id) {
            return Ok(true); // created moments ago by create_tab
        }
        let (ws, tab) = self.find_tab(tab_id).context("no such tab")?;
        let host = ws.host();
        if tab.in_main_checkout(&ws) && host.is_dir(&tab.row.worktree) {
            Repo::new(&host, &tab.row.worktree).exclude_metadata()?;
        }
        let env = tab_env(&ws.row, &tab.row, &host);
        let command = self.revive_command(&host, &tab.row);
        Tmux::new(&host).ensure_session(&tab.row.tmux_session, &tab.row.worktree, &env, command.as_deref())
    }

    /// [`resume_command`], once a devbox runs this build's kitchenctl; a
    /// harness this build doesn't have is toasted, and the tab comes back as a
    /// plain shell.
    fn revive_command(&self, host: &Host, row: &TabRow) -> Option<String> {
        if let Some(name) = row.harness.as_deref().filter(|h| kitchen_harness::get(h).is_none()) {
            self.toast_err(format!("{}: no harness {name} in this build; started a shell", row.title));
        }
        let command = resume_command(host, row)?;
        if let Err(e) = self.wait_bootstrapped(host) {
            self.toast_err(format!("{}: {e}; attaching without starting an agent", row.title));
            return None;
        }
        Some(command)
    }

    fn wait_bootstrapped(&self, host: &Host) -> Result<()> {
        if host.is_local() {
            return Ok(());
        }
        self.await_setup(host)
    }

    fn await_setup(&self, host: &Host) -> Result<()> {
        let (done, cv) = &self.bootstrapped;
        let (results, _) = cv.wait_timeout_while(done.lock().unwrap(), BOOTSTRAP_WAIT, |d| !matches!(d.get(host), Some(Some(_)))).unwrap();
        match results.get(host).and_then(Option::as_ref) {
            Some(Ok(_)) => Ok(()),
            Some(Err(e)) => bail!("{}: {e}", host.label()),
            None => bail!("{} setup timed out; retry workspace setup", host.label()),
        }
    }

    /// The tab's agent reported its session (any harness's hooks): the one
    /// a revived tab resumes.
    pub fn set_agent_session(&self, tab_id: &str, session: &str) -> Result<()> {
        {
            let mut st = self.state();
            let tab = st.workspaces.iter_mut().flat_map(|w| w.tabs.iter_mut()).find(|t| t.row.id == tab_id).context("no such tab")?;
            if tab.row.agent_session.as_deref() == Some(session) {
                return Ok(());
            }
            tab.row.agent_session = Some(session.to_string());
        }
        self.db().set_tab_agent_session(tab_id, session)
    }

    // ================================================================ notifications

    /// Record a notification, badge the tab, and raise a macOS banner.
    pub fn notify(&self, ws_id: Option<&str>, tab_id: Option<&str>, title: &str, body: &str) -> Result<i64> {
        let id = self.db().add_notification(ws_id, tab_id, title, body)?;
        if let Some(tab) = tab_id {
            let selected = self.selected_workspace().and_then(|w| w.selected().map(|t| t.row.id.clone()));
            if selected.as_deref() != Some(tab) || !self.ctx.input(|i| i.focused) {
                let mut st = self.state();
                if let Some(t) = st.workspaces.iter_mut().flat_map(|w| w.tabs.iter_mut()).find(|t| t.row.id == tab) {
                    t.unread = true;
                }
            }
        }
        crate::notify::post(id, title, body, tab_id);
        self.toast(format!("{title}: {body}"));
        Ok(id)
    }

    // ================================================================ agent state

    /// The tab's agent reports `state` (`tab.agent_state`, from its hooks).
    /// Idle raises "agent finished" through [`Engine::notify`] (banner, plus
    /// the unread dot when the tab is not on screen), every time: Stop fires
    /// once per turn, and the watcher may have idled the tab silently before
    /// it. NeedsYou raises "agent needs you" unless the tab already needs you
    /// (PreToolUse and Notification can both fire for one prompt). Working
    /// raises nothing.
    pub fn report_agent_state(&self, tab_id: &str, state: AgentState) -> Result<()> {
        let (prev, ws_id, body) = {
            let mut st = self.state();
            let (ws, tab) = st
                .workspaces
                .iter_mut()
                .find_map(|w| {
                    let id = w.row.id.clone();
                    w.tabs.iter_mut().find(|t| t.row.id == tab_id).map(|t| (id, t))
                })
                .context("no such tab")?;
            let prev = tab.agent_state.map(|(s, _)| s);
            tab.agent_state = Some((state, std::time::Instant::now()));
            // What the hooks sent as `basename "$PWD"`.
            let body = tab.row.worktree.trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_string();
            (prev, ws, body)
        };
        match state {
            AgentState::Idle => self.notify(Some(&ws_id), Some(tab_id), "agent finished", &body).map(|_| ()),
            AgentState::NeedsYou if prev != Some(AgentState::NeedsYou) => {
                self.notify(Some(&ws_id), Some(tab_id), "agent needs you", &body).map(|_| ())
            }
            _ => {
                if prev != Some(state) {
                    self.repaint();
                }
                Ok(())
            }
        }
    }

    /// The watcher moves `tab_id` to `to` (Idle or Working), silently: no
    /// banner, no dot (William interrupted it, or it exited; or it is working
    /// after all). Skipped when the tab's state is no longer `seen`, the one
    /// the watcher looked at: a hook reported since.
    fn settle_agent(&self, tab_id: &str, seen: Option<(AgentState, std::time::Instant)>, to: AgentState) {
        let mut st = self.state();
        let Some(tab) = st.workspaces.iter_mut().flat_map(|w| w.tabs.iter_mut()).find(|t| t.row.id == tab_id) else { return };
        if tab.agent_state != seen {
            return;
        }
        tab.agent_state = Some((to, std::time::Instant::now()));
        drop(st);
        self.repaint();
    }

    /// Start the agent watcher, one thread for the app's life. Every
    /// [`AGENT_POLL_SECS`] it looks at the panes of the agent tabs that
    /// [`watch`] could act on, one [`Tmux::window_activity`] round trip per
    /// host, hosts one after another, and settles each tab by its verdict. A
    /// host it can't reach is left alone for [`AGENT_HOST_RETRY`], so a dead
    /// devbox delays the others by ssh's ConnectTimeout only that often.
    pub fn watch_agents(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::Builder::new()
            .name("agent watch".into())
            .spawn(move || {
                // Tabs whose pane printed at the last look.
                let mut printing: HashSet<String> = HashSet::new();
                let mut retry_at: HashMap<Host, std::time::Instant> = HashMap::new();
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(AGENT_POLL_SECS));
                    for (host, tabs) in me.watched_tabs() {
                        if retry_at.get(&host).is_some_and(|at| std::time::Instant::now() < *at) {
                            continue;
                        }
                        let (now, seen) = match Tmux::new(&host).window_activity() {
                            Ok(found) => found,
                            // An unreachable host doesn't mean its agents stopped.
                            Err(e) => {
                                log::debug!("agent watch on {}: {e:#}", host.label());
                                retry_at.insert(host, std::time::Instant::now() + AGENT_HOST_RETRY);
                                continue;
                            }
                        };
                        for (tab_id, session, state, quiet) in tabs {
                            let gap = seen.get(&session).map(|at| now.saturating_sub(*at));
                            let typed = me.typed_secs_ago(&tab_id).is_some_and(|ago| ago < AGENT_TYPED_SECS);
                            let (verdict, prints) = watch(state.map(|(s, at)| (s, at.elapsed())), gap, printing.contains(&tab_id), typed, quiet);
                            if prints {
                                printing.insert(tab_id.clone());
                            } else {
                                printing.remove(&tab_id);
                            }
                            match verdict {
                                Watch::Idle => me.settle_agent(&tab_id, state, AgentState::Idle),
                                Watch::Working => me.settle_agent(&tab_id, state, AgentState::Working),
                                Watch::Leave => {}
                            }
                        }
                    }
                }
            })
            .expect("spawn thread");
    }

    /// The terminal showing `tab_id` reports William's input to `clock`; the
    /// agent watcher discounts the output it causes.
    pub fn watch_input(&self, tab_id: &str, clock: InputClock) {
        self.input_clocks.lock().unwrap().insert(tab_id.to_string(), clock);
    }

    /// Whole seconds since William last sent `tab_id`'s terminal input; None
    /// if he hasn't since it attached.
    fn typed_secs_ago(&self, tab_id: &str) -> Option<u64> {
        let at = self.input_clocks.lock().unwrap().get(tab_id)?.load(std::sync::atomic::Ordering::Relaxed);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
        (at > 0).then(|| now.saturating_sub(at) / 1000)
    }

    /// The tabs [`watch`] could act on, by host: (tab id, tmux session, its
    /// agent state, its quiet threshold). Those whose agent works, is idle or never reported; not
    /// those that need you, nor tabs without an agent.
    fn watched_tabs(&self) -> Vec<(Host, Vec<(String, String, Option<(AgentState, std::time::Instant)>, u64)>)> {
        let mut by_host: Vec<(Host, Vec<_>)> = Vec::new();
        for ws in &self.state().workspaces {
            let host = ws.host();
            for t in &ws.tabs {
                if !t.row.has_agent() || matches!(t.agent_state, Some((AgentState::NeedsYou, _))) {
                    continue;
                }
                let quiet_idle = t.row.harness.as_deref().and_then(kitchen_harness::get).is_none_or(|h| h.manifest.quiet_idle);
                let quiet = if quiet_idle { AGENT_QUIET_SECS } else { AGENT_QUIET_SECS * 10 };
                let tab = (t.row.id.clone(), t.row.tmux_session.clone(), t.agent_state, quiet);
                match by_host.iter_mut().find(|(h, _)| *h == host) {
                    Some((_, tabs)) => tabs.push(tab),
                    None => by_host.push((host.clone(), vec![tab])),
                }
            }
        }
        by_host
    }

    // ================================================================ plans

    pub fn plan_comments(&self, tab_id: &str) -> Result<Vec<PlanComment>> {
        self.db().plan_comments(tab_id)
    }

    pub fn add_plan_comment(&self, tab_id: &str, plan_path: &str, line: i64, end_line: Option<i64>, quote: &str, body: &str) -> Result<i64> {
        let id = self.db().add_plan_comment(tab_id, plan_path, line, end_line, quote, body)?;
        self.repaint();
        Ok(id)
    }

    /// The comments that show on the tab's current plan (none without a
    /// plan). Blocking: reads the host.
    pub fn current_plan_comments(&self, tab_id: &str) -> Result<Vec<PlanComment>> {
        let (ws, tab) = self.find_tab(tab_id).context("no such tab")?;
        let Some(doc) = plan::current_plan(&ws.host(), &tab.row.worktree, tab_id) else {
            return Ok(Vec::new());
        };
        Ok(self.plan_comments(tab_id)?.into_iter().filter(|c| plan::shows_on(c, &doc)).collect())
    }

    /// Send every open comment on the plan at `plan_path` to the tab's agent
    /// as one message.
    pub fn send_plan_feedback(&self, tab_id: &str, plan_path: &str) -> Result<usize> {
        let comments = self.plan_comments(tab_id)?;
        let open: Vec<&PlanComment> =
            comments.iter().filter(|c| c.state == "open" && c.plan_path.as_deref() == Some(plan_path)).collect();
        if open.is_empty() {
            bail!("no open plan comments to send");
        }
        let (ws, tab) = self.find_tab(tab_id).context("no such tab")?;
        ensure!(tab.row.has_agent(), "This is a shell tab. Plan comments remain saved locally.");
        let host = ws.host();
        let tmux = Tmux::new(&host);
        ensure!(tmux.agent_running(&tab.row.tmux_session)?, "The agent isn't running. Plan comments remain saved locally.");
        let msg = plan::feedback_message(plan_path, &open);
        tmux.send_text(&tab.row.tmux_session, &msg, true)?;
        let db = self.db();
        for c in &open {
            db.set_plan_comment_state(c.id, "sent")?;
        }
        drop(db);
        self.repaint();
        Ok(open.len())
    }

    pub fn resolve_plan_comment(&self, id: i64) -> Result<()> {
        if !self.db().set_plan_comment_state(id, "resolved")? {
            bail!("no plan comment {id}");
        }
        self.repaint();
        Ok(())
    }
}

/// The command that starts a tab's agent (`kitchenctl harness start <name>
/// <resume>` on the tab's host), plus a setup snippet that writes its first
/// message to a file (run in the same host round trip as the tmux session).
/// The file is the tab's own: read tabs share the main checkout's `.kitchen/`.
fn agent_command(host: &Host, row: &TabRow, resume: &str, first_message: Option<&str>) -> (String, Option<String>) {
    let harness = row.harness.as_deref().unwrap_or_default();
    let mut cmd = format!("{} harness start {}", kitchen_core::bootstrap::kitchenctl_sh(host), shell_quote(harness));
    if !resume.is_empty() {
        cmd = format!("{cmd} {resume}");
    }
    let Some(message) = first_message else {
        return (cmd, None);
    };
    let dir = format!("{}/{}", row.worktree, plan::KITCHEN_DIR);
    let path = shell_quote(&format!("{dir}/prompt-{}.md", new_id()));
    let setup = format!("mkdir -p {} && printf %s {} > {path}", shell_quote(&dir), shell_quote(message));
    (format!("{cmd} --prompt-file {path}"), Some(setup))
}

/// Appended to a prompt sent from another tab: where that tab's files are,
/// and how to message it.
pub fn handoff_note(from: &TabRow) -> String {
    format!(
        "\n\n(Sent from kitchen tab \"{}\" (id {}), worktree {}{}. Its plan, if it has one, is {}. \
         To message that tab: `kitchenctl tab send --tab {} --enter \"...\"`.)",
        from.title,
        from.id,
        from.worktree,
        from.branch.as_deref().map(|b| format!(", branch {b}")).unwrap_or_default(),
        from.plan_file(),
        from.id,
    )
}

/// What a recreated tab session runs: an agent tab's harness resuming the
/// session it last reported, or (none reported, e.g. a tab from before the
/// report) the newest conversation in its worktree. Nothing for other tabs,
/// nor for a harness this build doesn't have.
fn resume_command(host: &Host, row: &TabRow) -> Option<String> {
    kitchen_harness::get(row.harness.as_deref()?)?;
    let resume = match &row.agent_session {
        Some(id) => format!("--resume {}", shell_quote(id)),
        None => "--continue".to_string(),
    };
    Some(agent_command(host, row, &resume, None).0)
}

/// Where a printed path points: `~/…` expanded on the host, absolute as-is,
/// anything else under `worktree`.
fn file_link_path(host: &Host, worktree: &str, path: &str) -> Result<String> {
    if path.starts_with("~/") {
        return host.expand_home(path);
    }
    if path.starts_with('/') {
        return Ok(path.to_string());
    }
    Ok(format!("{worktree}/{}", path.trim_start_matches("./")))
}

/// A printed path worth searching the worktree for: relative, not `~/` or
/// `../` (those name one place), not a folder.
fn is_searchable(path: &str) -> bool {
    !path.starts_with(['/', '~']) && !path.starts_with("../") && !path.ends_with('/')
}

/// The match nearest the worktree root: fewest components, then by name.
fn closest(matches: &[String]) -> Option<&String> {
    matches.iter().min_by_key(|m| (m.matches('/').count(), m.as_str()))
}

/// Where `group` sits in a sidebar order of `groups` (sorted by group): the
/// insertion slots it may use.
pub fn group_range(groups: impl Iterator<Item = WorkspaceGroup>, group: WorkspaceGroup) -> std::ops::Range<usize> {
    let (mut before, mut within) = (0, 0);
    for g in groups {
        if g < group {
            before += 1;
        } else if g == group {
            within += 1;
        }
    }
    before..before + within
}

fn tab_infos(w: &Workspace) -> Vec<TabInfo> {
    let sel = w.selected().map(|t| t.row.id.clone());
    w.tabs
        .iter()
        .enumerate()
        .map(|(i, t)| TabInfo {
            id: t.row.id.clone(),
            index: i + 1,
            title: t.row.title.clone(),
            worktree: t.row.worktree.clone(),
            branch: t.row.branch.clone(),
            tmux_session: t.row.tmux_session.clone(),
            selected: sel.as_deref() == Some(&t.row.id),
            plan_file: t.row.plan_file(),
            unread: t.unread,
            agent_state: t.agent_state.map(|(s, _)| s),
            harness: t.row.harness.clone(),
        })
        .collect()
}

/// `path`, or `path-2`, `path-3`… — the first that does not exist yet.
fn unique_path(host: &Host, path: &str) -> String {
    if !host.exists(path) {
        return path.to_string();
    }
    (2..100).map(|n| format!("{path}-{n}")).find(|p| !host.exists(p)).unwrap_or_else(|| format!("{path}-{}", new_id()))
}

/// Write `bytes` as `host`'s tab mirror in one round trip: `umask 077`,
/// `mkdir -p`, then `cat` to a temporary file and `mv` it over `tabs.json`, so
/// a reader never sees half a file. The mac's goes beside this app's socket
/// (a test kitchen's beside its own); a devbox's beside its relay's socket.
fn write_tabs_mirror(host: &Host, bytes: &[u8]) -> Result<()> {
    let path = match host {
        Host::Local => shell_quote(&kitchen_proto::tabs_mirror_path(&kitchen_proto::default_socket_path()).display().to_string()),
        Host::Ssh(_) => "\"$HOME/.kitchen/tabs.json\"".to_string(),
    };
    let script = format!(r#"umask 077; f={path}; mkdir -p "$(dirname "$f")" && cat > "$f.tmp" && mv -f "$f.tmp" "$f""#);
    host.run_with_stdin(&["sh", "-c", &script], None, Some(bytes))?.into_result("write tab mirror")?;
    Ok(())
}

/// Local tabs point kitchenctl at this app's socket explicitly (it differs
/// from the default when the app runs with `KITCHEN_STATE_DIR`). Devbox tabs
/// use the relay's default socket there.
fn local_socket_env(host: &Host) -> Option<(String, String)> {
    host.is_local()
        .then(|| (kitchen_proto::ENV_SOCKET.to_string(), kitchen_proto::default_socket_path().display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A view checks its rev out beside the repo (once) and points the tab's
    /// viewer there, numbered so later switches win; without a rev, back at
    /// the tab's own worktree. A refresh only reloads when HEAD moved.
    #[test]
    fn view_checks_out_a_rev_beside_the_repo() {
        let repo = crate::test_util::TestRepo::new("echo 1 > a");
        repo.sh("git checkout -qb pr && echo 2 > a && git commit -qam pr && git checkout -q main");
        let (_ctx, engine) = crate::test_util::engine("local", &repo.path(), &["t"]);
        let at = |rev: Option<&str>| ViewAt { rev: rev.map(String::from), name: Some("kitchen-pr-7".into()), base: Some("main".into()), ..Default::default() };
        let view = |rev: Option<&str>| View { tab: "t".into(), at: at(rev) };
        let shown = |e: &Engine| -> Vec<(Shown, u64)> {
            e.take_ui_commands()
                .into_iter()
                .filter_map(|c| match c {
                    UiCommand::ShowViewer { tab_id, view, seq, .. } if tab_id == "t" => Some((view, seq)),
                    _ => None,
                })
                .collect()
        };
        engine.view(view(Some("pr")), None).unwrap();
        let cmds = engine.take_ui_commands();
        let listed = cmds.iter().find_map(|c| match c {
            UiCommand::ShowViewer { listing: Some(l), .. } => Some(l.0.changed.iter().map(|c| c.path.clone()).collect::<Vec<_>>()),
            _ => None,
        });
        assert_eq!(listed, Some(vec!["a".to_string()]), "listed by the checkout: {cmds:?}");
        engine.view(view(Some("pr")), None).unwrap();
        let got = shown(&engine);
        let ((wt, base), first) = got[0].clone();
        assert_eq!(got.len(), 1);
        assert!(wt.ends_with("-kitchen-pr-7") && base == "main", "{wt} {base}");
        assert_eq!(Some((wt.clone(), base)), engine.shown_by(&view(Some("pr"))), "the cache key the UI computes");
        assert_eq!(std::fs::read_to_string(format!("{wt}/a")).unwrap(), "2\n");
        engine.view(view(Some("pr")), Some(first + 10)).unwrap();
        assert_eq!(shown(&engine), vec![((wt.clone(), "main".into()), first + 10)], "the same worktree again, with the caller's number");
        assert!(engine.next_view_seq() > first, "numbers only go up");

        // A refresh of an unchanged rev pushes nothing; once it moved, a reload.
        engine.refresh_view(view(Some("pr"))).unwrap();
        assert!(engine.take_ui_commands().is_empty());
        repo.sh("git checkout -q pr && echo 3 > a && git commit -qam pr2 && git checkout -q main");
        engine.refresh_view(view(Some("pr"))).unwrap();
        let cmds = engine.take_ui_commands();
        assert!(matches!(&cmds[..], [UiCommand::ReloadViewer { tab_id, worktree }] if tab_id == "t" && *worktree == wt), "{cmds:?}");
        engine.refresh_view(view(None)).unwrap();
        assert!(engine.take_ui_commands().is_empty(), "nothing to refresh without a rev");
        // The rev already names the commit GitHub reports: no fetch (this one
        // could never succeed), and nothing moved.
        let head = String::from_utf8(std::process::Command::new("git").args(["-C", &repo.path(), "rev-parse", "pr"]).output().unwrap().stdout).unwrap();
        let have = vec![Have { rev: "pr".into(), commit: head.trim().into() }];
        let unfetchable = View { tab: "t".into(), at: ViewAt { fetch: vec!["+refs/nope:refs/nope".into()], have, ..at(Some("pr")) } };
        engine.refresh_view(unfetchable).unwrap();
        assert!(engine.take_ui_commands().is_empty());

        engine.view(View { tab: "t".into(), at: ViewAt::default() }, None).unwrap();
        assert_eq!(shown(&engine)[0].0, (repo.path(), "origin/main".into()));
        let nameless = View { tab: "t".into(), at: ViewAt { name: None, ..at(Some("pr")) } };
        assert_eq!(engine.shown_by(&nameless), None);
        assert!(engine.view(nameless, None).is_err(), "a rev needs a name");
        crate::test_util::remove_siblings(&engine, &repo);
    }

    /// `kitchen.views` rows resolve to what they show; a closed tab's menu goes.
    #[test]
    fn set_views_resolves_what_each_entry_shows() {
        let (_ctx, engine) = crate::test_util::engine("local", "/r/repo", &["t", "u"]);
        let set: ViewSet = serde_json::from_value(serde_json::json!({
            "tab": "t",
            "entries": [
                { "section": "main ← a", "label": "#7 a", "view": { "rev": "refs/kitchen/pr/7", "name": "kitchen-pr-7", "fetch": {}, "base": "origin/main" } },
                { "section": "main ← a", "label": "#8 b", "detail": "live", "view": { "base": "origin/a" } },
                { "label": "#9", "view": {} },
            ],
        }))
        .unwrap();
        assert!(set.entries[0].view.fetch.is_empty(), "an empty Lua table is an empty list");
        engine.set_views(set).unwrap();
        let menu = engine.views_of("t").unwrap();
        let shows: Vec<Shown> = menu.iter().map(|(_, s)| s.clone()).collect();
        assert_eq!(
            shows,
            vec![
                ("/r/repo-kitchen-pr-7".into(), "origin/main".into()),
                ("/r/repo".into(), "origin/a".into()),
                ("/r/repo".into(), "origin/main".into()),
            ]
        );
        let empty: ViewSet = serde_json::from_value(serde_json::json!({ "tab": "t", "entries": {} })).unwrap();
        engine.set_views(empty).unwrap();
        let again = engine.views_of("t").unwrap();
        assert!(again.is_empty() && !Arc::ptr_eq(&menu, &again), "a new menu, told apart by its Arc");
        assert!(engine.set_views(ViewSet { tab: "nope".into(), entries: vec![] }).is_err());
        engine.close_tab("t").unwrap();
        assert!(engine.views_of("t").is_none(), "the menu goes with its tab");
    }

    /// ⌥S reads the tab's PR list and checked-out branch on its host.
    #[test]
    fn read_prs_reads_the_list_and_branch() {
        let repo = crate::test_util::TestRepo::new("echo 1 > a");
        let (_ctx, engine) = crate::test_util::engine("local", &repo.path(), &["t"]);
        assert_eq!(engine.read_prs("t").unwrap(), (vec![], Some("main".into())), "no list yet");
        repo.sh("mkdir -p .kitchen/tabs/t && printf '12\\n\\n  #13 \\n' > .kitchen/tabs/t/prs");
        assert_eq!(engine.read_prs("t").unwrap(), (vec!["12".into(), "#13".into()], Some("main".into())));
        repo.sh("git checkout -q --detach");
        assert_eq!(engine.read_prs("t").unwrap().1, None, "detached: no branch, and no error");
    }

    #[test]
    fn file_link_paths() {
        let home = std::env::var("HOME").unwrap();
        let wt = "/w/repo-x";
        for (path, want) in [
            ("aster/foo.py", format!("{wt}/aster/foo.py")),
            ("./aster/foo.py", format!("{wt}/aster/foo.py")),
            ("../other/a.rs", format!("{wt}/../other/a.rs")),
            ("/home/dev/agi/a.rs", "/home/dev/agi/a.rs".to_string()),
            ("~/x.lua", format!("{home}/x.lua")),
        ] {
            assert_eq!(file_link_path(&Host::Local, wt, path).unwrap(), want, "path={path:?}");
        }
    }

    #[test]
    fn link_search() {
        let paths = |ps: &[&str]| ps.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        assert_eq!(closest(&paths(&["a/b/x.md", "z/x.md", "c/x.md"])).unwrap(), "c/x.md");
        assert_eq!(closest(&[]), None);
        for p in ["x.md", "./a/x.md", "a/x.md"] {
            assert!(is_searchable(p), "{p:?}");
        }
        for p in ["/a/x", "~/x", "../x", "dir/"] {
            assert!(!is_searchable(p), "{p:?}");
        }
    }

    #[test]
    fn auto_uses_the_hosts_agent_but_never_discards_a_handoff() {
        let engine = engine_with(&["w"]);
        *engine.default_harness.lock().unwrap() = "auto".into();
        let host = Host::Ssh("fixture".into());
        let mut tools = kitchen_core::bootstrap::Tools { git: true, tmux: true, harnesses: vec![] };
        engine.bootstrapped.0.lock().unwrap().insert(host.clone(), Some(Ok(tools.clone())));
        assert_eq!(engine.preflight(&host, &NewTab::default()).unwrap(), None);
        let handoff = NewTab { prompt: Some("do work".into()), focus: Some(false), ..Default::default() };
        assert!(engine.preflight(&host, &handoff).is_err());
        tools.harnesses.push("opencode".into());
        engine.bootstrapped.0.lock().unwrap().insert(host.clone(), Some(Ok(tools)));
        assert_eq!(engine.preflight(&host, &handoff).unwrap().as_deref(), Some("opencode"));
        assert_eq!(engine.ask_settings(&host).default_harness, "opencode");
        assert_eq!(engine.preflight(&host, &NewTab { no_agent: true, ..Default::default() }).unwrap(), None);
    }

    /// A closed tab comes back in its old place; one whose worktree a tab
    /// has open again is skipped (unless it is a read tab); other workspaces'
    /// closed tabs stay put.
    #[test]
    fn closed_tabs_come_back_in_place() {
        let e = engine_with(&["w", "v"]);
        let tab = |id: &str, ws: &str, position| TabRow {
            id: id.into(),
            workspace_id: ws.into(),
            title: id.into(),
            worktree: format!("/r-{id}"),
            branch: None,
            tmux_session: format!("kt-test-reopen-{id}"),
            position,
            harness: Some("claude".into()),
            agent_session: None,
            local_base: None,
        };
        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            e.restore_tab(tab(id, "w", i as i64)).unwrap();
        }
        e.restore_tab(tab("x", "v", 0)).unwrap();
        let tabs = |e: &Engine, ws: &str| e.workspace(ws).unwrap().tabs.iter().map(|t| t.row.id.clone()).collect::<Vec<_>>();
        e.close_tab("a").unwrap();
        e.close_tab("b").unwrap();
        e.close_tab("x").unwrap();
        assert_eq!(tabs(&e, "w"), ["c"]);

        let ws = e.workspace("w").unwrap();
        let b = e.take_closed(&ws).unwrap();
        assert_eq!(b.id, "b", "newest first, this workspace only");
        e.restore_tab(b).unwrap();
        assert_eq!(tabs(&e, "w"), ["b", "c"]);
        assert_eq!(e.selected_workspace().unwrap().selected().unwrap().row.id, "b");
        assert_eq!(e.db().tabs("w").unwrap().iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["b", "c"], "the order survives a restart");

        // `a`'s worktree is open again in another tab: nothing left to reopen.
        e.restore_tab(TabRow { worktree: "/r-a".into(), ..tab("a2", "w", 5) }).unwrap();
        assert!(e.take_closed(&e.workspace("w").unwrap()).is_none());
        assert_eq!(e.take_closed(&e.workspace("v").unwrap()).unwrap().id, "x");

        // Read tabs share the main checkout: one comes back while another is open.
        e.restore_tab(TabRow { worktree: "/r".into(), ..tab("r1", "w", 6) }).unwrap();
        e.restore_tab(TabRow { worktree: "/r".into(), ..tab("r2", "w", 7) }).unwrap();
        e.close_tab("r2").unwrap();
        assert_eq!(e.take_closed(&e.workspace("w").unwrap()).unwrap().id, "r2");
    }

    #[test]
    fn move_tabs() {
        let e = engine_with(&["w"]);
        for (i, id) in ["a", "b", "c", "d"].iter().enumerate() {
            let row = TabRow { id: id.to_string(), workspace_id: "w".into(), title: id.to_string(), worktree: format!("/r-{id}"), branch: None, tmux_session: format!("kt-test-move-{id}"), position: i as i64, harness: None, agent_session: None, local_base: None };
            e.restore_tab(row).unwrap();
        }
        let tabs = |e: &Engine| e.workspace("w").unwrap().tabs.iter().map(|t| t.row.id.clone()).collect::<Vec<_>>();
        e.move_tab("a", 3).unwrap();
        assert_eq!(tabs(&e), ["b", "c", "a", "d"]);
        e.move_tab("d", 0).unwrap();
        assert_eq!(tabs(&e), ["d", "b", "c", "a"]);
        e.move_tab("b", 4).unwrap();
        assert_eq!(tabs(&e), ["d", "c", "a", "b"]);
        assert_eq!(e.db().tabs("w").unwrap().iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["d", "c", "a", "b"], "the order survives a restart");
    }

    /// A revived agent tab resumes the session its agent last reported
    /// (kept across restarts), else its worktree's newest conversation;
    /// other tabs come back as a plain shell.
    #[test]
    fn revived_tabs_resume_their_agent() {
        let e = engine_with(&["w"]);
        let row = TabRow {
            id: "a".into(),
            workspace_id: "w".into(),
            title: "a".into(),
            worktree: "/r-a".into(),
            branch: None,
            tmux_session: "kt-test-resume-a".into(),
            position: 0,
            harness: Some("claude".into()),
            agent_session: None,
            local_base: None,
        };
        e.restore_tab(row.clone()).unwrap();
        let command = |e: &Engine| resume_command(&Host::Local, &e.find_tab("a").unwrap().1.row).unwrap();
        assert!(command(&e).ends_with(" harness start claude --continue"), "{}", command(&e));

        e.set_agent_session("a", "0b7e-41").unwrap();
        assert!(command(&e).ends_with(" harness start claude --resume 0b7e-41"), "{}", command(&e));
        assert_eq!(e.db().tabs("w").unwrap()[0].agent_session.as_deref(), Some("0b7e-41"));

        assert_eq!(resume_command(&Host::Local, &TabRow { harness: None, ..row.clone() }), None);
        assert_eq!(resume_command(&Host::Local, &TabRow { harness: Some("gone".into()), ..row }), None, "a harness this build lacks");
        let devbox = Host::Ssh("box".into());
        assert!(resume_command(&devbox, &e.find_tab("a").unwrap().1.row).unwrap().starts_with("\"$HOME/.kitchen/bin/kitchenctl\" harness start claude"));
    }

    /// Switching the global harness applies at once, is saved to
    /// settings.toml, and answers ⌘⇧A in tabs without an agent; an unknown
    /// name changes nothing.
    #[test]
    fn switching_the_global_harness_applies_at_once_and_is_saved() {
        let e = engine_with(&["w"]);
        assert_eq!(e.default_harness(), "auto");
        e.set_default_harness("opencode").unwrap();
        assert_eq!(e.default_harness(), "opencode");
        assert_eq!(Settings::load(&e.settings_path).0.default_harness, "opencode");
        assert_eq!(e.ask_settings(&Host::Local).default_harness, "opencode");
        assert!(e.set_default_harness("nope").is_err());
        assert_eq!(e.default_harness(), "opencode");
        let _ = std::fs::remove_dir_all(e.settings_path.parent().unwrap());
    }

    /// An SSH agent waits for its matching CLI or an installation error; the Mac never waits.
    #[test]
    fn a_devbox_tab_waits_for_its_bootstrap() {
        let e = engine_with(&["w"]);
        let start = std::time::Instant::now();
        e.wait_bootstrapped(&Host::Local).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        let box_host = Host::Ssh("box".into());
        let e2 = e.clone();
        let waiter = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            e2.wait_bootstrapped(&Host::Ssh("box".into())).unwrap();
            start.elapsed()
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        {
            let (done, cv) = &e.bootstrapped;
            done.lock().unwrap().insert(box_host.clone(), Some(Ok(Default::default())));
            cv.notify_all();
        }
        assert!(waiter.join().unwrap() < BOOTSTRAP_WAIT, "woken by the bootstrap");
        let start = std::time::Instant::now();
        e.wait_bootstrapped(&box_host).unwrap();
        e.bootstrapped.0.lock().unwrap().insert(box_host.clone(), Some(Err("install failed".into())));
        assert!(e.wait_bootstrapped(&box_host).unwrap_err().to_string().contains("install failed"));
        assert!(start.elapsed() < std::time::Duration::from_secs(1), "already bootstrapped");
    }

    /// A tab's agent starts on its first message from a per-tab file
    /// (start.sh removes it once read).
    #[test]
    fn agent_command_writes_the_prompt_file() {
        let row = TabRow {
            id: "a".into(),
            workspace_id: "w".into(),
            title: "a".into(),
            worktree: "/r-a".into(),
            branch: None,
            tmux_session: "s".into(),
            position: 0,
            harness: Some("claude".into()),
            agent_session: None,
            local_base: None,
        };
        let (cmd, setup) = agent_command(&Host::Local, &row, "", None);
        assert!(cmd.ends_with(" harness start claude") && setup.is_none(), "{cmd}");
        let file = |message: &str| {
            let (cmd, setup) = agent_command(&Host::Local, &row, "", Some(message));
            let setup = setup.unwrap();
            let file = setup.rsplit("> ").next().unwrap().to_string();
            assert!(file.starts_with("/r-a/.kitchen/prompt-") && file.ends_with(".md"), "{setup}");
            assert!(cmd.ends_with(&format!(" harness start claude --prompt-file {file}")), "{cmd}");
            (setup, file)
        };
        let (setup, first) = file("it's x");
        assert!(setup.contains(r"'it'\''s x'"), "{setup}");
        assert_ne!(file("y").1, first, "a file per tab");

        let from = TabRow {
            id: "p1".into(),
            workspace_id: "w".into(),
            title: "plan".into(),
            worktree: "/r-plan".into(),
            branch: Some("william/plan".into()),
            tmux_session: "s".into(),
            position: 0,
            harness: Some("claude".into()),
            agent_session: None,
            local_base: None,
        };
        let note = handoff_note(&from);
        assert!(note.contains("worktree /r-plan, branch william/plan") && note.contains("/r-plan/.kitchen/tabs/p1/plan.md"), "{note}");
        assert!(note.contains("kitchenctl tab send --tab p1"), "{note}");
    }

    #[test]
    fn main_checkout_tabs() {
        let ws = engine_with(&["w"]).workspace("w").unwrap();
        let tab = |worktree: &str| Tab {
            row: TabRow {
                id: "t".into(),
                workspace_id: "w".into(),
                title: "t".into(),
                worktree: worktree.into(),
                branch: None,
                tmux_session: "s".into(),
                position: 0,
                harness: Some("claude".into()),
                agent_session: None,
                local_base: None,
            },
            unread: false,
            agent_state: None,
        };
        // (the repo is /r)
        assert!(tab("/r").in_main_checkout(&ws) && tab("/private/r/").in_main_checkout(&ws));
        assert!(!tab("/other/r").in_main_checkout(&ws));
        assert!(!tab("/r-fix").in_main_checkout(&ws));
    }

    /// Marking a workspace read clears its tabs' dots and notifications,
    /// leaving other workspaces' alone; `None` clears them all.
    #[test]
    fn mark_read() {
        let e = engine_with(&["w", "v"]);
        for (id, ws) in [("a", "w"), ("b", "w"), ("x", "v")] {
            let row = TabRow { id: id.into(), workspace_id: ws.into(), title: id.into(), worktree: format!("/r-{id}"), branch: None, tmux_session: format!("kt-test-read-{id}"), position: 0, harness: Some("claude".into()), agent_session: None, local_base: None };
            e.restore_tab(row).unwrap();
            e.db().add_notification(Some(ws), Some(id), "done", "").unwrap();
        }
        e.state().workspaces.iter_mut().flat_map(|w| w.tabs.iter_mut()).for_each(|t| t.unread = true);
        let unread = |e: &Engine, ws: &str| e.workspace(ws).unwrap().tabs.iter().filter(|t| t.unread).count();

        e.mark_read(Some("w")).unwrap();
        assert_eq!((unread(&e, "w"), unread(&e, "v")), (0, 1));
        let left: Vec<_> = e.db().notifications(true, 50).unwrap().into_iter().map(|n| n.tab_id).collect();
        assert_eq!(left, [Some("x".to_string())]);
        assert!(e.mark_read(Some("nope")).is_err());

        e.mark_read(None).unwrap();
        assert_eq!(unread(&e, "v"), 0);
        assert!(e.db().notifications(true, 50).unwrap().is_empty());
    }

    /// A reported Idle always notifies (Stop fires once per turn); a repeated
    /// NeedsYou doesn't; Working never does. Unread follows the banner.
    #[test]
    fn agent_state_notifies_on_idle_and_needs_you() {
        let e = engine_with(&["w"]);
        for id in ["a", "b"] {
            // (restoring selects the tab: b ends up selected, a not)
            e.restore_tab(TabRow { id: id.into(), workspace_id: "w".into(), title: id.into(), worktree: format!("/r-{id}"), branch: None, tmux_session: format!("kt-test-state-{id}"), position: 0, harness: Some("claude".into()), agent_session: None, local_base: None }).unwrap();
        }
        let banners = |e: &Engine| e.db().notifications(false, 50).unwrap().len();
        let state = |e: &Engine| e.workspace("w").unwrap().tab("a").unwrap().agent_state.map(|(s, _)| s);

        e.report_agent_state("a", AgentState::Working).unwrap();
        assert_eq!((banners(&e), state(&e)), (0, Some(AgentState::Working)));
        e.report_agent_state("a", AgentState::Idle).unwrap();
        assert_eq!(banners(&e), 1);
        assert!(e.workspace("w").unwrap().tab("a").unwrap().unread);
        let n = e.db().notifications(false, 50).unwrap().remove(0);
        assert_eq!((n.title.as_str(), n.body.as_str()), ("agent finished", "r-a"));
        e.report_agent_state("a", AgentState::Idle).unwrap();
        assert_eq!(banners(&e), 2, "every Stop notifies");
        e.report_agent_state("a", AgentState::NeedsYou).unwrap();
        e.report_agent_state("a", AgentState::NeedsYou).unwrap();
        assert_eq!(banners(&e), 3, "one banner per prompt");
        let infos = tab_infos(&e.workspace("w").unwrap());
        assert_eq!(infos.iter().map(|t| t.agent_state).collect::<Vec<_>>(), [Some(AgentState::NeedsYou), None]);
        assert!(e.report_agent_state("nope", AgentState::Idle).is_err());
    }

    /// The watcher settles a tab silently (no banner, no dot), and only from
    /// the state it looked at: a newer report wins.
    #[test]
    fn watcher_settles_silently() {
        let e = engine_with(&["w"]);
        for id in ["a", "b"] {
            e.restore_tab(TabRow { id: id.into(), workspace_id: "w".into(), title: id.into(), worktree: format!("/r-{id}"), branch: None, tmux_session: format!("kt-test-quiet-{id}"), position: 0, harness: Some("claude".into()), agent_session: None, local_base: None }).unwrap();
        }
        let agent = |e: &Engine| e.workspace("w").unwrap().tab("a").unwrap().agent_state;
        let banners = |e: &Engine| e.db().notifications(false, 50).unwrap().len();

        e.settle_agent("a", None, AgentState::Working);
        assert_eq!(agent(&e).map(|(s, _)| s), Some(AgentState::Working), "never reported, printing");
        let first = agent(&e);
        std::thread::sleep(std::time::Duration::from_millis(2));
        e.report_agent_state("a", AgentState::Working).unwrap();
        e.settle_agent("a", first, AgentState::Idle);
        assert_eq!(agent(&e).map(|(s, _)| s), Some(AgentState::Working), "a newer report wins");
        e.settle_agent("a", agent(&e), AgentState::Idle);
        assert_eq!((agent(&e).map(|(s, _)| s), banners(&e)), (Some(AgentState::Idle), 0));
        assert!(!e.workspace("w").unwrap().tab("a").unwrap().unread);
        e.settle_agent("a", agent(&e), AgentState::Working);
        assert_eq!((agent(&e).map(|(s, _)| s), banners(&e)), (Some(AgentState::Working), 0), "working after all");
        e.report_agent_state("a", AgentState::Idle).unwrap();
        assert_eq!(banners(&e), 1, "Stop after a silent change still notifies");
        // Only agent tabs that don't need you are watched.
        e.report_agent_state("b", AgentState::NeedsYou).unwrap();
        let watched: Vec<_> = e.watched_tabs().into_iter().flat_map(|(_, tabs)| tabs).map(|(id, _, _, _)| id).collect();
        assert_eq!(watched, ["a"]);
        // William's input, as the terminal records it.
        assert_eq!(e.typed_secs_ago("a"), None, "no terminal attached");
        let clock = crate::terminal::InputClock::default();
        e.watch_input("a", clock.clone());
        assert_eq!(e.typed_secs_ago("a"), None, "attached, nothing typed");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        clock.store(now - 3_500, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(e.typed_secs_ago("a"), Some(3));
    }

    /// The watcher's verdicts. `ago(s)`: a report `s` seconds old.
    #[test]
    fn watch_verdicts() {
        let ago = std::time::Duration::from_secs;
        let (working, idle, needs) = (AgentState::Working, AgentState::Idle, AgentState::NeedsYou);
        // Working: idle once reported and quiet for AGENT_QUIET_SECS.
        assert_eq!(watch(Some((working, ago(60))), Some(20), false, false, AGENT_QUIET_SECS), (Watch::Idle, false));
        assert_eq!(watch(Some((working, ago(60))), Some(19), false, false, AGENT_QUIET_SECS), (Watch::Leave, false));
        // A harness that reports idle itself: only after ten times as long.
        assert_eq!(watch(Some((working, ago(60))), Some(30), false, false, AGENT_QUIET_SECS * 10), (Watch::Leave, false));
        assert_eq!(watch(Some((working, ago(300))), Some(200), false, false, AGENT_QUIET_SECS * 10), (Watch::Idle, false));
        assert_eq!(watch(Some((working, ago(10))), Some(30), false, false, AGENT_QUIET_SECS), (Watch::Leave, false), "a fresh report");
        assert_eq!(watch(Some((working, ago(60))), Some(1), true, false, AGENT_QUIET_SECS), (Watch::Leave, true));
        // Idle or never reported: working once it prints at two looks in a row.
        assert_eq!(watch(Some((idle, ago(60))), Some(1), false, false, AGENT_QUIET_SECS), (Watch::Leave, true), "one burst: a redraw");
        assert_eq!(watch(Some((idle, ago(60))), Some(4), true, false, AGENT_QUIET_SECS), (Watch::Working, true));
        assert_eq!(watch(Some((idle, ago(60))), Some(5), true, false, AGENT_QUIET_SECS), (Watch::Leave, false), "older than a poll: the same burst");
        assert_eq!(watch(None, Some(0), true, false, AGENT_QUIET_SECS), (Watch::Working, true), "never reported (old hooks, or since a restart)");
        assert_eq!(watch(Some((idle, ago(3))), Some(0), true, false, AGENT_QUIET_SECS), (Watch::Leave, false), "the last lines drawn as Stop fires");
        // Needs you: left alone, printing or not.
        assert_eq!(watch(Some((needs, ago(60))), Some(0), true, false, AGENT_QUIET_SECS).0, Watch::Leave);
        assert_eq!(watch(Some((needs, ago(60))), Some(600), false, false, AGENT_QUIET_SECS).0, Watch::Leave);
        // A session tmux doesn't list (or a failed listing) is unknown, not quiet.
        assert_eq!(watch(Some((working, ago(60))), None, true, false, AGENT_QUIET_SECS), (Watch::Leave, false));
        assert_eq!(watch(None, None, true, false, AGENT_QUIET_SECS), (Watch::Leave, false));
        // Output right after William's own input proves nothing: typing into
        // a prompt and deleting it again is not a turn.
        assert_eq!(watch(Some((idle, ago(60))), Some(0), true, true, AGENT_QUIET_SECS), (Watch::Leave, false));
        assert_eq!(watch(None, Some(0), true, true, AGENT_QUIET_SECS), (Watch::Leave, false));
        assert_eq!(watch(Some((working, ago(60))), Some(25), false, true, AGENT_QUIET_SECS), (Watch::Idle, false), "typing doesn't keep a quiet tab working");
    }

    fn engine_with(ids: &[&str]) -> Arc<Engine> {
        let db = Db::open_in_memory().unwrap();
        for (i, id) in ids.iter().enumerate() {
            db.insert_workspace(&WorkspaceRow {
                id: id.to_string(),
                name: id.to_string(),
                host: "local".into(),
                repo_path: "/r".into(),
                github_slug: None,
                default_branch: None,
                position: i as i64,
                pinned: false,
                service: false,
            })
            .unwrap();
        }
        Engine::new(egui::Context::default(), db).unwrap()
    }

    fn order(e: &Engine) -> Vec<String> {
        e.workspaces().into_iter().map(|w| w.row.id).collect()
    }

    #[test]
    fn move_and_pin_workspaces() {
        let e = engine_with(&["a", "b", "c", "d"]);
        e.move_workspace("a", 3).unwrap();
        assert_eq!(order(&e), ["b", "c", "a", "d"]);
        e.move_workspace("d", 0).unwrap();
        assert_eq!(order(&e), ["d", "b", "c", "a"]);

        e.set_workspace_pinned("c", true).unwrap();
        e.set_workspace_pinned("a", true).unwrap();
        assert_eq!(order(&e), ["c", "a", "d", "b"]);
        // An unpinned workspace can't be dragged above the pinned group,
        // and a pinned one can't leave it.
        e.move_workspace("b", 0).unwrap();
        assert_eq!(order(&e), ["c", "a", "b", "d"]);
        e.move_workspace("c", 4).unwrap();
        assert_eq!(order(&e), ["a", "c", "b", "d"]);
        e.set_workspace_pinned("a", false).unwrap();
        assert_eq!(order(&e), ["c", "a", "b", "d"]);

        // The order survives a restart.
        let rows = e.db().workspaces().unwrap();
        assert_eq!(rows.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(), ["c", "a", "b", "d"]);
        assert_eq!(rows.iter().map(|w| w.pinned).collect::<Vec<_>>(), [true, false, false, false]);
    }

    /// Services sit at the bottom: a workspace moved there goes last, drags
    /// keep it there, pinning takes it out, and moving it back puts it just
    /// above Services.
    #[test]
    fn service_workspaces_stay_at_the_bottom() {
        let e = engine_with(&["a", "b", "c", "d"]);
        e.set_workspace_pinned("d", true).unwrap();
        e.set_workspace_service("a", true).unwrap();
        e.set_workspace_service("b", true).unwrap();
        assert_eq!(order(&e), ["d", "c", "a", "b"]);
        e.move_workspace("b", 0).unwrap();
        assert_eq!(order(&e), ["d", "c", "b", "a"], "a service can't leave its group by dragging");
        e.move_workspace("c", 4).unwrap();
        assert_eq!(order(&e), ["d", "c", "b", "a"], "nor can a plain workspace drop among the services");
        e.set_workspace_service("b", false).unwrap();
        assert_eq!(order(&e), ["d", "c", "b", "a"]);
        e.set_workspace_pinned("a", true).unwrap();
        assert_eq!(order(&e), ["d", "a", "c", "b"]);
        let rows = e.db().workspaces().unwrap();
        assert_eq!(rows.iter().map(|w| (w.pinned, w.service)).collect::<Vec<_>>(), [(true, false), (true, false), (false, false), (false, false)]);
        e.set_workspace_service("d", true).unwrap();
        assert_eq!(e.db().workspaces().unwrap().last().map(|w| (w.id.clone(), w.pinned, w.service)), Some(("d".into(), false, true)), "a pinned workspace moved to services is unpinned");
    }

    /// Handles resolve through the shared resolver as they did before it.
    #[test]
    fn resolve_tab_unchanged_through_shared_resolver() {
        let (_ctx, e) = crate::test_util::engine("box", "/wt", &["a", "b"]);
        let none = Caller::default();
        assert_eq!(e.resolve_tab(Some("b"), None, &none).unwrap(), "b", "id");
        assert_eq!(e.resolve_tab(Some("tab:2"), None, &none).unwrap(), "b", "index");
        assert_eq!(e.resolve_tab(Some("a"), Some("w"), &none).unwrap(), "a", "title");
        assert_eq!(e.resolve_tab(None, None, &none).unwrap(), "a", "the selected (first) tab");
        let caller = Caller { workspace_id: Some("w".into()), tab_id: Some("b".into()) };
        assert_eq!(e.resolve_tab(None, None, &caller).unwrap(), "b", "the caller's tab");
        assert_eq!(e.resolve_workspace(Some("1"), &none).unwrap(), "w");
        assert_eq!(e.resolve_tab(Some("zzz"), None, &none).unwrap_err().to_string(), "no tab matches \"zzz\" in workspace w");
    }

    /// A host's mirror lists its own workspaces only, with their sidebar
    /// index, and nothing that goes stale between structural changes.
    #[test]
    fn tab_mirror_lists_only_the_hosts_tabs() {
        let (_ctx, e) = crate::test_util::engine("box", "/wt", &["a", "b"]);
        let mirror = e.tabs_mirror(&Host::Ssh("box".into()));
        assert_eq!(mirror.len(), 1);
        assert_eq!(mirror[0].index, 1);
        let tabs: Vec<_> = mirror[0].tabs.iter().map(|t| (t.id.as_str(), t.index)).collect();
        assert_eq!(tabs, [("a", 1), ("b", 2)]);
        assert!(e.tabs_mirror(&Host::Local).is_empty());
        assert!(e.tabs_mirror(&Host::Ssh("other".into())).is_empty());
    }

    #[test]
    fn tab_mirror_blanks_volatile_fields() {
        let (_ctx, e) = crate::test_util::engine("box", "/wt", &["a", "b"]);
        e.select_tab("b");
        e.report_agent_state("b", AgentState::Working).unwrap();
        let live = e.workspace_info();
        assert!(live[0].selected && live[0].tabs[1].selected && live[0].tabs[1].agent_state.is_some(), "{live:?}");
        let mirror = e.tabs_mirror(&Host::Ssh("box".into()));
        assert!(!mirror[0].selected);
        assert!(mirror[0].tabs.iter().all(|t| !t.selected && !t.unread && t.agent_state.is_none()), "{mirror:?}");
    }

    /// Only the app's startup turns mirroring on: a test engine's changes
    /// never write a mirror (to this mac, or over ssh to a made-up host).
    #[test]
    fn test_engines_never_write_mirrors() {
        let (_ctx, e) = crate::test_util::engine("box", "/wt", &["a"]);
        e.rename_tab("a", "renamed").unwrap();
        assert!(!e.opening.lock().unwrap().iter().any(|k| k.starts_with("mirror:")));
        assert!(e.mirror_sent.lock().unwrap().is_empty());
    }
}
