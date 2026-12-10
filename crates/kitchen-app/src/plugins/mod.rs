//! Plugins: neovim-style, hackable Lua (one state per plugin, each on its own
//! thread) plus external processes for heavy work. See docs/plugins.md.
//!
//! The UI never calls into Lua: it sends [`ToPlugin`] messages and reads
//! cached state (the [`Registry`] of commands/keymaps and the
//! [`decor::DecorStore`]). The host tracks everything a plugin registers, so
//! a reload (or crash) cleans up without the plugin's help.

pub mod conversation;
pub mod dashboard;
pub mod decor;
pub mod jobs;
pub mod keys;
mod lua;
pub mod procs;
pub mod timers;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use kitchen_core::util::content_hash;
use serde::{Deserialize, Serialize};

use crate::engine::Engine;
use conversation::{ConversationStore, PrView};
use dashboard::DashboardStore;
use decor::{DecorStore, FileKey};
use crate::keybindings::Binding;
use timers::{Fire, TimerSpec, TimerState, Timers};

/// The plugin API level this build implements.
pub const API_LEVEL: u32 = 21;
/// Events the kitchen hands to the plugins that listen (`kitchen.on`):
/// `open` (a link typed into ⌘⇧P, with the tab's command ctx), `comment`
/// (a viewer comment to post), `dashboard` (a workspace's dashboard was shown
/// or hidden), `views` (⌥S wants the tab's PR menu: the tab's command ctx
/// plus `prs`, the lines of its PR list, and `branch`, the one checked out),
/// `conversation` (a PR's description or comments were shown or hidden),
/// `react` (a reaction picked or a reaction pill clicked on a comment card),
/// `resolve` (x / u on a highlighted review thread).
pub const EMITTED: &[&str] = &["open", "comment", "dashboard", "views", "conversation", "react", "resolve"];
/// File text above this is not handed to plugins (`ev.text()` returns nil).
pub const MAX_TEXT: usize = 2 * 1024 * 1024;
/// Most held files replayed to a plugin after it reloads (the newest are kept).
const MAX_OPEN_FILES: usize = 64;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ------------------------------------------------------------------ manifest

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "api_one")]
    pub api: u32,
    /// File events only for these extensions (empty = every file).
    #[serde(default)]
    pub filetypes: Vec<String>,
    #[serde(default)]
    pub config: toml::Table,
}

fn api_one() -> u32 {
    1
}

impl Manifest {
    pub fn wants(&self, filetype: &str) -> bool {
        self.filetypes.is_empty() || self.filetypes.iter().any(|f| f == filetype)
    }
}

/// `~/.kitchen/plugins.toml`: `[name] enabled = false`, other keys override `config`.
fn user_overrides() -> toml::Table {
    let path = kitchen_proto::state_dir().join("plugins.toml");
    std::fs::read_to_string(path).ok().and_then(|s| s.parse::<toml::Table>().ok()).unwrap_or_default()
}

// ------------------------------------------------------------------ registry

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    Any,
    Viewer,
}

impl When {
    pub fn parse(s: &str) -> Result<When> {
        Ok(match s {
            "any" | "" => When::Any,
            "viewer" => When::Viewer,
            _ => bail!("unknown `when` {s:?} (any, viewer)"),
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandEntry {
    pub plugin: String,
    /// `<plugin>.<name>`.
    pub name: String,
    pub desc: String,
    /// May be run by requests that come from a devbox.
    pub remote: bool,
}

#[derive(Debug, Clone)]
pub struct ChordEntry {
    pub plugin: String,
    /// Always one press with cmd, alt or ctrl.
    pub chord: Binding,
    pub command: String,
    pub when: When,
}

#[derive(Debug, Clone)]
pub struct ViewerMap {
    pub plugin: String,
    /// Keys after the leader as written (`e` for `<leader>e`); the leader is
    /// put in front when merged, so changing it needs no plugin reload.
    pub keys: String,
    pub command: String,
}

/// A plugin answers viewer queries such as `gd` (definition) and `gr` (references).
#[derive(Debug, Clone)]
pub struct ProviderEntry {
    pub plugin: String,
    pub kind: String,
    /// Extensions it answers for (empty = the manifest's filetypes, or all).
    pub filetypes: Vec<String>,
}

/// Provider kinds the viewer asks for.
pub const PROVIDER_KINDS: &[&str] = &["definition", "references"];

/// Everything plugins registered, snapshotted for the UI.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    pub commands: Vec<CommandEntry>,
    pub chords: Vec<ChordEntry>,
    pub viewer_maps: Vec<ViewerMap>,
    pub providers: Vec<ProviderEntry>,
    /// (event, plugin) for each [`EMITTED`] event a plugin listens to.
    pub listeners: Vec<(String, String)>,
}

/// A place a provider points at. `path` is worktree-relative, or absolute
/// for files outside the worktree (e.g. installed packages).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Location {
    pub path: String,
    /// 1-based.
    pub line: usize,
    /// 1-based character of the raw line.
    #[serde(default = "one")]
    pub col: usize,
    /// Preview text (the viewer fills it in when missing).
    #[serde(default)]
    pub text: Option<String>,
}

fn one() -> usize {
    1
}

/// What `kitchen.pick` shows: a fuzzy picker over `items`.
#[derive(Debug, Clone, Deserialize)]
pub struct PickSpec {
    /// e.g. "Labels · #123"
    pub title: String,
    #[serde(default, deserialize_with = "decor::list_or_empty_table")]
    pub items: Vec<PickItem>,
}

/// One row of a plugin's picker.
#[derive(Debug, Clone, Deserialize)]
pub struct PickItem {
    /// What the query matches.
    pub label: String,
    /// Dimmed, right-aligned.
    #[serde(default)]
    pub detail: String,
    /// Draws a check before the label.
    #[serde(default)]
    pub checked: bool,
    /// "#rrggbb": a swatch before the label.
    #[serde(default)]
    pub color: Option<String>,
}

/// Where a `kitchen.pick`'s answer goes: which load of which plugin asked,
/// and its callback there. Held by the palette while the picker is up.
#[derive(Debug, Clone)]
pub struct PluginPick {
    pub plugin: String,
    pub generation: u64,
    pub callback: u64,
}

/// A provider's answer: `None` = "can't tell" (the viewer falls back to its
/// own search), `Some(vec![])` = "there is none".
pub type ProviderReply = Option<Vec<Location>>;
type ReplyFn = Box<dyn FnOnce(ProviderReply) + Send>;

// ------------------------------------------------------------------ messages

/// A file the viewer loaded (or reloaded after it changed on disk).
#[derive(Debug)]
pub struct FileEvent {
    pub key: FileKey,
    pub filetype: String,
    /// Content hash of `text` (see [`content_hash`]).
    pub version: String,
    pub text: Arc<str>,
    pub changed: bool,
    /// Re-sent after the plugin reloaded; the file may have changed since.
    pub replay: bool,
}

/// What a command sees about where it was run from.
pub fn command_context(engine: &Arc<Engine>, tab_id: &str, viewer: Option<serde_json::Value>) -> serde_json::Value {
    let found = engine.find_tab(tab_id);
    serde_json::json!({
        "workspace": found.as_ref().map(|(w, _)| w.row.id.clone()),
        "tab": found.as_ref().map(|(_, t)| t.row.id.clone()),
        "host": found.as_ref().map(|(w, _)| w.host().label().to_string()),
        "worktree": found.as_ref().map(|(_, t)| t.row.worktree.clone()),
        "viewer": viewer,
    })
}

/// Open `link` (a URL, or `owner/repo#12`) in tab `tab_id`, as Enter on a link
/// in ⌘⇧P does: the plugins' `open` handlers get it with the tab's command
/// ctx. For a PR link the github plugin loads the PR into the tab's viewer.
pub fn open_link(engine: &Arc<Engine>, tab_id: &str, link: &str) -> Result<()> {
    let link = link.trim();
    if !crate::ui::dialogs::is_link(link) {
        bail!("{link:?} is not a link (a URL, or owner/repo#12)");
    }
    let mut ev = command_context(engine, tab_id, None);
    ev["text"] = link.into();
    if !engine.plugins().is_some_and(|p| p.emit("open", ev)) {
        bail!("no plugin opens {link}");
    }
    Ok(())
}

pub fn filetype_of(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

pub enum ToPlugin {
    File(Arc<FileEvent>),
    Invoke { command: String, ctx: serde_json::Value },
    JobDone { generation: u64, callback: u64, result: jobs::JobResult },
    /// The answer to a `kitchen.pick`: the chosen item (0-based), None on Esc.
    Picked { generation: u64, callback: u64, choice: Option<usize> },
    /// Answer a viewer query; the plugin replies via [`PluginHost::reply`].
    Provide { kind: String, request: u64, ctx: serde_json::Value },
    /// An [`EMITTED`] event for its `kitchen.on` handlers.
    Event { name: String, value: serde_json::Value },
    ProcOut { generation: u64, proc: u64, stream: procs::Stream, data: Vec<u8> },
    ProcExit { generation: u64, proc: u64, code: i32 },
    /// Run timer `name` (a `kitchen.every` fn); report back with [`PluginHost::timer_done`].
    Timer { generation: u64, name: String, run: u64 },
    Stop,
}

// ------------------------------------------------------------------ host

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "lowercase", tag = "state", content = "detail")]
pub enum Status {
    Running,
    Disabled,
    Failed(String),
}

struct Slot {
    name: String,
    dir: PathBuf,
    manifest: Option<Manifest>,
    tx: Option<Sender<ToPlugin>>,
    generation: u64,
    status: Status,
    /// Source files' signature when last loaded.
    sig: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    pub dir: String,
    pub status: Status,
    pub commands: Vec<String>,
}

pub struct PluginHost {
    engine: Weak<Engine>,
    dirs: Vec<PathBuf>,
    slots: Mutex<Vec<Slot>>,
    next_generation: AtomicU64,
    pub decor: DecorStore,
    pub timers: Arc<Timers>,
    pub dashboard: DashboardStore,
    pub conversation: ConversationStore,
    scheduler: AtomicBool,
    registry: Mutex<Arc<Registry>>,
    registry_gen: AtomicU64,
    /// Latest text of the files viewers hold, with their load order. They
    /// are replayed after a reload; the newest [`MAX_OPEN_FILES`] are kept.
    open_files: Mutex<HashMap<FileKey, (Arc<FileEvent>, u64)>>,
    open_seq: AtomicU64,
    toasted: Mutex<HashSet<String>>,
    /// Provider requests awaiting a reply: id -> (plugin, reply).
    requests: Mutex<HashMap<u64, (String, ReplyFn)>>,
    next_request: AtomicU64,
}

impl PluginHost {
    /// Discover and load every plugin, and start the reload watcher.
    pub fn start(engine: &Arc<Engine>, dirs: Vec<PathBuf>) -> Arc<PluginHost> {
        let host = Self::new(engine, dirs);
        crate::viewer::highlight::set_extra_syntax_dirs(host.discover().iter().map(|(_, d)| d.join("syntaxes")).filter(|d| d.is_dir()).collect());
        host.rescan();
        let weak = Arc::downgrade(&host);
        std::thread::Builder::new()
            .name("plugin-watch".into())
            .spawn(move || watch(weak))
            .ok();
        host
    }

    /// For tests: no discovery, no watcher.
    #[cfg(test)]
    pub fn empty(engine: &Arc<Engine>) -> Arc<PluginHost> {
        Self::new(engine, Vec::new())
    }

    fn new(engine: &Arc<Engine>, dirs: Vec<PathBuf>) -> Arc<PluginHost> {
        Arc::new(PluginHost {
            engine: Arc::downgrade(engine),
            dirs,
            slots: Mutex::new(Vec::new()),
            next_generation: AtomicU64::new(1),
            decor: DecorStore::default(),
            timers: Arc::default(),
            dashboard: DashboardStore::default(),
            conversation: ConversationStore::default(),
            scheduler: AtomicBool::new(false),
            registry: Mutex::new(Arc::new(Registry::default())),
            registry_gen: AtomicU64::new(0),
            open_files: Mutex::new(HashMap::new()),
            open_seq: AtomicU64::new(0),
            toasted: Mutex::new(HashSet::new()),
            requests: Mutex::new(HashMap::new()),
            next_request: AtomicU64::new(1),
        })
    }

    fn engine(&self) -> Option<Arc<Engine>> {
        self.engine.upgrade()
    }

    /// (name, dir) of every plugin directory (later dirs don't override earlier ones).
    fn discover(&self) -> Vec<(String, PathBuf)> {
        let mut out: Vec<(String, PathBuf)> = Vec::new();
        for root in &self.dirs {
            let Ok(rd) = std::fs::read_dir(root) else { continue };
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.join("plugin.toml").is_file()).collect();
            entries.sort();
            for dir in entries {
                let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                if !out.iter().any(|(n, _)| *n == name) {
                    out.push((name, dir));
                }
            }
        }
        out
    }

    /// Load new plugins, unload removed ones, reload changed ones.
    fn rescan(self: &Arc<Self>) {
        let found = self.discover();
        let (loaded, changed): (Vec<String>, Vec<String>) = {
            let slots = lock(&self.slots);
            let loaded = slots.iter().map(|s| s.name.clone()).collect();
            let changed = slots.iter().filter(|s| signature(&s.dir) != s.sig).map(|s| s.name.clone()).collect();
            (loaded, changed)
        };
        for (name, dir) in &found {
            if !loaded.contains(name) {
                self.load(name, dir);
            }
        }
        for name in loaded {
            if !found.iter().any(|(n, _)| *n == name) {
                self.unload(&name);
                lock(&self.slots).retain(|s| s.name != name);
            }
        }
        for name in changed {
            if let Some((_, dir)) = found.iter().find(|(n, _)| *n == name) {
                log::info!("plugin {name}: changed on disk, reloading");
                self.load(&name, dir);
            }
        }
    }

    /// Reload one plugin (or all).
    pub fn reload(self: &Arc<Self>, name: Option<&str>) -> Result<Vec<String>> {
        let found = self.discover();
        let targets: Vec<(String, PathBuf)> = match name {
            Some(n) => vec![found.iter().find(|(f, _)| f == n).cloned().ok_or_else(|| anyhow!("no plugin named {n:?}"))?],
            None => found,
        };
        for (n, d) in &targets {
            self.load(n, d);
        }
        Ok(targets.into_iter().map(|(n, _)| n).collect())
    }

    /// Stop a plugin and drop everything it registered.
    fn unload(&self, name: &str) {
        let mut slots = lock(&self.slots);
        if let Some(s) = slots.iter_mut().find(|s| s.name == name) {
            if let Some(tx) = s.tx.take() {
                let _ = tx.send(ToPlugin::Stop);
            }
            s.generation = 0;
        }
        drop(slots);
        self.edit_registry(true, |r| {
            r.commands.retain(|c| c.plugin != name);
            r.chords.retain(|c| c.plugin != name);
            r.viewer_maps.retain(|c| c.plugin != name);
            r.providers.retain(|c| c.plugin != name);
            r.listeners.retain(|(_, p)| p != name);
        });
        self.decor.clear_owner(name);
        self.timers.drop_plugin(name);
        self.dashboard.clear_owner(name);
        self.conversation.clear_owner(name);
        self.fail_requests(name);
    }

    /// (Re)load `name` from `dir`.
    fn load(self: &Arc<Self>, name: &str, dir: &Path) {
        self.unload(name);
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let sig = signature(dir);
        let overrides = user_overrides();
        let user = overrides.get(name).and_then(|v| v.as_table()).cloned().unwrap_or_default();
        let manifest = std::fs::read_to_string(dir.join("plugin.toml"))
            .with_context(|| format!("read {}/plugin.toml", dir.display()))
            .and_then(|s| toml::from_str::<Manifest>(&s).context("parse plugin.toml"));
        let (manifest, status) = match manifest {
            Err(e) => (None, Status::Failed(format!("{e:#}"))),
            Ok(m) if m.api > API_LEVEL => {
                let msg = format!("needs plugin API {} (this kitchen has {API_LEVEL})", m.api);
                (Some(m), Status::Failed(msg))
            }
            Ok(m) if user.get("enabled").and_then(|v| v.as_bool()) == Some(false) => (Some(m), Status::Disabled),
            Ok(m) => (Some(m), Status::Running),
        };
        if let Some(m) = manifest.as_ref().filter(|m| m.name != name) {
            self.log(name, &format!("warning: plugin.toml says name = {:?}; the folder name {name:?} is what counts", m.name));
        }
        let mut tx = None;
        if let (Some(m), Status::Running) = (&manifest, &status) {
            let mut config = m.config.clone();
            for (k, v) in user.iter().filter(|(k, _)| *k != "enabled") {
                config.insert(k.clone(), v.clone());
            }
            let config = serde_json::to_value(&config).unwrap_or_default();
            tx = Some(lua::spawn(self.clone(), name.to_string(), dir.to_path_buf(), config, generation));
        }
        if let Status::Failed(e) = &status {
            self.log(name, &format!("not loaded: {e}"));
            self.report_error(name, &format!("not loaded: {e}"));
        }
        let slot = Slot { name: name.to_string(), dir: dir.to_path_buf(), manifest, tx, generation, status, sig };
        let mut slots = lock(&self.slots);
        match slots.iter_mut().find(|s| s.name == name) {
            Some(s) => *s = slot,
            None => slots.push(slot),
        }
        drop(slots);
        // Replay the files viewers hold so diagnostics come back after a reload.
        let mut files: Vec<(Arc<FileEvent>, u64)> = lock(&self.open_files).values().cloned().collect();
        files.sort_by_key(|(_, seq)| *seq);
        for (f, _) in files {
            let replay = Arc::new(FileEvent { key: f.key.clone(), filetype: f.filetype.clone(), version: f.version.clone(), text: f.text.clone(), changed: f.changed, replay: true });
            self.send_file(name, &replay);
        }
    }

    fn send_file(&self, name: &str, f: &Arc<FileEvent>) {
        let slots = lock(&self.slots);
        if let Some(s) = slots.iter().find(|s| s.name == name) {
            if let (Some(tx), Some(m)) = (&s.tx, &s.manifest) {
                if m.wants(&f.filetype) {
                    let _ = tx.send(ToPlugin::File(f.clone()));
                }
            }
        }
    }

    /// The viewer loaded `key` (first time, or again after it changed).
    pub fn file_loaded(&self, key: FileKey, text: Arc<str>, changed: bool) {
        let filetype = filetype_of(&key.path);
        let version = content_hash(&text);
        let ev = Arc::new(FileEvent { key: key.clone(), filetype, version, text, changed, replay: false });
        let seq = self.open_seq.fetch_add(1, Ordering::Relaxed);
        let mut open = lock(&self.open_files);
        open.insert(key, (ev.clone(), seq));
        if open.len() > MAX_OPEN_FILES {
            let oldest = open.iter().min_by_key(|(_, (_, seq))| *seq).map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                open.remove(&k);
            }
        }
        drop(open);
        let slots = lock(&self.slots);
        for s in slots.iter() {
            if let (Some(tx), Some(m)) = (&s.tx, &s.manifest) {
                if m.wants(&ev.filetype) {
                    let _ = tx.send(ToPlugin::File(ev.clone()));
                }
            }
        }
    }

    /// Run a plugin command. `remote`: the request came from a devbox.
    pub fn invoke(&self, command: &str, ctx: serde_json::Value, remote: bool) -> Result<()> {
        let reg = self.registry();
        let entry = reg.commands.iter().find(|c| c.name == command).ok_or_else(|| anyhow!("no plugin command {command:?}"))?;
        if remote && !entry.remote {
            bail!("{command} can't be run from a devbox (the plugin didn't mark it remote = true)");
        }
        let slots = lock(&self.slots);
        let tx = slots.iter().find(|s| s.name == entry.plugin).and_then(|s| s.tx.clone()).ok_or_else(|| anyhow!("plugin {} is not running", entry.plugin))?;
        drop(slots);
        tx.send(ToPlugin::Invoke { command: command.to_string(), ctx }).map_err(|_| anyhow!("plugin {} stopped", entry.plugin))
    }

    /// Is there a `kind` provider for files of `filetype`?
    pub fn has_provider(&self, kind: &str, filetype: &str) -> bool {
        self.provider_for(kind, filetype).is_some()
    }

    fn provider_for(&self, kind: &str, filetype: &str) -> Option<ProviderEntry> {
        let reg = self.registry();
        let slots = lock(&self.slots);
        reg.providers
            .iter()
            .filter(|p| p.kind == kind)
            .find(|p| {
                if !p.filetypes.is_empty() {
                    return p.filetypes.iter().any(|f| f == filetype);
                }
                slots.iter().find(|s| s.name == p.plugin).and_then(|s| s.manifest.as_ref()).is_some_and(|m| m.wants(filetype))
            })
            .cloned()
    }

    /// Ask the `kind` provider for `filetype`. Returns false (and never
    /// calls `reply`) when there is none; otherwise `reply` is called
    /// exactly once — with `None` if the plugin fails, reloads or declines.
    pub fn provide(&self, kind: &str, filetype: &str, ctx: serde_json::Value, reply: impl FnOnce(ProviderReply) + Send + 'static) -> bool {
        let Some(p) = self.provider_for(kind, filetype) else { return false };
        let tx = lock(&self.slots).iter().find(|s| s.name == p.plugin).and_then(|s| s.tx.clone());
        let Some(tx) = tx else { return false };
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        lock(&self.requests).insert(id, (p.plugin.clone(), Box::new(reply)));
        if tx.send(ToPlugin::Provide { kind: kind.to_string(), request: id, ctx }).is_err() {
            self.reply(id, None);
        }
        true
    }

    /// A plugin's answer to request `id` (later answers are ignored).
    pub fn reply(&self, id: u64, answer: ProviderReply) {
        let f = lock(&self.requests).remove(&id);
        if let Some((_, f)) = f {
            f(answer);
        }
    }

    /// Hand `pick`'s answer to its plugin. False when the load that asked is
    /// gone (reloaded, stopped): nobody gets the answer.
    pub fn picked(&self, pick: &PluginPick, choice: Option<usize>) -> bool {
        let tx = lock(&self.slots).iter().find(|s| s.name == pick.plugin && s.generation == pick.generation).and_then(|s| s.tx.clone());
        tx.is_some_and(|tx| tx.send(ToPlugin::Picked { generation: pick.generation, callback: pick.callback, choice }).is_ok())
    }

    /// `plugin`'s pending answers will never come: let the askers fall back.
    fn fail_requests(&self, plugin: &str) {
        let orphaned: Vec<ReplyFn> = {
            let mut reqs = lock(&self.requests);
            let ids: Vec<u64> = reqs.iter().filter(|(_, (p, _))| p == plugin).map(|(id, _)| *id).collect();
            ids.into_iter().filter_map(|id| reqs.remove(&id)).map(|(_, f)| f).collect()
        };
        for f in orphaned {
            f(None);
        }
    }

    fn register_listener(&self, plugin: &str, generation: u64, event: &str) {
        if self.current(plugin, generation) {
            let entry = (event.to_string(), plugin.to_string());
            self.edit_registry(false, |r| {
                if !r.listeners.contains(&entry) {
                    r.listeners.push(entry);
                }
            });
        }
    }

    /// Plugins listening to `event`.
    pub fn listeners(&self, event: &str) -> Vec<String> {
        self.registry().listeners.iter().filter(|(e, _)| e == event).map(|(_, p)| p.clone()).collect()
    }

    /// Hand `value` to every `event` handler. False when no plugin listens.
    pub fn emit(&self, event: &str, value: serde_json::Value) -> bool {
        let listeners = self.listeners(event);
        let slots = lock(&self.slots);
        let mut sent = false;
        for s in slots.iter().filter(|s| listeners.contains(&s.name)) {
            if let Some(tx) = &s.tx {
                sent |= tx.send(ToPlugin::Event { name: event.to_string(), value: value.clone() }).is_ok();
            }
        }
        sent
    }

    fn register_provider(&self, plugin: &str, generation: u64, entry: ProviderEntry) {
        if !self.current(plugin, generation) {
            return;
        }
        self.edit_registry(false, |r| {
            r.providers.retain(|p| !(p.plugin == entry.plugin && p.kind == entry.kind));
            r.providers.push(entry);
        });
    }

    pub fn registry(&self) -> Arc<Registry> {
        lock(&self.registry).clone()
    }

    /// `keys`: chords or leader maps changed, so the keymap is rebuilt.
    fn edit_registry(&self, keys: bool, f: impl FnOnce(&mut Registry)) {
        let mut r = lock(&self.registry);
        let mut next = (**r).clone();
        f(&mut next);
        let snap = Arc::new(next);
        *r = snap.clone();
        // Taken under the registry lock, so a later edit always has a higher number.
        let generation = self.registry_gen.fetch_add(1, Ordering::AcqRel) + 1;
        drop(r);
        if keys {
            crate::keybindings::refresh_plugins(snap, generation);
        }
        self.repaint();
    }

    /// Is `generation` still the live load of `plugin`? Registrations from
    /// an older load (a callback racing a reload) are ignored.
    fn current(&self, plugin: &str, generation: u64) -> bool {
        lock(&self.slots).iter().any(|s| s.name == plugin && s.generation == generation && s.tx.is_some())
    }

    fn register_command(&self, plugin: &str, generation: u64, entry: CommandEntry) {
        if !self.current(plugin, generation) {
            return;
        }
        self.edit_registry(false, |r| {
            r.commands.retain(|c| c.name != entry.name);
            r.commands.push(entry);
        });
    }

    fn register_chord(&self, plugin: &str, generation: u64, entry: ChordEntry) -> Result<()> {
        if !self.current(plugin, generation) {
            return Ok(());
        }
        if let Some(b) = crate::keybindings::current().builtin_conflict(entry.when.place(), &entry.chord) {
            bail!("{} is a built-in shortcut ({b})", entry.chord.label());
        }
        let ctrl_only = matches!(entry.chord.0[..], [crate::keybindings::Press::Key { mods, .. }] if mods.ctrl && !mods.cmd && !mods.alt);
        if ctrl_only && entry.when == When::Any {
            bail!("{}: ctrl chords belong to the shell in terminals; use when = \"viewer\" (or add cmd/alt)", entry.chord.label());
        }
        let reg = self.registry();
        if let Some(other) = reg.chords.iter().find(|c| c.chord == entry.chord && c.when == entry.when && c.plugin != plugin) {
            bail!("{} is already mapped by plugin {}", entry.chord.label(), other.plugin);
        }
        self.edit_registry(true, |r| {
            r.chords.retain(|c| !(c.chord == entry.chord && c.when == entry.when));
            r.chords.push(entry);
        });
        Ok(())
    }

    fn register_viewer_map(&self, plugin: &str, generation: u64, entry: ViewerMap) {
        if !self.current(plugin, generation) {
            return;
        }
        let km = crate::keybindings::current();
        if let Some(b) = km.leader_map(&entry.keys).and_then(|keys| km.sequence_conflict(&keys)) {
            self.report_error(plugin, &format!("<leader>{} is a built-in key ({b})", entry.keys));
            return;
        }
        self.edit_registry(true, |r| {
            r.viewer_maps.retain(|m| m.keys != entry.keys);
            r.viewer_maps.push(entry);
        });
    }

    /// keybindings.toml reloaded: drop chords and leader maps that now take
    /// a built-in key, reporting each like a failed `kitchen.keymap`. Reads
    /// the keymap before `edit_registry`, never inside it (lock order).
    pub fn recheck_chords(&self) {
        let km = crate::keybindings::current();
        let reg = self.registry();
        let chords: Vec<(String, String)> = reg
            .chords
            .iter()
            .filter_map(|c| km.builtin_conflict(c.when.place(), &c.chord).map(|b| (c.plugin.clone(), format!("{} is a built-in shortcut ({b})", c.chord.label()))))
            .collect();
        let maps: Vec<(String, String)> = reg
            .viewer_maps
            .iter()
            .filter_map(|m| km.leader_map(&m.keys).and_then(|k| km.sequence_conflict(&k)).map(|b| (m.plugin.clone(), format!("<leader>{} is a built-in key ({b})", m.keys))))
            .collect();
        if chords.is_empty() && maps.is_empty() {
            return;
        }
        self.edit_registry(true, |r| {
            r.chords.retain(|c| km.builtin_conflict(c.when.place(), &c.chord).is_none());
            r.viewer_maps.retain(|m| km.leader_map(&m.keys).and_then(|k| km.sequence_conflict(&k)).is_none());
        });
        for (plugin, msg) in chords.into_iter().chain(maps) {
            self.report_error(&plugin, &msg);
        }
    }

    fn register_timer(self: &Arc<Self>, spec: TimerSpec) {
        if !self.current(&spec.plugin, spec.generation) {
            return;
        }
        let saved = self
            .engine()
            .and_then(|e| e.db().timer_state(&spec.plugin, &spec.name).ok().flatten())
            .and_then(|s| serde_json::from_str::<TimerState>(&s).ok());
        self.timers.register(spec, saved);
        if !self.scheduler.swap(true, Ordering::AcqRel) {
            let (weak, timers) = (Arc::downgrade(self), self.timers.clone());
            std::thread::Builder::new().name("plugin-timers".into()).spawn(move || schedule(weak, timers)).ok();
        }
        self.repaint();
    }

    /// Hand a started run to its plugin; if it can't take it, the run ends now.
    fn send_fire(&self, fire: Fire) {
        let tx = lock(&self.slots).iter().find(|s| s.name == fire.plugin && s.generation == fire.generation).and_then(|s| s.tx.clone());
        let sent = tx.is_some_and(|tx| tx.send(ToPlugin::Timer { generation: fire.generation, name: fire.name.clone(), run: fire.run }).is_ok());
        if !sent {
            self.log(&fire.plugin, &format!("timer {}: the plugin is not running", fire.name));
            self.timer_done(&fire.plugin, &fire.name, fire.run, Err("the plugin is not running".into()));
        }
    }

    /// Run `plugin.name` now (`t:run()`); false while a run is in flight.
    fn fire_timer(&self, plugin: &str, name: &str) -> bool {
        match self.timers.fire_now(plugin, name, timers::wall_now()) {
            Some(fire) => {
                self.send_fire(fire);
                true
            }
            None => false,
        }
    }

    /// A timer run ended: record it, and persist it when that is due (see
    /// [`Timers::finish`]). Only the dashboard shows timer runs; what a run
    /// changes elsewhere on screen (decorations, sections) repaints itself.
    fn timer_done(&self, plugin: &str, name: &str, run: u64, out: Result<(serde_json::Value, serde_json::Value), String>) {
        if let Some(state) = self.timers.finish(plugin, name, run, out, timers::wall_now()) {
            self.save_timer(plugin, name, &state);
        }
        if !self.dashboard.showing().is_empty() {
            self.repaint();
        }
    }

    /// The thread of load `generation` ended; runs it held end with an error.
    fn timers_released(&self, plugin: &str, generation: u64) {
        for (name, state) in self.timers.release_generation(plugin, generation, timers::wall_now()) {
            self.save_timer(plugin, &name, &state);
        }
    }

    fn save_timer(&self, plugin: &str, name: &str, state: &TimerState) {
        let (Some(e), Ok(json)) = (self.engine(), serde_json::to_string(state)) else { return };
        if let Err(err) = e.db().put_timer_state(plugin, name, &json) {
            log::warn!("plugin {plugin}: save timer {name}: {err:#}");
        }
    }

    /// The UI showed or hid workspace `ws`'s dashboard; tell the plugins.
    pub fn dashboard_shown(&self, ws: &str, open: bool) {
        if self.dashboard.set_showing(ws, open) {
            self.emit("dashboard", serde_json::json!({ "workspace": ws, "open": open }));
        }
    }

    /// The UI showed or hid PR view `view`'s Comments page in tab `tab`;
    /// tell the plugins.
    pub fn conversation_shown(&self, view: &PrView, tab: &str, open: bool) {
        if self.conversation.set_showing(view, open) {
            self.emit("conversation", serde_json::json!({ "host": view.host, "worktree": view.worktree, "tab": tab, "open": open }));
        }
    }

    fn repaint(&self) {
        if let Some(e) = self.engine() {
            e.ctx.request_repaint();
        }
    }

    pub fn list(&self) -> Vec<PluginInfo> {
        let reg = self.registry();
        lock(&self.slots)
            .iter()
            .map(|s| PluginInfo {
                name: s.name.clone(),
                version: s.manifest.as_ref().map(|m| m.version.clone()).unwrap_or_default(),
                description: s.manifest.as_ref().map(|m| m.description.clone()).unwrap_or_default(),
                dir: s.dir.display().to_string(),
                status: s.status.clone(),
                commands: reg.commands.iter().filter(|c| c.plugin == s.name).map(|c| c.name.clone()).collect(),
            })
            .collect()
    }

    fn mark_failed(&self, plugin: &str, generation: u64, msg: String) {
        let mut slots = lock(&self.slots);
        if let Some(s) = slots.iter_mut().find(|s| s.name == plugin && s.generation == generation) {
            s.status = Status::Failed(msg);
            s.tx = None;
        }
        drop(slots);
        self.fail_requests(plugin);
    }

    fn log_path(plugin: &str) -> PathBuf {
        kitchen_proto::state_dir().join("logs").join("plugins").join(format!("{plugin}.log"))
    }

    pub fn log(&self, plugin: &str, msg: &str) {
        use std::io::Write;
        let path = Self::log_path(plugin);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Milliseconds, so stage times (e.g. a language server's startup) read off the stamps.
        let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "[{stamp}] {msg}");
        }
        log::debug!(target: "kitchen::plugins", "{plugin}: {msg}");
    }

    /// Log an error and toast it once per (plugin, message).
    pub fn report_error(&self, plugin: &str, msg: &str) {
        self.log(plugin, &format!("error: {msg}"));
        let key = format!("{plugin}\0{msg}");
        if lock(&self.toasted).insert(key) {
            if let Some(e) = self.engine() {
                let short: String = msg.lines().next().unwrap_or(msg).chars().take(200).collect();
                e.toast_err(format!("plugin {plugin}: {short}"));
            }
        }
    }
}

/// Signature of a plugin dir's sources (plugin.toml + **/*.lua, symlinks followed).
fn signature(dir: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut files = Vec::new();
    collect_sources(dir, &mut files, 0);
    files.sort();
    for f in files {
        if let Ok(meta) = std::fs::metadata(&f) {
            f.hash(&mut h);
            meta.len().hash(&mut h);
            meta.modified().ok().hash(&mut h);
        }
    }
    h.finish()
}

fn collect_sources(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            collect_sources(&p, out, depth + 1);
        } else if name == "plugin.toml" || name.ends_with(".lua") {
            out.push(p);
        }
    }
}

/// Longest the scheduler sleeps: the bound on how late a timer fires after
/// the mac wakes from sleep (the wait's clock stops while it sleeps).
const SCHEDULE_MAX_SLEEP: Duration = Duration::from_secs(30);

/// Start timers as they come due (never one whose last run is still going),
/// sleeping until the next one is due.
fn schedule(host: Weak<PluginHost>, timers: Arc<Timers>) {
    loop {
        let epoch = timers.epoch();
        {
            let Some(h) = host.upgrade() else { return };
            for fire in timers.due(timers::wall_now()) {
                h.send_fire(fire);
            }
        }
        timers.sleep(epoch, SCHEDULE_MAX_SLEEP);
    }
}

/// Poll plugin dirs; reload a plugin once its sources stop changing (two
/// equal signatures ≥ 300 ms apart), load new ones, unload removed ones.
fn watch(host: Weak<PluginHost>) {
    let mut last: HashMap<PathBuf, (u64, Instant)> = HashMap::new();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let Some(h) = host.upgrade() else { return };
        let found = h.discover();
        let mut stable = true;
        for (_, dir) in &found {
            let sig = signature(dir);
            match last.get(dir) {
                Some((s, at)) if *s == sig && at.elapsed() >= Duration::from_millis(300) => {}
                _ => {
                    last.insert(dir.clone(), (sig, Instant::now()));
                    stable = false;
                }
            }
        }
        if stable {
            h.rescan();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(f: &dyn Fn() -> bool) {
        let start = Instant::now();
        while !f() && start.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(f(), "timed out");
    }

    fn host_with(engine: &Arc<Engine>, dirs: Vec<PathBuf>) -> Arc<PluginHost> {
        let host = PluginHost::empty(engine);
        let host = Arc::new(PluginHost { dirs, ..Arc::try_unwrap(host).ok().unwrap() });
        host.rescan();
        host
    }

    /// `require("kitchen.util")` in a bare test Lua state, as the host preloads it.
    fn preload_util(lua: &mlua::Lua) {
        let load = lua.create_function(|lua, ()| lua.load(lua::UTIL_LUA).eval::<mlua::Value>()).unwrap();
        lua.globals().get::<mlua::Table>("package").unwrap().get::<mlua::Table>("preload").unwrap().set("kitchen.util", load).unwrap();
    }

    /// kitchen.util: shell quoting, sizes, paths, job errors, devbox hosts and dark wakes.
    #[test]
    fn util_lua_helpers() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        preload_util(&lua);
        let m: mlua::Table = lua.load(r#"return require("kitchen.util")"#).eval().unwrap();
        let f = |name: &str| m.get::<mlua::Function>(name).unwrap();
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        assert_eq!(f("q").call::<String>("it's").unwrap(), r#"'it'\''s'"#);
        assert_eq!(f("q").call::<String>(12).unwrap(), "'12'");
        assert_eq!(f("shell_path").call::<String>("~/a b").unwrap(), r#""$HOME/a b""#);
        assert_eq!(f("shell_path").call::<String>("/x/$y\"").unwrap(), r#""/x/\$y\"""#);
        assert_eq!(f("human").call::<String>(2_000_000).unwrap(), "1.9G");
        assert_eq!(f("human").call::<String>(512 * 1024).unwrap(), "512M");
        assert_eq!(f("human").call::<String>(40).unwrap(), "40K");
        assert_eq!(f("basename").call::<String>("/a/b c").unwrap(), "b c");
        assert_eq!(f("basename").call::<String>("/a/").unwrap(), "/a/");
        let why = |j: serde_json::Value| -> String { f("why").call(lua.to_value(&j).unwrap()).unwrap() };
        assert_eq!(why(serde_json::json!({ "timed_out": true })), "timed out");
        assert_eq!(why(serde_json::json!({ "code": 2, "stderr": " no\n  such\tfile \n", "stdout": "secret" })), "no such file");
        assert_eq!(why(serde_json::json!({ "code": 3, "stdout": "secret" })), "exit 3", "never stdout");
        let workspaces = lua
            .to_value(&serde_json::json!([
                { "id": "w1", "host": "local" },
                { "id": "w2", "host": "box-a" },
                { "id": "w3", "host": "box-b" },
                { "id": "w4", "host": "box-a" },
            ]))
            .unwrap();
        let (hosts, ws_of): (mlua::Value, mlua::Value) = f("hosts").call(workspaces).unwrap();
        assert_eq!(to_json(hosts), serde_json::json!(["box-a", "box-b"]));
        assert_eq!(to_json(ws_of), serde_json::json!({ "box-a": ["w2", "w4"], "box-b": ["w3"] }));
        let dark = |code: i32, out: &str| -> bool { f("dark_wake").call((code, out)).unwrap() };
        assert!(dark(0, "Current System Capabilities are: CPU Network \nCurrent Power State: 4\n"), "no Graphics");
        assert!(!dark(0, "Current System Capabilities are: CPU Graphics Audio Network \nCurrent Power State: 4\n"), "awake");
        assert!(!dark(1, "Current System Capabilities are: CPU Network \n"), "pmset failed");
        assert!(!dark(0, "something else\n"), "unreadable output");
    }

    /// markdown: the document is one Markdown row, front matter as a yaml block.
    #[test]
    fn markdown_plugin_rows() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/markdown/lua/markdown.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let rows_of = |text: &str| -> Vec<decor::RenderRow> {
            let f: mlua::Function = m.get("rows").unwrap();
            let v: serde_json::Value = lua.from_value(f.call(text).unwrap()).unwrap();
            decor::parse_list(v, "render row", |r: &decor::RenderRow| Some(r.line)).unwrap()
        };
        let rows = rows_of("---\ntitle: x\n---\n# Title\n\n- one\n");
        assert_eq!(rows.len(), 1, "one row, for one pass");
        assert_eq!((rows[0].line, rows[0].last_line()), (1, 6), "it stands for every line");
        assert_eq!(rows[0].markdown, "```yaml\ntitle: x\n```\n# Title\n\n- one");
        assert_eq!(rows_of("---\nno end").remove(0).markdown, "---\nno end", "not front matter");
        assert!(rows_of("").is_empty());
    }

    /// github: PR links, the view of a PR, its comment threads and post arguments.
    #[test]
    fn github_plugin_views() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        lua.load("kitchen = { on = function() end, command = function() end, keymap = function() end, every = function() return {} end, reactions = function() end, config = {}, json = {} }").exec().unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/github/init.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let parse: mlua::Function = m.get("parse").unwrap();
        for (text, want) in [
            ("https://github.com/ppl-ai/air/pull/14211", Some(("ppl-ai/air", 14211))),
            ("https://github.com/ppl-ai/air/pull/14211/changes", Some(("ppl-ai/air", 14211))),
            ("github.com/a.b/c_d/pull/7/files?w=1#diff", Some(("a.b/c_d", 7))),
            ("ppl-ai/air#9", Some(("ppl-ai/air", 9))),
            ("https://github.com/ppl-ai/air/issues/14211", None),
            ("hello", None),
        ] {
            let got: (Option<String>, Option<u64>) = parse.call(text).unwrap();
            assert_eq!(got.0.as_deref().zip(got.1), want, "{text}");
        }
        let view: mlua::Function = m.get("view").unwrap();
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        let info = |v: serde_json::Value| lua.to_value(&v).unwrap();
        // The PR head, detached, diffed against its base (fetched with it).
        let s = to_json(view.call(("t1", 12, info(serde_json::json!({"baseRefName": "dev", "state": "OPEN"})), "main")).unwrap());
        assert_eq!((s["tab"].as_str(), s["name"].as_str(), s["rev"].as_str(), s["base"].as_str()), (Some("t1"), Some("kitchen-pr-12"), Some("refs/kitchen/pr/12"), Some("origin/dev")));
        assert_eq!(s["fetch"], serde_json::json!(["+refs/pull/12/head:refs/kitchen/pr/12", "+refs/heads/dev:refs/remotes/origin/dev"]));
        assert_eq!(to_json(view.call(("t1", 12, info(serde_json::json!({})), "main")).unwrap())["base"], "origin/main", "no base from gh");
        // Merged or closed: the base GitHub froze, not the branch (which a
        // squashed parent in the stack may since have left behind, or which is gone).
        for state in ["MERGED", "CLOSED"] {
            let s = to_json(view.call(("t1", 12, info(serde_json::json!({"baseRefName": "dev", "baseRefOid": "b1", "state": state})), "main")).unwrap());
            assert_eq!((s["base"].as_str(), s["fetch"][1].as_str()), (Some("b1"), Some("b1")), "{state}");
            assert!(s.get("have").is_none(), "no head commit from gh: always fetch");
        }
        // With the commits GitHub reports, the fetch can be skipped when they are here.
        let s = to_json(view.call(("t1", 12, info(serde_json::json!({"baseRefName": "dev", "baseRefOid": "b1", "headRefOid": "h1", "state": "OPEN"})), "main")).unwrap());
        assert_eq!(s["have"], serde_json::json!([{ "rev": "refs/kitchen/pr/12", "commit": "h1" }, { "rev": "refs/remotes/origin/dev", "commit": "b1" }]));
        let s = to_json(view.call(("t1", 12, info(serde_json::json!({"baseRefName": "dev", "baseRefOid": "b1", "headRefOid": "h1", "state": "MERGED"})), "main")).unwrap());
        assert_eq!(s["have"][1], serde_json::json!({ "rev": "b1", "commit": "b1" }), "merged: the base commit itself");

        // Review threads (GraphQL) as cards for the viewer, then post arguments.
        let post = |id: &str, db: u64, who: &str, body: &str, at: &str| serde_json::json!({ "id": id, "databaseId": db, "url": format!("https://gh/{id}"), "author": { "__typename": "User", "login": who, "avatarUrl": format!("https://a/{who}") }, "authorAssociation": "MEMBER", "body": body, "createdAt": at, "reactionGroups": [] });
        let threads = lua
            .to_value(&serde_json::json!([
                { "id": "T_1", "path": "a.py", "line": 40, "startLine": 38, "diffSide": "RIGHT", "subjectType": "LINE", "isOutdated": false, "isResolved": false,
                  "comments": { "nodes": [post("RC_1", 1, "al", "use a set", "2026-10-01T00:00:00Z"), post("RC_2", 2, "bo", "agreed", "2026-10-02T00:00:00Z")] } },
                { "id": "T_2", "path": "a.py", "originalLine": 7, "diffSide": "LEFT", "subjectType": "LINE", "isOutdated": true, "isResolved": true,
                  "comments": { "nodes": [post("RC_3", 3, "cy", "old", "2026-10-03T00:00:00Z")] } },
                { "path": "b.py", "line": 1, "diffSide": "RIGHT", "comments": { "nodes": [post("RC_4", 4, "dee", "x", "2026-10-03T00:00:00Z")] } },
            ]))
            .unwrap();
        let items = to_json(m.get::<mlua::Function>("items").unwrap().call((threads.clone(), "a.py", "o/r", "al")).unwrap());
        assert_eq!(items.as_array().unwrap().len(), 2, "b.py's thread is elsewhere");
        assert_eq!((items[0]["id"].as_str(), items[0]["line"].as_u64(), items[0]["side"].as_str()), (Some("1"), Some(40), Some("new")), "replies go to the first comment");
        assert_eq!(items[0]["heading"], "Comment on lines +38 to +40");
        assert_eq!(items[0]["author"], serde_json::json!({ "name": "al", "avatar": "https://a/al", "bot": false }));
        assert_eq!(items[0]["labels"], serde_json::json!([{ "text": "Author" }, { "text": "Member" }]), "the PR's author, then the role");
        assert_eq!((items[0]["react"].as_str(), items[0]["at"].as_str(), items[0]["repo"].as_str()), (Some("RC_1"), Some("2026-10-01T00:00:00Z"), Some("o/r")));
        assert_eq!((items[0]["replies"][0]["body"].as_str(), items[0]["replies"][0]["react"].as_str()), (Some("agreed"), Some("RC_2")));
        assert_eq!(items[1]["line"], serde_json::Value::Null, "outdated: file level");
        assert_eq!((items[1]["dim"].as_bool(), items[1]["heading"].as_str()), (Some(true), Some("Comment on line -7")));
        assert_eq!(items[1]["tags"], serde_json::json!([{ "text": "Outdated", "tone": "attention" }, { "text": "Resolved", "tone": "success" }]));
        assert_eq!((items[0]["collapsed"].as_bool(), items[1]["collapsed"].as_bool()), (Some(false), Some(true)), "outdated and resolved threads start collapsed");
        // x / u resolve a thread; yy copies its first comment's link.
        assert_eq!((items[0]["resolved"].as_bool(), items[1]["resolved"].as_bool()), (Some(false), Some(true)));
        assert_eq!((items[0]["url"].as_str(), items[0]["replies"][0]["url"].as_str()), (Some("https://gh/RC_1"), Some("https://gh/RC_2")));
        let thread_of: mlua::Function = m.get("thread_of").unwrap();
        assert_eq!(to_json(thread_of.call((threads.clone(), "3")).unwrap())["id"], "T_2", "found by its first comment's databaseId");
        assert!(thread_of.call::<mlua::Value>((threads, "2")).unwrap().is_nil(), "a reply's id is no thread's");
        let resolve: mlua::Function = m.get("resolve_args").unwrap();
        let args = to_json(resolve.call(("T_1", true)).unwrap());
        assert!(args[3].as_str().unwrap().contains("resolveReviewThread(input: { threadId: $t })") && args[5] == "t=T_1", "{args}");
        assert!(to_json(resolve.call(("T_1", false)).unwrap())[3].as_str().unwrap().contains("unresolveReviewThread"));
        let q: String = m.get::<mlua::Function>("thread_query").unwrap().call(("o/r", 5)).unwrap();
        assert!(q.contains(r#"repository(owner: "o", name: "r") { pullRequest(number: 5)"#) && q.contains("reviewThreads(first: 100)") && q.contains("reactionGroups"), "{q}");
        assert!(q.contains("reviewThreads(first: 100) { nodes { id isResolved") && q.contains("databaseId url author"), "thread ids to resolve, links to copy: {q}");
        let post: mlua::Function = m.get("post_args").unwrap();
        let ev = lua.to_value(&serde_json::json!({ "path": "a.py", "line": 12, "side": "old", "start_line": 10, "start_side": "new", "text": "hm", "quote": "x = 1\ny = 2" })).unwrap();
        let args = to_json(post.call(("o/r", 5, ev.clone(), "abc")).unwrap());
        assert_eq!(
            args,
            serde_json::json!(["api", "-X", "POST", "repos/o/r/pulls/5/comments", "-f", "commit_id=abc", "-f", "path=a.py", "-f", "body=hm", "-F", "line=12", "-f", "side=LEFT", "-F", "start_line=10", "-f", "start_side=RIGHT"])
        );
        let file_level = to_json(post.call(("o/r", 5, ev, "abc", true)).unwrap());
        assert_eq!(file_level[9], "subject_type=file");
        assert_eq!(file_level[11], "body=**L12**: `x = 1`\n\nhm");
    }

    /// github ⌥S: the tab's PR list parsed, one GraphQL query, and the
    /// stacks among the PRs as menu sections (the checked-out one live).
    #[test]
    fn github_plugin_menu() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        lua.load("kitchen = { on = function() end, command = function() end, keymap = function() end, every = function() return {} end, reactions = function() end, config = {}, json = {} }").exec().unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/github/init.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        let val = |j: serde_json::Value| lua.to_value(&j).unwrap();

        let lines = val(serde_json::json!(["12", " #13 ", "https://github.com/O/r/pull/14/files", "x/y#15", "junk", "12", "o/r#16"]));
        assert_eq!(to_json(m.get::<mlua::Function>("list").unwrap().call((lines, "o/r")).unwrap()), serde_json::json!([12, 13, 14, 16]));
        let q: String = m.get::<mlua::Function>("query").unwrap().call(("o/r", val(serde_json::json!([12, 13])), 13)).unwrap();
        assert!(q.starts_with(r#"query { repository(owner: "o", name: "r") { p12: pullRequest(number: 12) {"#) && q.contains("p13: pullRequest(number: 13)"), "{q}");
        // Light rows; the heavy details (a team's members, required checks) only for the PR on screen.
        let (rows, details) = q.split_once("d13: pullRequest(number: 13)").expect("the shown PR's details");
        assert!(!rows.contains("members(") && !rows.contains("isRequired"), "rows stay light: {rows}");
        assert!(details.contains("members(first: 100)") && details.contains("isRequired(pullRequestNumber: 13)") && details.contains(" url "), "{details}");
        assert!(q.ends_with("rateLimit { remaining } }"), "what is left of the budget: {q}");
        let q: String = m.get::<mlua::Function>("query").unwrap().call(("o/r", val(serde_json::json!([12])))).unwrap();
        assert!(!q.contains("d12:"), "nothing on screen: no details");
        // Each PR's details by number, as the menu hands them to M.entries.
        let by_number = |nodes: &[serde_json::Value]| -> mlua::Table {
            let t = lua.create_table().unwrap();
            for p in nodes {
                t.set(p["number"].as_u64().unwrap(), val(p.clone())).unwrap();
            }
            t
        };

        let pr = |n: u64, base: &str, head: &str, state: &str| serde_json::json!({ "number": n, "title": format!("t{n}"), "url": format!("https://github.com/o/r/pull/{n}"), "state": state, "baseRefName": base, "headRefName": head, "baseRefOid": format!("b{n}"), "headRefOid": format!("h{n}"), "additions": 1, "deletions": 0 });
        // Two stacks (main ← a ← b, and main ← c), listed out of order; a cycle; a reviewed PR.
        let mut draft = pr(3, "main", "c", "OPEN");
        draft["isDraft"] = true.into();
        let listed = val(serde_json::json!([pr(2, "a", "b", "OPEN"), draft, pr(1, "main", "a", "MERGED"), pr(5, "y", "x", "OPEN"), pr(6, "x", "y", "CLOSED")]));
        let reviewing = val(serde_json::json!([pr(9, "main", "bo/fix", "MERGED")]));
        let e = to_json(m.get::<mlua::Function>("entries").unwrap().call(("t1", listed, reviewing, "b", "main")).unwrap());
        let rows: Vec<(&str, &str, &str)> = e.as_array().unwrap().iter().map(|r| (r["section"].as_str().unwrap(), r["label"].as_str().unwrap(), r["detail"].as_str().unwrap())).collect();
        assert_eq!(
            rows,
            vec![
                ("main ← a", "#1 t1", "1/2 · main ← a · +1 −0"),
                ("main ← a", "#2 t2", "2/2 · a ← b · +1 −0 · live"),
                ("main ← c", "#3 t3", "1/1 · main ← c · +1 −0"),
                ("y ← x", "#5 t5", "1/2 · y ← x · +1 −0"),
                ("y ← x", "#6 t6", "2/2 · x ← y · +1 −0"),
                ("Reviewing", "#9 t9", "main ← bo/fix · +1 −0"),
            ]
        );
        let states: Vec<&str> = e.as_array().unwrap().iter().map(|r| r["state"].as_str().unwrap()).collect();
        assert_eq!(states, vec!["merged", "open", "draft", "open", "closed", "merged"], "each row's icon");
        // A PR in a merge queue draws the merge-queue icon; a draft stays a draft.
        let mut queued = pr(4, "main", "q", "OPEN");
        queued["mergeQueueEntry"] = serde_json::json!({ "state": "QUEUED", "position": 1 });
        let state_of = |p: serde_json::Value| -> String {
            let e = to_json(m.get::<mlua::Function>("entries").unwrap().call(("t1", val(serde_json::json!([p])), val(serde_json::json!([])), "b", "main")).unwrap());
            e[0]["state"].as_str().unwrap().to_string()
        };
        assert_eq!(state_of(queued.clone()), "merging");
        // Each row carries its unresolved threads per file, for the file list's bubbles.
        queued["reviewThreads"] = serde_json::json!({ "nodes": [{ "path": "a.py", "isResolved": false, "isOutdated": false }] });
        let entries_with = |details: Option<mlua::Table>| to_json(m.get::<mlua::Function>("entries").unwrap().call(("t1", val(serde_json::json!([queued.clone()])), val(serde_json::json!([])), "b", "main", details)).unwrap());
        let one = entries_with(Some(by_number(&[queued.clone()])));
        assert_eq!(one[0]["comments"], serde_json::json!([{ "path": "a.py", "count": 1 }]));
        assert!(one[0]["description"].is_string(), "its description, from its details");
        let bare = entries_with(None);
        assert!(bare[0]["comments"].as_array().is_none_or(|a| a.is_empty()) && bare[0]["description"].is_null(), "no details: no comments, no description");
        assert_eq!(bare[0]["state"], "merging", "the row's own state and icon stay");
        queued["isDraft"] = true.into();
        assert_eq!(state_of(queued), "draft");
        assert_eq!(e[2]["url"], "https://github.com/o/r/pull/3", "each row's page, for ⌘⇧O");
        // The live row is the tab's worktree against its parent; the others are checkouts.
        assert_eq!(e[1]["view"], serde_json::json!({ "base": "origin/a" }));
        assert_eq!((e[0]["view"]["name"].as_str(), e[0]["view"]["base"].as_str(), e[0]["view"].get("tab")), (Some("kitchen-pr-1"), Some("b1"), None), "merged: its frozen base");
        assert_eq!(e[2]["view"]["base"], "origin/main");
        assert_eq!(e[5]["view"]["name"], "kitchen-pr-9");
        assert_eq!(e[0]["view"]["have"][0], serde_json::json!({ "rev": "refs/kitchen/pr/1", "commit": "h1" }), "rows skip the fetch when nothing moved");

        // The live row's worktree maps to its PR (⌘M posts there) until it leaves the branch.
        lua.load("kitchen.comments = { clear = function() end }").exec().unwrap();
        let remember: mlua::Function = m.get("remember_live").unwrap();
        let pr_of: mlua::Function = m.get("pr_of").unwrap();
        let tab = |branch: &str| val(serde_json::json!({ "host": "box", "worktree": "/r/air-x", "branch": branch }));
        let listed = || val(serde_json::json!([pr(1, "main", "a", "MERGED"), pr(2, "a", "b", "OPEN")]));
        let at = || val(serde_json::json!({ "host": "box", "worktree": "/r/air-x" }));
        remember.call::<()>((tab("b"), "o/r", listed())).unwrap();
        let got = to_json(pr_of.call(at()).unwrap());
        assert_eq!((got["slug"].as_str(), got["n"].as_u64(), got["branch"].as_str()), (Some("o/r"), Some(2), Some("b")));
        assert!(to_json(pr_of.call(val(serde_json::json!({ "host": "other", "worktree": "/r/air-x" }))).unwrap()).is_null(), "another host's worktree");
        remember.call::<()>((tab("a"), "o/r", listed())).unwrap();
        assert!(to_json(pr_of.call(at()).unwrap()).is_null(), "#1 is merged: nothing live, the mapping goes");
    }

    /// github ⌘⇧L: each row's labels (A–Z, `#` added), the picker's rows,
    /// and the REST calls that add and remove one.
    #[test]
    fn github_plugin_labels() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        lua.load("kitchen = { on = function() end, command = function() end, keymap = function() end, every = function() return {} end, reactions = function() end, config = {}, json = {} }").exec().unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/github/init.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        let val = |j: serde_json::Value| lua.to_value(&j).unwrap();

        let q: String = m.get::<mlua::Function>("query").unwrap().call(("o/r", val(serde_json::json!([12])), 12)).unwrap();
        assert!(q.contains("labels(first: 30) { nodes { name color description } }"), "{q}");

        // Menu rows carry the labels, whatever the PR's state.
        let pr = |n: u64, state: &str, labels: serde_json::Value| serde_json::json!({ "number": n, "title": "t", "url": format!("https://github.com/o/r/pull/{n}"), "state": state, "baseRefName": "main", "headRefName": format!("h{n}"), "labels": { "nodes": labels } });
        let nodes = [pr(1, "MERGED", serde_json::json!([{ "name": "wip", "color": "ededed" }, { "name": "Bug", "color": "d73a4a", "description": "Something's wrong" }])), pr(2, "OPEN", serde_json::json!([]))];
        let details = lua.create_table().unwrap();
        for p in &nodes {
            details.set(p["number"].as_u64().unwrap(), val(p.clone())).unwrap();
        }
        let e = to_json(m.get::<mlua::Function>("entries").unwrap().call(("t1", val(serde_json::json!(nodes)), val(serde_json::json!([])), "x", "main", details)).unwrap());
        assert_eq!(
            e[0]["labels"],
            serde_json::json!([{ "name": "Bug", "color": "#d73a4a", "description": "Something's wrong" }, { "name": "wip", "color": "#ededed", "description": "" }]),
            "sorted A–Z, case aside"
        );
        assert!(e[1]["labels"].as_array().is_none_or(|a| a.is_empty()), "no labels: none");
        // gh's --json shape (pr view, label list) reads the same.
        let flat = to_json(m.get::<mlua::Function>("labels").unwrap().call(val(serde_json::json!({ "labels": [{ "name": "run-ci", "color": "" }] }))).unwrap());
        assert_eq!(flat, serde_json::json!([{ "name": "run-ci", "color": "", "description": "" }]));

        // The picker: the PR's own (checked), the favorites it lacks, the rest A–Z, each once.
        let l = |name: &str, color: &str| serde_json::json!({ "name": name, "color": color, "description": format!("about {name}") });
        let all = val(serde_json::json!([l("a", "#111111"), l("bug", ""), l("run-ci", "#0e8a16"), l("z", "#222222")]));
        let current = val(serde_json::json!([l("gone-from-repo", "#333333"), l("z", "#222222")]));
        let favorites = val(serde_json::json!(["run-ci", "z", "not-a-label"]));
        let (items, labels): (mlua::Value, mlua::Value) = m.get::<mlua::Function>("label_items").unwrap().call((current, favorites, all)).unwrap();
        let (items, labels) = (to_json(items), to_json(labels));
        let rows: Vec<(&str, bool, Option<&str>)> = items.as_array().unwrap().iter().map(|i| (i["label"].as_str().unwrap(), i["checked"].as_bool().unwrap(), i["color"].as_str())).collect();
        assert_eq!(
            rows,
            vec![("gone-from-repo", true, Some("#333333")), ("z", true, Some("#222222")), ("run-ci", false, Some("#0e8a16")), ("a", false, Some("#111111")), ("bug", false, None)]
        );
        assert_eq!(items[2]["detail"], "about run-ci");
        let names: Vec<&str> = labels.as_array().unwrap().iter().map(|l| l["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["gone-from-repo", "z", "run-ci", "a", "bug"], "parallel to the items");

        // Add: POST the name as is; remove: DELETE it, %-encoded in the path.
        let args = |name: &str, on: bool| to_json(m.get::<mlua::Function>("label_args").unwrap().call(("o/r", 7, name, on)).unwrap());
        assert_eq!(args("a b/ü", true), serde_json::json!(["api", "-X", "POST", "repos/o/r/issues/7/labels", "-f", "labels[]=a b/ü", "--silent"]));
        assert_eq!(args("a b/ü", false), serde_json::json!(["api", "-X", "DELETE", "repos/o/r/issues/7/labels/a%20b%2F%C3%BC", "--silent"]));
        assert_eq!(args("run-ci", false)[3], "repos/o/r/issues/7/labels/run-ci");
    }

    /// `viewer.open_pr` hands the link to the `open` handlers with the named
    /// tab's ctx, as Enter on a link in ⌘⇧P does; text that isn't a link is
    /// refused before any plugin sees it.
    #[test]
    fn viewer_open_pr_emits_open() {
        let root = std::env::temp_dir().join(format!("kt-openpr-{}", kitchen_core::util::new_id()));
        let dir = root.join("opener");
        std::fs::create_dir_all(&dir).unwrap();
        let out = root.join("out.txt");
        std::fs::write(dir.join("plugin.toml"), format!("name = \"opener\"\napi = {API_LEVEL}\n[config]\nout = {:?}\n", out.display().to_string())).unwrap();
        std::fs::write(
            dir.join("init.lua"),
            r#"
kitchen.on("open", function(ev)
  local f = io.open(kitchen.config.out, "a"); f:write(ev.text .. " " .. ev.tab .. " " .. ev.workspace .. " " .. ev.worktree .. "\n"); f:close()
end)
"#,
        )
        .unwrap();
        let (_ctx, engine) = crate::test_util::engine("local", "/x/repo", &["t1", "t2"]);
        let host = host_with(&engine, vec![root.clone()]);
        engine.set_plugins(host.clone());
        wait(&|| host.listeners("open") == ["opener"]);
        let call = |params: serde_json::Value| {
            let line = serde_json::json!({ "id": 1, "method": "viewer.open_pr", "params": params }).to_string();
            crate::api::handle_line_from(&engine, &line, false)
        };
        let resp = call(serde_json::json!({ "tab": "t2", "link": " o/r#7 " }));
        assert!(resp.ok, "{:?}", resp.error);
        assert_eq!(resp.result, serde_json::json!({ "id": "t2", "link": "o/r#7" }));
        wait(&|| std::fs::read_to_string(&out).is_ok_and(|s| !s.is_empty()));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "o/r#7 t2 w /x/repo\n");

        let resp = call(serde_json::json!({ "tab": "t1", "link": "fix retries" }));
        assert!(resp.error.as_deref().is_some_and(|e| e.contains("is not a link")), "{:?}", resp.error);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 1, "no event for a non-link");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// kitchen.pick: the picker reaches the UI, its answer the callback
    /// (1-based, nil on Esc); an answer for an older load goes nowhere.
    #[test]
    fn plugin_pick_round_trip() {
        let root = std::env::temp_dir().join(format!("kt-pick-{}", kitchen_core::util::new_id()));
        let dir = root.join("picky");
        std::fs::create_dir_all(&dir).unwrap();
        let out = root.join("out.txt");
        std::fs::write(dir.join("plugin.toml"), format!("name = \"picky\"\napi = {API_LEVEL}\n[config]\nout = {:?}\n", out.display().to_string())).unwrap();
        std::fs::write(
            dir.join("init.lua"),
            r##"
kitchen.command("go", function()
  kitchen.pick({ title = "t", items = { { label = "a" }, { label = "b", detail = "d", checked = true, color = "#ff0000" } } }, function(i)
    local f = io.open(kitchen.config.out, "a"); f:write(tostring(i) .. "\n"); f:close()
  end)
end)
"##,
        )
        .unwrap();
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![root.clone()]);
        let read = || std::fs::read_to_string(&out).unwrap_or_default();
        let picks = std::sync::Mutex::new(Vec::new());
        let next_pick = || {
            wait(&|| {
                let mut p = picks.lock().unwrap();
                p.extend(engine.take_ui_commands().into_iter().filter_map(|c| match c {
                    crate::engine::UiCommand::Pick { pick, spec } => Some((pick, spec)),
                    _ => None,
                }));
                !p.is_empty()
            });
            picks.lock().unwrap().remove(0)
        };
        let go = || {
            wait(&|| host.registry().commands.iter().any(|c| c.name == "picky.go"));
            host.invoke("picky.go", serde_json::json!({}), false).unwrap();
        };

        go();
        let (pick, spec) = next_pick();
        assert_eq!((pick.plugin.as_str(), spec.title.as_str(), spec.items.len()), ("picky", "t", 2));
        let b = &spec.items[1];
        assert_eq!((b.label.as_str(), b.detail.as_str(), b.checked, b.color.as_deref()), ("b", "d", true, Some("#ff0000")));
        assert!(!spec.items[0].checked && spec.items[0].color.is_none());
        assert!(host.picked(&pick, Some(1)));
        wait(&|| read() == "2\n");

        go();
        let (pick, _) = next_pick();
        assert!(host.picked(&pick, None));
        wait(&|| read() == "2\nnil\n");

        // A pick from before a reload: its plugin's new load never hears of it.
        go();
        let (old, _) = next_pick();
        host.reload(Some("picky")).unwrap();
        wait(&|| {
            let generation = lock(&host.slots)[0].generation;
            host.registry().commands.iter().any(|c| c.name == "picky.go") && host.current("picky", generation)
        });
        go();
        let (new, _) = next_pick();
        assert!(!host.picked(&old, Some(0)), "the load that asked is gone");
        assert!(host.picked(&new, Some(0)));
        wait(&|| read().ends_with("1\n"));
        assert_eq!(read(), "2\nnil\n1\n");
        assert!(!host.picked(&PluginPick { plugin: "nobody".into(), generation: 1, callback: 1 }, Some(0)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// github: a rate-limit refusal pauses the reads the kitchen does on its
    /// own, twice as long after each refusal that follows a pause (up to 30
    /// minutes); a call that works ends the pause.
    #[test]
    fn github_plugin_rate_limit() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        lua.load(
            r#"notes = {}
            kitchen = { on = function() end, command = function() end, keymap = function() end, every = function() return {} end, reactions = function() end, json = {}, config = {},
                        notify = function(msg) table.insert(notes, msg) end }"#,
        )
        .exec()
        .unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/github/init.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let res = |code: i64, stdout: &str, stderr: &str| lua.to_value(&serde_json::json!({ "code": code, "stdout": stdout, "stderr": stderr })).unwrap();
        let limited = || res(1, r#"{"errors":[{"type":"RATE_LIMIT","code":"graphql_rate_limit","message":"API rate limit already exceeded for user ID 1."}]}"#, "gh: API rate limit already exceeded for user ID 1.");
        let rate_limited = |r: mlua::Value| -> bool { m.get::<mlua::Function>("rate_limited").unwrap().call(r).unwrap() };
        assert!(rate_limited(limited()));
        assert!(rate_limited(res(1, "", "gh: You have exceeded a secondary rate limit. Please wait a few minutes (HTTP 403)")));
        assert!(!rate_limited(res(1, "", "error connecting to api.github.com")));
        assert!(!rate_limited(res(0, "a PR body about rate limits", "")), "an answer that worked");

        let note = |r: mlua::Value, now: i64| m.get::<mlua::Function>("note_limit").unwrap().call::<()>((r, now)).unwrap();
        let paused = |now: i64| -> bool { m.get::<mlua::Function>("paused").unwrap().call(now).unwrap() };
        let notes = || lua.globals().get::<mlua::Table>("notes").unwrap().raw_len();
        assert!(!paused(1000));
        note(limited(), 1000);
        assert!(paused(1000) && paused(1119) && !paused(1120), "2 minutes first");
        assert_eq!(notes(), 1, "said once");
        note(limited(), 1050);
        assert!(!paused(1120) && notes() == 1, "a call made before the pause changes nothing");
        note(limited(), 1200);
        assert!(paused(1439) && !paused(1440), "then 4 minutes");
        let mut now = 1440;
        for _ in 0..5 {
            note(limited(), now);
            now += 1800;
        }
        assert!(paused(now - 1) && !paused(now), "at most 30 minutes");
        note(res(1, "", "error connecting to api.github.com"), now - 10);
        assert!(paused(now - 1), "another failure keeps the pause");
        note(res(0, "{}", ""), now - 10);
        assert!(!paused(now - 9), "a call that worked ends it");
        note(limited(), now);
        assert!(paused(now + 119) && !paused(now + 120), "and the next refusal starts over at 2 minutes");

        // A reply saying fewer than 1,000 points are left pauses for 2 minutes too.
        let budget = |remaining: Option<i64>, at: i64| m.get::<mlua::Function>("note_budget").unwrap().call::<()>((remaining, at)).unwrap();
        let t = now + 10_000;
        let toasts = notes();
        budget(Some(1500), t);
        assert!(!paused(t), "plenty left");
        budget(None, t);
        assert!(!paused(t), "a reply without a rateLimit");
        budget(Some(500), t);
        assert!(paused(t + 119) && !paused(t + 120), "low: 2 minutes");
        assert_eq!(notes(), toasts, "no toast for a low budget");
    }

    /// github: the menu's query asks the details (reviewers, …) only of the
    /// PR on screen; another row keeps the details it was last seen with;
    /// a reply saying the budget is low pauses the next refresh.
    #[test]
    fn github_plugin_shown_details() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let decode = lua.create_function(|lua, s: String| lua.to_value(&serde_json::from_str::<serde_json::Value>(&s).map_err(mlua::Error::external)?)).unwrap();
        lua.globals().set("decode", decode).unwrap();
        lua.load(
            r#"on, runs, answers, menus, last_sh = {}, 0, {}, {}, ""
            kitchen = { on = function(name, fn) on[name] = fn end, command = function() end, keymap = function() end, every = function() return {} end, reactions = function() end,
                        config = {}, json = { decode = decode }, notify = function() end,
                        workspaces = function() return { { id = "w1", host = "local", repo_path = "/x/repo", github_slug = "o/r", default_branch = "main" } } end,
                        run = function(spec, cb) runs = runs + 1; last_sh = spec.sh; cb(table.remove(answers, 1)) end,
                        views = function(v) table.insert(menus, v.entries) end }"#,
        )
        .exec()
        .unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/github/init.lua");
        let _: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let row = |n: u64| serde_json::json!({ "number": n, "title": format!("t{n}"), "url": "u", "state": "OPEN", "baseRefName": "main", "headRefName": format!("h{n}") });
        let details = |n: u64, reviewer: Option<&str>| {
            let mut d = row(n);
            d["reviewRequests"] = serde_json::json!({ "nodes": reviewer.map(|r| vec![serde_json::json!({ "requestedReviewer": { "login": r } })]).unwrap_or_default() });
            d
        };
        let answer = |data: serde_json::Value| {
            let answers: mlua::Table = lua.globals().get("answers").unwrap();
            answers.push(lua.to_value(&serde_json::json!({ "code": 0, "stdout": serde_json::json!({ "data": data }).to_string(), "stderr": "" })).unwrap()).unwrap();
        };
        let ask = |shown: u64| {
            let ev = serde_json::json!({ "tab": "t1", "workspace": "w1", "host": "local", "prs": ["7", "8"], "branch": "x", "viewer": { "worktree": format!("/x/repo-kitchen-pr-{shown}") } });
            lua.globals().get::<mlua::Table>("on").unwrap().get::<mlua::Function>("views").unwrap().call::<()>(lua.to_value(&ev).unwrap()).unwrap();
        };
        let sh = || lua.globals().get::<String>("last_sh").unwrap();
        let runs = || lua.globals().get::<i64>("runs").unwrap();
        // The reviewers each row of the last menu shows.
        let reviewers = || -> Vec<Vec<String>> {
            let menus: serde_json::Value = lua.from_value(lua.globals().get("menus").unwrap()).unwrap();
            let last = menus.as_array().unwrap().last().unwrap().clone();
            last.as_array().unwrap().iter().map(|e| e["reviewers"].as_array().map(|r| r.iter().map(|r| r["name"].as_str().unwrap().to_string()).collect()).unwrap_or_default()).collect()
        };
        answer(serde_json::json!({ "repository": { "p7": row(7), "p8": row(8), "d7": details(7, Some("al")) } }));
        ask(7);
        assert!(sh().contains("d7: pullRequest(number: 7)") && !sh().contains("d8:"), "details for #7 only");
        assert_eq!(reviewers(), vec![vec!["@al".to_string()], vec![]]);
        answer(serde_json::json!({ "repository": { "p7": row(7), "p8": row(8), "d8": details(8, None) }, "rateLimit": { "remaining": 500 } }));
        ask(8);
        assert!(sh().contains("d8: pullRequest(number: 8)") && !sh().contains("d7:"));
        assert_eq!(reviewers(), vec![vec!["@al".to_string()], vec![]], "#7 keeps its last-seen reviewers");
        ask(8);
        assert_eq!(runs(), 2, "500 points left: the next refresh waits");
        assert_eq!(reviewers(), vec![vec!["@al".to_string()], vec![]], "and keeps the menu");
    }

    /// github: while GitHub refuses for a rate limit, the PR menu keeps its
    /// last entries, and paused reads run no gh at all.
    #[test]
    fn github_plugin_menu_rate_limited() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let decode = lua.create_function(|lua, s: String| lua.to_value(&serde_json::from_str::<serde_json::Value>(&s).map_err(mlua::Error::external)?)).unwrap();
        lua.globals().set("decode", decode).unwrap();
        lua.load(
            r#"on, runs, answers, menus = {}, 0, {}, {}
            kitchen = { on = function(name, fn) on[name] = fn end, command = function() end, keymap = function() end, every = function() return {} end, reactions = function() end,
                        config = {}, json = { decode = decode }, notify = function() end,
                        workspaces = function() return { { id = "w1", github_slug = "o/r", default_branch = "main" } } end,
                        run = function(spec, cb) runs = runs + 1; cb(table.remove(answers, 1)) end,
                        views = function(v) table.insert(menus, v.entries) end }"#,
        )
        .exec()
        .unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/github/init.lua");
        let _: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let answer = |code: i64, stdout: serde_json::Value| {
            let answers: mlua::Table = lua.globals().get("answers").unwrap();
            answers.push(lua.to_value(&serde_json::json!({ "code": code, "stdout": stdout.to_string(), "stderr": "" })).unwrap()).unwrap();
        };
        let ask = || {
            let ev = lua.to_value(&serde_json::json!({ "tab": "t1", "workspace": "w1", "prs": ["5"], "branch": "x" })).unwrap();
            lua.globals().get::<mlua::Table>("on").unwrap().get::<mlua::Function>("views").unwrap().call::<()>(ev).unwrap();
        };
        let runs = || lua.globals().get::<i64>("runs").unwrap();
        let labels = || -> Vec<Vec<String>> {
            let menus: serde_json::Value = lua.from_value(lua.globals().get("menus").unwrap()).unwrap();
            menus.as_array().unwrap().iter().map(|m| m.as_array().map(|m| m.iter().map(|e| e["label"].as_str().unwrap().to_string()).collect()).unwrap_or_default()).collect()
        };
        let pr = serde_json::json!({ "number": 5, "title": "t", "state": "OPEN", "baseRefName": "main", "headRefName": "a", "url": "u" });
        answer(0, serde_json::json!({ "data": { "repository": { "p5": pr } } }));
        ask();
        answer(1, serde_json::json!({ "errors": [{ "type": "RATE_LIMIT", "message": "API rate limit already exceeded for user ID 1." }] }));
        ask();
        assert_eq!(runs(), 2);
        ask();
        assert_eq!(runs(), 2, "paused: no gh");
        assert_eq!(labels(), vec![vec!["#5 t".to_string()]; 3], "the last menu stays");
    }

    /// github: the query, the menu's approval check, and the file list's
    /// reviewers and checks.
    #[test]
    fn github_plugin_review() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        lua.load(
            r#"kitchen = { on = function() end, command = function() end, keymap = function() end, every = function() return {} end, reactions = function() end, json = {},
                config = { owners_status = "[Blocking] Ownership Requirements" } }"#,
        )
        .exec()
        .unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/github/init.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let q: String = m.get::<mlua::Function>("query").unwrap().call(("o/r", lua.to_value(&serde_json::json!([12])).unwrap(), 12)).unwrap();
        assert!(
            q.contains(r#"commits(last: 1) { nodes { commit { status { owners: context(name: "[Blocking] Ownership Requirements") { state } } statusCheckRollup {"#),
            "the owners status: {q}"
        );
        assert!(q.contains("isRequired(pullRequestNumber: 12)"), "required for this PR: {q}");
        assert!(q.contains("reviewRequests(first: 20)") && q.contains("latestOpinionatedReviews(first: 20)"), "the reviewers too: {q}");

        // M.approved(pr): the owners status, else GitHub's review decision.
        let approved = |state: &str, decision: Option<&str>, owners: Option<&str>| -> bool {
            let status = owners.map(|o| serde_json::json!({ "owners": { "state": o } }));
            let pr = serde_json::json!({ "state": state, "reviewDecision": decision, "commits": { "nodes": [{ "commit": { "status": status } }] } });
            // As kitchen.json.decode hands it over: GitHub's nulls are nil.
            let pr = lua.to_value_with(&pr, mlua::serde::SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false)).unwrap();
            m.get::<mlua::Function>("approved").unwrap().call(pr).unwrap()
        };
        assert!(approved("OPEN", Some("REVIEW_REQUIRED"), Some("SUCCESS")), "the owners status wins");
        assert!(!approved("OPEN", Some("APPROVED"), Some("PENDING")));
        assert!(approved("OPEN", Some("APPROVED"), None), "no owners status: GitHub's decision");
        assert!(!approved("OPEN", Some("CHANGES_REQUESTED"), None));
        assert!(!approved("OPEN", None, None), "a repo that requires no review");
        assert!(!approved("MERGED", Some("APPROVED"), Some("SUCCESS")), "a merged PR waits on nothing");
        let c = |state: &str, label: &str, note: &str| (state.to_string(), label.to_string(), note.to_string());

        // M.reviewers: whom the PR waits on and heard from, a team with its
        // members (not the author).
        let pr_with = |decision: &str, extra: serde_json::Value| {
            let mut pr = serde_json::json!({ "state": "OPEN", "reviewDecision": decision, "author": { "login": "me" } });
            pr.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            lua.to_value_with(&pr, mlua::serde::SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false)).unwrap()
        };
        let reviewers = |pr: mlua::Value| -> Vec<(String, String, String, Vec<String>)> {
            let list: serde_json::Value = lua.from_value(m.get::<mlua::Function>("reviewers").unwrap().call(pr).unwrap()).unwrap();
            let list = list.as_array().cloned().unwrap_or_default();
            let s = |v: &serde_json::Value| v.as_str().unwrap().to_string();
            // A team's name is marked with a "+".
            let name = |r: &serde_json::Value| if r["team"] == true { format!("+{}", s(&r["name"])) } else { s(&r["name"]) };
            list.iter().map(|r| (s(&r["state"]), name(r), s(&r["status"]), r["members"].as_array().map(|a| a.iter().map(s).collect()).unwrap_or_default())).collect()
        };
        let r = |state: &str, name: &str, status: &str, members: &[&str]| (state.to_string(), name.to_string(), status.to_string(), members.iter().map(|m| m.to_string()).collect::<Vec<_>>());
        let team = serde_json::json!({ "slug": "pplx_aster", "members": {
            "nodes": [{ "login": "me", "name": "Me" }, { "login": "paul", "name": "Paul F" }, { "login": "max", "name": null }] } });
        let requested = serde_json::json!({ "reviewRequests": { "nodes": [
            { "asCodeOwner": true, "requestedReviewer": team },
            { "asCodeOwner": false, "requestedReviewer": { "login": "dan", "name": "Dan" } },
            { "asCodeOwner": false, "requestedReviewer": {} },
            { "asCodeOwner": false, "requestedReviewer": { "slug": "solo", "members": { "nodes": [{ "login": "me" }] } } },
        ] } });
        assert_eq!(
            reviewers(pr_with("REVIEW_REQUIRED", requested)),
            vec![
                r("waiting", "+pplx_aster", "requested · code owner", &["Paul F", "@max"]),
                r("waiting", "@dan", "requested", &[]),
                r("waiting", "+solo", "requested", &[]),
            ],
            "a bot (no login, no slug) is left out"
        );
        let reviewed = serde_json::json!({ "latestOpinionatedReviews": { "nodes": [
            { "state": "APPROVED", "author": { "login": "paul" } }, { "state": "CHANGES_REQUESTED", "author": { "login": "max" } }, { "state": "COMMENTED", "author": { "login": "x" } },
        ] } });
        assert_eq!(reviewers(pr_with("CHANGES_REQUESTED", reviewed)), vec![r("done", "@paul", "approved", &[]), r("needed", "@max", "changes requested", &[])]);

        // M.gates: the required checks keeping the PR from merging, failed
        // first, then running, then queued, or one row once they all passed.
        let gates = |contexts: serde_json::Value| -> Vec<(String, String, String)> {
            let pr = pr_with("APPROVED", serde_json::json!({ "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "contexts": { "nodes": contexts } } } }] } }));
            let list: serde_json::Value = lua.from_value(m.get::<mlua::Function>("gates").unwrap().call(pr).unwrap()).unwrap();
            let list = list.as_array().cloned().unwrap_or_default();
            list.iter().map(|g| (g["state"].as_str().unwrap().into(), g["label"].as_str().unwrap().into(), g["note"].as_str().unwrap().into())).collect()
        };
        let run = |name: &str, status: &str, conclusion: Option<&str>, required: bool| serde_json::json!({ "name": name, "status": status, "conclusion": conclusion, "isRequired": required });
        let st = |context: &str, state: &str, description: &str, required: bool| serde_json::json!({ "context": context, "state": state, "description": description, "isRequired": required });
        assert_eq!(
            gates(serde_json::json!([
                st("[Blocking] Ownership Requirements", "PENDING", "Waiting for team review: team-x", true),
                run("lint", "IN_PROGRESS", None, true),
                run("deploy", "WAITING", None, true),
                st("[Blocking] Build, Test and Lint", "PENDING", "Build #8553402 started", true),
                st("[Blocking] Functional Tests", "PENDING", "Build #8553404 scheduled", true),
                st("Stellar Code Review", "PENDING", "Stellar Code Review is running", true),
                st("atlantis/apply-gate", "FAILURE", "still need an apply", true),
                run("build", "COMPLETED", Some("TIMED_OUT"), true),
                run("old", "COMPLETED", Some("STALE"), true),
                run("eval", "COMPLETED", Some("FAILURE"), false),
                st("[Blocking] Tests", "SUCCESS", "passed", true),
            ])),
            vec![
                c("failed", "atlantis/apply-gate", "still need an apply"),
                c("failed", "build", ""),
                c("running", "lint", ""),
                c("running", "[Blocking] Build, Test and Lint", "Build #8553402 started"),
                c("running", "Stellar Code Review", "Stellar Code Review is running"),
                c("queued", "[Blocking] Ownership Requirements", "Waiting for team review: team-x"),
                c("queued", "deploy", ""),
                c("queued", "[Blocking] Functional Tests", "Build #8553404 scheduled"),
                c("queued", "old", ""),
            ],
            "a check no rule requires blocks nothing"
        );
        assert_eq!(
            gates(serde_json::json!([st("[Blocking] Tests", "SUCCESS", "passed", true), run("skip", "COMPLETED", Some("SKIPPED"), true), run("eval", "COMPLETED", Some("FAILURE"), false)])),
            vec![c("done", "all 2 required checks passed", "")]
        );
        assert_eq!(gates(serde_json::json!([run("ci", "COMPLETED", Some("FAILURE"), false)])), vec![c("failed", "ci", "")], "nothing required: every check counts");
        assert_eq!(gates(serde_json::json!([run("ci", "COMPLETED", Some("SUCCESS"), false)])), vec![c("done", "the check passed", "")]);
        assert_eq!(gates(serde_json::json!([])), vec![], "no checks at all");

        // M.merging: GitHub's merge queue (its state, place, who queued it,
        // the time left) or Trunk's running check; M.gates puts it first.
        let queued = |entry: serde_json::Value, contexts: serde_json::Value| pr_with("APPROVED", serde_json::json!({ "mergeQueueEntry": entry, "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "contexts": { "nodes": contexts } } } }] } }));
        let merging = |pr: mlua::Value| -> Option<(String, String)> {
            let r: serde_json::Value = lua.from_value(m.get::<mlua::Function>("merging").unwrap().call(pr).unwrap()).unwrap();
            r.as_object().map(|r| (r["label"].as_str().unwrap().into(), r["note"].as_str().unwrap().into()))
        };
        let pair = |label: &str, note: &str| Some((label.to_string(), note.to_string()));
        let entry = serde_json::json!({ "state": "QUEUED", "position": 2, "estimatedTimeToMerge": 340, "enqueuer": { "login": "al" } });
        assert_eq!(merging(queued(entry.clone(), serde_json::json!([]))), pair("merging · #2 in the queue", "queued by @al · about 6 min left"));
        let checking = serde_json::json!({ "state": "AWAITING_CHECKS", "position": 1, "estimatedTimeToMerge": null, "enqueuer": null });
        assert_eq!(merging(queued(checking, serde_json::json!([]))), pair("merging · queue checks running", ""), "GitHub's nulls are nil");
        let trunk = |status: &str, conclusion: Option<&str>, required: bool| run("Trunk Merge Queue (main)", status, conclusion, required);
        let owners = st("[Blocking] Ownership Requirements", "SUCCESS", "", true);
        assert_eq!(
            merging(queued(serde_json::Value::Null, serde_json::json!([owners.clone(), trunk("IN_PROGRESS", None, false)]))),
            pair("merging · in the Trunk queue", "Trunk Merge Queue (main)"),
            "a commit status (no name) beside Trunk's run"
        );
        assert_eq!(merging(queued(serde_json::Value::Null, serde_json::json!([trunk("COMPLETED", Some("SUCCESS"), false)]))), None, "out of the queue");
        let merged = serde_json::json!({ "state": "MERGED", "mergeQueueEntry": entry });
        let merged = lua.to_value_with(&merged, mlua::serde::SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false)).unwrap();
        assert_eq!(merging(merged), None, "a merged PR is in no queue");
        let gates_of = |pr: mlua::Value| -> Vec<(String, String, String)> {
            let list: serde_json::Value = lua.from_value(m.get::<mlua::Function>("gates").unwrap().call(pr).unwrap()).unwrap();
            let list = list.as_array().cloned().unwrap_or_default();
            list.iter().map(|g| (g["state"].as_str().unwrap().into(), g["label"].as_str().unwrap().into(), g["note"].as_str().unwrap().into())).collect()
        };
        let lint = run("lint", "COMPLETED", Some("FAILURE"), false);
        assert_eq!(
            gates_of(queued(serde_json::Value::Null, serde_json::json!([trunk("IN_PROGRESS", None, false), lint.clone()]))),
            vec![c("merging", "merging · in the Trunk queue", "Trunk Merge Queue (main)"), c("failed", "lint", "")],
            "nothing required: Trunk's own run isn't a waiting check"
        );
        assert_eq!(
            gates_of(queued(serde_json::Value::Null, serde_json::json!([trunk("IN_PROGRESS", None, true), lint]))),
            vec![c("merging", "merging · in the Trunk queue", "Trunk Merge Queue (main)")],
            "a required Trunk run still means the repo requires checks"
        );

        // M.unresolved: each file's unresolved threads on the current code.
        let unresolved = |threads: serde_json::Value| -> std::collections::BTreeMap<String, u64> {
            let r: serde_json::Value = lua.from_value(m.get::<mlua::Function>("unresolved").unwrap().call(pr_with("APPROVED", threads)).unwrap()).unwrap();
            r.as_array().cloned().unwrap_or_default().iter().map(|e| (e["path"].as_str().unwrap().to_string(), e["count"].as_u64().unwrap())).collect()
        };
        let thread = |path: Option<&str>, resolved: bool, outdated: bool| serde_json::json!({ "path": path, "isResolved": resolved, "isOutdated": outdated });
        assert_eq!(
            unresolved(serde_json::json!({ "reviewThreads": { "nodes": [
                thread(Some("a.py"), false, false), thread(Some("a.py"), false, false),
                thread(Some("b.py"), false, false), thread(Some("b.py"), true, false),
                thread(Some("c.py"), false, true), thread(None, false, false),
            ] } })),
            [("a.py".to_string(), 2), ("b.py".to_string(), 1)].into(),
            "resolved and outdated threads don't count"
        );
        assert!(unresolved(serde_json::json!({})).is_empty(), "no reviewThreads");
    }

    /// github: a PR's description as the page the file list's Description
    /// row shows, its body as it is (the viewer renders it as GitHub does).
    #[test]
    fn github_plugin_description() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        lua.load(
            r#"kitchen = { on = function() end, command = function() end, keymap = function() end, every = function() return {} end, reactions = function() end, config = {}, json = {} }"#,
        )
        .exec()
        .unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/github/init.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let description: mlua::Function = m.get("description").unwrap();
        let mut info = serde_json::json!({ "number": 12, "title": "Add retries", "author": { "login": "al" }, "state": "OPEN", "isDraft": true,
            "baseRefName": "main", "headRefName": "al/retry", "additions": 40, "deletions": 3, "url": "https://github.com/o/r/pull/12", "body": "" });
        let page: String = description.call(lua.to_value(&info).unwrap()).unwrap();
        assert_eq!(
            page,
            "# Add retries\n\n**#12** · @al · draft · `main` ← `al/retry` · +40 −3\n\n[https://github.com/o/r/pull/12](https://github.com/o/r/pull/12)\n\n---\n\n_No description provided._\n"
        );
        info["body"] = "Fixes #3.\r\n<!-- hint -->".into();
        let page: String = description.call(lua.to_value(&info).unwrap()).unwrap();
        assert!(page.ends_with("---\n\nFixes #3.\n<!-- hint -->\n"), "the body as GitHub has it: {page}");
    }

    /// github: the PR thread as Conversation entries (comments and reviews
    /// with text, oldest first), each Atlantis project's latest state, and
    /// the comment box's suggestions from it.
    #[test]
    fn github_plugin_conversation() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        lua.load(r#"kitchen = { on = function() end, command = function() end, keymap = function() end, every = function() return {} end, reactions = function() end, config = {}, json = {} }"#).exec().unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/github/init.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let call = |f: &str, args: serde_json::Value| -> serde_json::Value {
            let f: mlua::Function = m.get(f).unwrap();
            let args: Vec<mlua::Value> = args.as_array().unwrap().iter().map(|a| lua.to_value(a).unwrap()).collect();
            let out: mlua::Value = f.call(mlua::MultiValue::from_vec(args)).unwrap();
            lua.from_value(out).unwrap()
        };

        // Comments and reviews with text, by time; empty approvals and pending reviews stay out.
        let node = |id: &str, who: &str, kind: &str, body: &str| serde_json::json!({ "id": id, "url": format!("https://gh/{id}"), "author": { "__typename": kind, "login": who, "avatarUrl": format!("https://a/{who}") }, "authorAssociation": if kind == "Bot" { "NONE" } else { "CONTRIBUTOR" }, "body": body, "reactionGroups": [] });
        let mut plan = node("IC_2", "atlantis", "Bot", "Ran Plan for dir: `infra/prod` workspace: `default`\r\n\r\nPlan: 1 to add, 2 to change, 0 to destroy.");
        plan["createdAt"] = "2026-12-04T12:05:00Z".into();
        plan["reactionGroups"] = serde_json::json!([
            { "content": "EYES", "viewerHasReacted": false, "reactors": { "totalCount": 1, "nodes": [{ "__typename": "Bot", "login": "claude", "avatarUrl": "https://a/claude" }] } },
            { "content": "THUMBS_UP", "viewerHasReacted": true, "reactors": { "totalCount": 3, "nodes": [{ "__typename": "User", "login": "me", "avatarUrl": "https://a/me" }] } },
            { "content": "HEART", "viewerHasReacted": false, "reactors": { "totalCount": 0, "nodes": [] } },
        ]);
        let mut first = node("IC_1", "al", "User", "atlantis plan");
        first["createdAt"] = "2026-12-04T12:03:00Z".into();
        let review = |id: &str, who: &str, body: &str, state: &str, at: &str| {
            let mut r = node(id, who, "User", body);
            r["state"] = state.into();
            r["submittedAt"] = at.into();
            r
        };
        let p = serde_json::json!({ "author": { "login": "al" }, "comments": { "nodes": [plan, first] }, "reviews": { "nodes": [
            review("PRR_7", "bo", "lgtm", "APPROVED", "2026-12-04T12:04:00Z"),
            review("PRR_8", "cy", "", "APPROVED", "2026-12-04T12:06:00Z"),
            review("PRR_9", "dee", "draft", "PENDING", "2026-12-04T12:07:00Z"),
        ] } });
        let entries = call("conversation", serde_json::json!([p]));
        let ids: Vec<&str> = entries.as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["IC_1", "PRR_7", "IC_2"]);
        assert_eq!((entries[0]["verb"].as_str(), entries[0]["react"].as_str()), (Some("commented"), Some("IC_1")));
        assert_eq!((entries[0]["url"].as_str(), entries[1]["url"].as_str()), (Some("https://gh/IC_1"), Some("https://gh/PRR_7")), "yy copies an entry's link");
        assert_eq!(entries[0]["labels"], serde_json::json!([{ "text": "Author" }, { "text": "Contributor" }]));
        assert_eq!((entries[1]["review"].as_str(), entries[1]["verb"].as_str()), (Some("approved"), Some("approved these changes")));
        assert_eq!(entries[2]["author"]["bot"], true);
        assert_eq!(entries[2]["labels"], serde_json::json!([{ "text": "plan ready", "tone": "success" }]), "Atlantis's status");
        assert_eq!(entries[2]["body"], "Ran Plan for dir: `infra/prod` workspace: `default`\n\nPlan: 1 to add, 2 to change, 0 to destroy.");
        assert_eq!(
            entries[2]["reactions"],
            serde_json::json!([{ "emoji": "👍", "key": "THUMBS_UP", "mine": true }, { "emoji": "👀", "key": "EYES", "mine": false }]),
            "GitHub's order; none without reactors; no count, no reactors"
        );
        assert!(!m.get::<mlua::Function>("thread_query").unwrap().call::<String>(("o/r", 1)).unwrap().contains("avatarUrl(size: 32)"), "no reactors' pictures: 1 point, not 103");

        // Atlantis: a multi-project plan, then an apply of one of them.
        let multi = "Ran Plan for 3 projects:\n\n1. project: `infra-prod` dir: `infra/prod` workspace: `default`\n1. dir: `infra/staging` workspace: `staging`\n1. dir: `data` workspace: `default`\n\n---\n\n\
### 1. project: `infra-prod` dir: `infra/prod` workspace: `default`\n<details><summary>Show Output</summary>\n\n```diff\n+ x\n```\n</details>\n\n* :arrow_forward: To **apply** this plan, comment:\n  ```shell\n  atlantis apply -p infra-prod\n  ```\n\nPlan: 1 to add, 0 to change, 0 to destroy.\n\n---\n\
### 2. dir: `infra/staging` workspace: `staging`\n**Plan Error**\n```\nboom\n```\n\n---\n\
### 3. dir: `data` workspace: `default`\n```diff\nNo changes. Your infrastructure matches the configuration.\n```\n\n---\n\
### Plan Summary\n\n3 projects, 1 with changes, 1 with no changes, 1 failed\n\n* :fast_forward: To **apply** all unapplied plans from this Pull Request, comment:\n  ```shell\n  atlantis apply\n  ```\n";
        let projects = call("atlantis_comment", serde_json::json!([multi]));
        let got: Vec<(&str, &str, &str)> = projects.as_array().unwrap().iter().map(|p| (p["key"].as_str().unwrap(), p["flags"].as_str().unwrap(), p["state"].as_str().unwrap())).collect();
        assert_eq!(got, [("infra-prod", "-p infra-prod", "planned"), ("infra/staging:staging", "-d infra/staging -w staging", "plan failed"), ("data:default", "-d data", "no changes")]);
        assert_eq!(projects[0]["detail"], "+1 ~0 −0");
        assert_eq!(call("atlantis_comment", serde_json::json!(["lgtm"])), serde_json::Value::Null, "not Atlantis");

        let thread = serde_json::json!([
            { "id": 1, "body": multi, "created_at": "2026-12-04T12:05:00Z" },
            { "id": 2, "body": "Ran Apply for project: `infra-prod` dir: `infra/prod` workspace: `default`\n\n```diff\nApply complete!\n```", "created_at": "2026-12-04T12:20:00Z" },
            { "id": 3, "body": "Ran Plan for dir: `infra/staging` workspace: `staging`\n\nPlan: 0 to add, 1 to change, 0 to destroy.", "created_at": "2026-12-04T12:30:00Z" },
        ]);
        let state = call("atlantis", serde_json::json!([thread]));
        let got: Vec<(&str, &str)> = state.as_array().unwrap().iter().map(|p| (p["key"].as_str().unwrap(), p["state"].as_str().unwrap())).collect();
        assert_eq!(got, [("infra-prod", "applied"), ("infra/staging:staging", "planned"), ("data:default", "no changes")], "each project's latest state, in first-named order");

        let sugg = call("suggestions", serde_json::json!([state]));
        let got: Vec<(&str, bool)> = sugg.as_array().unwrap().iter().map(|s| (s["text"].as_str().unwrap(), s["dim"].as_bool().unwrap())).collect();
        assert_eq!(
            got,
            [
                ("atlantis apply -d infra/staging -w staging", false),
                ("atlantis apply -p infra-prod", true),
                ("atlantis apply -d data", true),
                ("atlantis apply", false),
                ("atlantis plan", false),
                ("atlantis plan -p infra-prod", false),
                ("atlantis plan -d infra/staging -w staging", false),
                ("atlantis plan -d data", false),
                ("atlantis unlock", false),
            ]
        );
        assert!(sugg[0]["detail"].as_str().unwrap().starts_with("+0 ~1 −0 · "), "{}", sugg[0]["detail"]);
        assert_eq!(sugg[3]["detail"], "1 plan to apply");
        assert_eq!(call("suggestions", serde_json::json!([])), serde_json::json!({}), "no Atlantis on the PR: no suggestions (an empty table)");
        let status = |states: &[&str]| call("status_label", serde_json::json!([states.iter().map(|s| serde_json::json!({ "state": s })).collect::<Vec<_>>()]));
        assert_eq!(status(&["planned", "plan failed"]), serde_json::json!({ "text": "plan failed", "tone": "danger" }));
        assert_eq!(status(&["applied"]), serde_json::json!({ "text": "applied", "tone": "success" }));
        assert_eq!(status(&["no changes"]), serde_json::json!({ "text": "no changes" }));
    }

    fn prune_module(lua: &mlua::Lua) -> mlua::Table {
        lua.load("kitchen = { on = function() end, command = function() end, every = function() return {} end, config = {}, json = {} }").exec().unwrap();
        preload_util(lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/prune-worktrees/init.lua");
        lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap()
    }

    /// prune-worktrees: which worktrees are candidates, how a probe reads,
    /// what the verdict is, and the guarded branch delete.
    #[test]
    fn prune_plugin_decides_what_to_remove() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let m = prune_module(&lua);
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        let val = |j: serde_json::Value| lua.to_value(&j).unwrap();

        let list = val(serde_json::json!([
            { "path": "/r/air", "branch": "main", "head": "a", "role": "main" },
            { "path": "/r/air-kitchen-spare", "head": "b", "role": "spare" },
            { "path": "/r/air-tabbed", "branch": "william/tabbed", "head": "c", "role": "edit", "tab": "t1" },
            { "path": "/r/air-moved", "branch": "william/open-elsewhere", "head": "d", "role": "edit" },
            { "path": "/r/air-named", "head": "e", "role": "edit" },
            { "path": "/r/air-shell", "branch": "william/shell", "head": "f", "role": "edit" },
            { "path": "/r/air-tmp", "branch": "william/tmp", "head": "g", "role": "edit" },
            { "path": "/r/air-good", "branch": "william/good", "head": "h", "role": "edit" },
            { "path": "/r/air-detached", "head": "i", "role": "edit" },
            { "path": "/r/air-plain", "branch": "william/plain", "head": "j", "role": "edit" },
            { "path": "/r/air-kitchen-pr-7", "head": "k", "role": "edit", "viewed": true },
        ]));
        // Tabs whose worktree path git spells differently: matched by branch / name.
        let tabs = val(serde_json::json!([
            { "worktree": "/private/r/air-other", "branch": "william/open-elsewhere" },
            { "worktree": "/private/r/air-named" },
        ]));
        // A pane deep in air-shell, one in air-tmp spelled /private, one in a
        // sibling whose name merely starts with air-good.
        let panes = val(serde_json::json!(["/r/air-shell/src/lib", "/private/r/air-tmp", "/r/air-good2"]));
        let got = to_json(m.get::<mlua::Function>("candidates").unwrap().call((list, tabs, panes)).unwrap());
        assert_eq!(
            got,
            serde_json::json!([
                { "path": "/r/air-good", "branch": "william/good", "head": "h" },
                { "path": "/r/air-detached", "head": "i" },
                { "path": "/r/air-plain", "branch": "william/plain", "head": "j" },
            ])
        );

        let parse: mlua::Function = m.get("parse_probe").unwrap();
        let p = to_json(parse.call("touched 0\ncontained 1\non_default 0\n").unwrap());
        assert_eq!(p, serde_json::json!({ "touched": false, "contained": true, "on_default": false }));
        assert_eq!(to_json(parse.call("touched 0\ncontained 1\n").unwrap()), serde_json::Value::Null, "truncated: the probe failed");

        let verdict: mlua::Function = m.get("verdict").unwrap();
        let judge = |branch: Option<&str>, probe: serde_json::Value| -> (String, String, bool) {
            let mut wt = serde_json::json!({ "path": "/r/x", "head": "abc" });
            if let Some(b) = branch {
                wt["branch"] = b.into();
            }
            let wt = val(wt);
            let probe = if probe.is_null() { mlua::Value::Nil } else { val(probe) };
            let v = to_json(verdict.call((wt, probe, "main")).unwrap());
            (v["action"].as_str().unwrap().into(), v["why"].as_str().unwrap().into(), v["delete_branch"].as_bool().unwrap_or(false))
        };
        let probe = |touched: bool, contained: bool, on_default: bool| serde_json::json!({ "touched": touched, "contained": contained, "on_default": on_default });
        let keep = |why: &str| ("keep".to_string(), why.to_string(), false);
        let remove = |delete: bool| ("remove".to_string(), "idle".to_string(), delete);
        assert_eq!(judge(Some("b"), serde_json::Value::Null), keep("probe failed"));
        assert_eq!(judge(Some("b"), probe(true, true, true)), keep("touched recently"));
        assert_eq!(judge(None, probe(false, false, false)), keep("detached commits on no ref"));
        assert_eq!(judge(None, probe(false, true, true)), remove(false), "detached: no branch to delete");
        assert_eq!(judge(Some("b"), probe(false, true, true)), remove(true));
        assert_eq!(judge(Some("main"), probe(false, true, true)), remove(false), "never the default branch");
        assert_eq!(judge(Some("b"), probe(false, true, false)), remove(false), "unmerged commits stay on the branch");

        let del: String = m.get::<mlua::Function>("delete_branch_sh").unwrap().call(("william/x'y", "abc")).unwrap();
        assert_eq!(del, r#"[ "$(git rev-parse --verify -q 'refs/heads/william/x'\''y')" = 'abc' ] && git branch -D 'william/x'\''y'"#);
    }

    /// prune-worktrees: the probe script against a real repo, so a find/xargs
    /// slip can't read fresh work as idle (it's removed with --force).
    #[test]
    fn prune_probe_reads_a_real_worktree() {
        let lua = mlua::Lua::new();
        let m = prune_module(&lua);
        let script: String = m.get::<mlua::Function>("probe_sh").unwrap().call((4320, "refs/remotes/origin/main")).unwrap();
        let repo = crate::test_util::TestRepo::with_files(&[("a.txt", "a")]);
        let wt = format!("{}-wt", repo.path());
        let det = format!("{}-det", repo.path());
        repo.sh(&format!("git worktree add -q -b b {wt} && git worktree add -q --detach {det} && git -C {det} commit -q --allow-empty -m loose"));
        let probe = |dir: &str| -> (bool, String) {
            let out = std::process::Command::new("sh").arg("-c").arg(&script).current_dir(dir).output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let run = |dir: &str, sh: &str| assert!(std::process::Command::new("sh").arg("-c").arg(sh).current_dir(dir).status().unwrap().success());
        // Everything the probe looks at, years old: the reflog's entry times
        // and the changed files' mtimes.
        let backdate = |dir: &str| {
            run(
                dir,
                r#"h=$(git rev-parse --git-path logs/HEAD); if [ -f "$h" ]; then sed 's/> [0-9]* /> 1577836800 /' "$h" > "$h.new" && mv "$h.new" "$h"; fi; git ls-files -z -m -o --exclude-standard | xargs -0 touch -t 202001010000 2>/dev/null; true"#,
            )
        };

        assert_eq!(probe(&wt), (true, "touched 1\ncontained 1\non_default 1\n".into()), "just checked out");
        backdate(&wt);
        assert_eq!(probe(&wt).1, "touched 0\ncontained 1\non_default 1\n");
        // git gc rewrites every reflog (a fresh mtime); its entries stay old.
        run(&wt, "git reflog expire --all --expire=never && touch \"$(git rev-parse --git-path logs/HEAD)\"");
        assert_eq!(probe(&wt).1, "touched 0\ncontained 1\non_default 1\n", "a reflog rewritten by gc is not a touch");
        run(&wt, "rm \"$(git rev-parse --git-path logs/HEAD)\"");
        assert_eq!(probe(&wt), (true, "touched 0\ncontained 1\non_default 1\n".into()), "no reflog, nothing changed");
        // The first path after logs/HEAD: catches a list that isn't NUL-separated.
        std::fs::write(format!("{wt}/new.txt"), "x").unwrap();
        assert!(probe(&wt).1.starts_with("touched 1\n"), "a fresh untracked file");
        std::fs::remove_file(format!("{wt}/new.txt")).unwrap();
        std::fs::write(format!("{wt}/a.txt"), "edited").unwrap();
        assert!(probe(&wt).1.starts_with("touched 1\n"), "a fresh edit");
        backdate(&wt);
        assert!(probe(&wt).1.starts_with("touched 0\n"), "an old edit");

        assert_eq!(probe(&det).1, "touched 1\ncontained 0\non_default 0\n", "a commit on no ref");
        // A fresh reflog settles it before the files are listed: with an
        // index git can't read, the probe still answers. With an old reflog
        // the listing runs, fails, and so does the probe (the worktree stays).
        run(&wt, "git checkout -q -b fresh && printf broken > \"$(git rev-parse --git-path index)\"");
        assert_eq!(probe(&wt), (true, "touched 1\ncontained 1\non_default 1\n".into()), "no listing after a fresh checkout");
        backdate(&wt);
        let (ok, out) = probe(&wt);
        assert!(!ok && out.is_empty(), "an old reflog: the listing runs and fails ({out})");
        let (ok, out) = probe(&std::env::temp_dir().display().to_string());
        assert!(!ok && out.is_empty(), "outside a repo: fail, print nothing ({out})");
        let _ = std::fs::remove_dir_all(&wt);
        let _ = std::fs::remove_dir_all(&det);
    }

    /// prune-worktrees: the `git worktree prune` each pass starts with forgets
    /// a worktree whose directory is gone, never one that exists or that
    /// someone locked; a dead `git worktree add`'s "initializing" lock is
    /// lifted only once its directory is gone and the lock is old.
    #[test]
    fn prune_plugin_forgets_only_missing_worktrees() {
        let lua = mlua::Lua::new();
        let m = prune_module(&lua);
        let repo = crate::test_util::TestRepo::with_files(&[("a.txt", "a")]);
        let wt = |name: &str| format!("{}-{name}", repo.path());
        let add = |name: &str, setup: &str| {
            let (path, lock) = (wt(name), format!(".git/worktrees/$(basename {})/locked", wt(name)));
            repo.sh(&format!("git worktree add -q -b {name} {path} && {}", setup.replace("{path}", &path).replace("{lock}", &lock)));
        };
        let old = "touch -t 202001010000 {lock}";
        add("open", "true");
        add("gone", "rm -rf {path}");
        add("mine", &format!("git worktree lock {{path}} && {old} && rm -rf {{path}}"));
        add("fresh", "git worktree lock --reason initializing {path} && rm -rf {path}");
        add("stuck", &format!("git worktree lock --reason initializing {{path}} && {old} && rm -rf {{path}}"));
        add("busy", &format!("git worktree lock --reason initializing {{path}} && {old}"));
        repo.sh(&format!("git -c worktree.useRelativePaths=true worktree add -q -b relative {}", wt("relative")));
        repo.sh(&format!("git worktree lock --reason initializing {0} && touch -t 202001010000 .git/worktrees/$(basename {0})/locked && rm -rf {0}", wt("relative")));

        let script: String = m.get::<mlua::Function>("forget_missing_sh").unwrap().call(360).unwrap();
        let out = std::process::Command::new("sh").arg("-c").arg(&script).current_dir(repo.path()).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
        let mut unlocked: Vec<&str> = stdout.lines().filter_map(|l| l.strip_prefix("unlocked ")).filter_map(|p| p.rsplit('-').next()).collect();
        unlocked.sort();
        assert_eq!(unlocked, ["relative", "stuck"], "{stdout}");
        for name in ["gone", "stuck", "relative"] {
            assert!(stderr.contains(&format!("-{name}: ")), "{name} forgotten: {stderr}");
        }
        let list = std::process::Command::new("git").args(["-C", &repo.path(), "worktree", "list", "--porcelain"]).output().unwrap();
        // (git spells the temp dir /private/var on macOS: compare the ends)
        let mut left: Vec<String> = String::from_utf8_lossy(&list.stdout).lines().filter_map(|l| l.strip_prefix("worktree ")).filter_map(|p| p.rsplit('-').next()).map(String::from).collect();
        left[1..].sort();
        assert_eq!(left[1..], ["busy", "fresh", "mine", "open"], "{left:?}");
        assert!(std::path::Path::new(&format!("{}/a.txt", wt("open"))).exists(), "the open worktree's files stay");
        repo.sh("git rev-parse --verify -q refs/heads/gone >/dev/null && git rev-parse --verify -q refs/heads/stuck >/dev/null"); // branches stay
        // Run again: nothing more to do, and a repo without worktrees is fine.
        let again = std::process::Command::new("sh").arg("-c").arg(&script).current_dir(repo.path()).output().unwrap();
        assert!(again.status.success() && again.stdout.is_empty() && again.stderr.is_empty(), "{again:?}");
        let bare = crate::test_util::TestRepo::with_files(&[("a.txt", "a")]);
        let none = std::process::Command::new("sh").arg("-c").arg(&script).current_dir(bare.path()).output().unwrap();
        assert!(none.status.success() && none.stdout.is_empty(), "{none:?}");
        for name in ["open", "busy"] {
            let _ = std::fs::remove_dir_all(wt(name));
        }
    }

    /// dashboard plugin: parsing `ps`/`df`/`du` output (macOS and Linux) and
    /// turning it into sections.
    #[test]
    fn dashboard_plugin_measures_and_lays_out() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        lua.load("kitchen = { on = function() end, command = function() end, every = function() return {} end, config = {}, json = {}, dashboard = {} }").exec().unwrap();
        preload_util(&lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/dashboard/init.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        let parse: mlua::Function = m.get("parse").unwrap();
        let text = "mem 33554432 16777216\nproc 1048576 claude\nproc 2097152 Comet Helper (Renderer)\ndf 1000000000 400000000 /System/Volumes/Data\ndu 52428800 /home/dev/agi\ndu 1048576 /home/dev/air-worktrees\n";
        let p = to_json(parse.call(text).unwrap());
        assert_eq!(p["mem"], serde_json::json!({"total": 33554432, "used": 16777216}));
        assert_eq!(p["procs"][0]["name"], "Comet Helper (Renderer)", "biggest first, names with spaces");
        assert_eq!(p["df"]["mount"], "/System/Volumes/Data");
        assert_eq!(p["dirs"][1]["path"], "/home/dev/air-worktrees");

        let list = lua
            .to_value(&serde_json::json!([
                { "path": "/r/a", "role": "main" },
                { "path": "/r/a-x", "role": "edit", "tab": "t1" },
                { "path": "/r/a-y", "role": "edit" },
                { "path": "/r/a-kitchen-pr-12", "role": "edit" },
                { "path": "/r/a-kitchen-spare", "role": "spare" },
            ]))
            .unwrap();
        let counts = m.get::<mlua::Function>("worktree_counts").unwrap().call::<mlua::Value>(list).unwrap();
        assert_eq!(to_json(counts.clone()), serde_json::json!({"total": 5, "edit": 3, "edit_tabs": 1, "spare": 1}));

        let parsed: mlua::Value = parse.call(text).unwrap();
        let paths = lua.to_value(&serde_json::json!(["/home/dev/air-worktrees/ast-1"])).unwrap();
        let sections = to_json(m.get::<mlua::Function>("sections").unwrap().call((counts, parsed.clone(), parsed, paths, 1, 0)).unwrap());
        let titles: Vec<&str> = sections.as_array().unwrap().iter().map(|s| s["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["Worktrees", "Disk", "RAM"]);
        assert_eq!(sections[0]["rows"][0], serde_json::json!({"label": "checkouts", "value": "3 (1 with tabs)"}));
        let disk = &sections[1]["rows"];
        assert_eq!((disk[0]["value"].as_str(), disk.as_array().unwrap().len()), (Some("381.5G / 953.7G"), 2), "the volume, then `top` = 1 folder");
        assert_eq!((disk[1]["label"].as_str(), disk[1]["mark"].as_bool()), (Some("agi"), Some(false)));
        assert_eq!(sections[2]["rows"][0]["value"], "16.0G / 32.0G");
        let none = to_json(m.get::<mlua::Function>("sections").unwrap().call((mlua::Value::Nil, mlua::Value::Nil, mlua::Value::Nil, mlua::Value::Nil, 5)).unwrap());
        assert_eq!((none[0]["title"].as_str(), none.as_array().unwrap().len()), (Some("Disk"), 1));
        let rows: crate::plugins::dashboard::Section = serde_json::from_value(none[0].clone()).unwrap();
        assert!(rows.rows.is_empty(), "an empty Lua table is an empty row list");
    }

    fn bazel_cache_module(lua: &mlua::Lua) -> mlua::Table {
        lua.load("kitchen = { on = function() end, command = function() end, every = function() return {} end, config = {}, json = {} }").exec().unwrap();
        preload_util(lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/bazel-cache/init.lua");
        lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap()
    }

    /// bazel-cache: reading a scan, and what a pass decides to stop and evict.
    #[test]
    fn bazel_cache_plugin_plans_evictions() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let m = bazel_cache_module(&lua);
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        let val = |j: serde_json::Value| lua.to_value(&j).unwrap();
        const G: u64 = 1024 * 1024;
        let now = 1_000_000;

        let parse: mlua::Function = m.get("parse_scan").unwrap();
        let text = "df 104857600 52428800\n\
            server 9 /private/c/workspace/aa\n\
            server 10 /elsewhere/workspace/zz\n\
            base 1024 500 1 0 /c/workspace/aa\t/w/my tab\n\
            base 2048 400 0 1 /c/workspace/bb\t\n\
            size contents 300 /c/repo/contents/h/u 1\n\
            used contents 700 /c/repo/contents/h/u 1\n\
            size contents 50 /c/repo/contents/h/writing\n\
            size contents 50 /c/repo/contents/.trash/x\n\
            used contents 50 /c/repo/contents/.trash/x\n\
            size download 200 /c/repo/content_addressable/sha256/d\n\
            used download 600 /c/repo/content_addressable/sha256/d\n\
            pin aa h/u 1\n\
            pin aa h/v\n\
            disk 4096\n";
        let s = to_json(parse.call(text).unwrap());
        assert_eq!(s["df"], serde_json::json!({"size": 104857600, "avail": 52428800}));
        assert_eq!(s["bases"][0], serde_json::json!({"kib": 1024, "active": 500, "exists": true, "busy": false, "path": "/c/workspace/aa", "workspace": "/w/my tab", "pid": 9}), "server matched by folder name");
        assert_eq!((s["bases"][1]["pid"].clone(), s["bases"][1]["busy"].clone(), s["bases"][1]["workspace"].clone()), (serde_json::Value::Null, true.into(), serde_json::Value::Null));
        assert_eq!(
            s["entries"],
            serde_json::json!([
                { "kind": "contents", "kib": 300, "used": 700, "path": "/c/repo/contents/h/u 1" },
                { "kind": "download", "kib": 200, "used": 600, "path": "/c/repo/content_addressable/sha256/d" },
            ]),
            "no `used`: still being written; hidden folders: Bazel's trash"
        );
        assert_eq!(s["disk_kib"], 4096);
        assert_eq!(s["pins"], serde_json::json!({ "aa": { "h/u 1": true, "h/v": true } }));
        assert_eq!(to_json(parse.call("base 1 1 1 0 /x\t\n").unwrap()), serde_json::Value::Null, "no df: the scan failed");

        let plan: mlua::Function = m.get("plan").unwrap();
        let cfg = val(serde_json::json!({ "max_gb": 30, "target_gb": 20, "min_free_percent": 15, "idle_minutes": 30 }));
        let base = |path: &str, gib: u64, ago: u64, exists: bool, pid: Option<u64>, busy: bool| {
            let mut b = serde_json::json!({ "kib": gib * G, "active": now - ago, "exists": exists, "busy": busy, "path": path, "workspace": format!("/w{path}") });
            if let Some(p) = pid {
                b["pid"] = p.into();
            }
            b
        };
        let entry = |kind: &str, path: &str, gib: u64, ago: u64| serde_json::json!({ "kind": kind, "kib": gib * G, "used": now - ago, "path": path });
        let df = |size_g: u64, avail_g: u64| serde_json::json!({ "size": size_g * G, "avail": avail_g * G });
        let run = |scan: serde_json::Value| to_json(plan.call((val(scan), cfg.clone(), now)).unwrap());
        let paths = |p: &serde_json::Value| -> Vec<String> { p["evict"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap().to_string()).collect() };
        // (an empty Lua table comes back as {})
        let stop = |p: &serde_json::Value| -> Vec<u64> { p["stop"].as_array().map(|a| a.iter().map(|v| v.as_u64().unwrap()).collect()).unwrap_or_default() };

        // Under budget: only the orphan goes (not one a server still runs in, nor a kept worktree's).
        let p = run(serde_json::json!({
            "df": df(100, 50), "disk_kib": G,
            "bases": [base("/orphan", 1, 9000, false, None, false), base("/live-orphan", 1, 9000, false, Some(7), false), base("/kept", 2, 9000, true, None, false)],
            "entries": [entry("contents", "/c1", 1, 9000)], "pins": {},
        }));
        assert_eq!(paths(&p), ["/orphan"]);
        assert_eq!((p["over"].clone(), stop(&p), p["freed_kib"].clone(), p["total_kib"].clone()), (serde_json::Value::Null, vec![], G.into(), (6 * G).into()));

        // Over max_gb (42G): one least-recently-used list down to target_gb,
        // repo entries by last use and bases by last command, but nothing
        // used within idle_minutes. b-idle's server links to /h/c1.
        let over = |idle_ago: u64| {
            serde_json::json!({
                "df": df(1000, 500), "disk_kib": 2 * G,
                "bases": [base("/b-idle", 8, idle_ago, true, Some(9), false), base("/b-old", 10, 10000, true, None, false)],
                "entries": [entry("contents", "/h/c1", 6, 9000), entry("contents", "/h/c-recent", 6, 100), entry("download", "/d1", 6, 8000), entry("contents", "/h/c3", 4, 7000)],
                "pins": { "b-idle": { "h/c1": true, "h/c-recent": true } },
            })
        };
        let p = run(over(5000));
        assert_eq!(paths(&p), ["/b-old", "/h/c1", "/d1"]);
        assert_eq!((p["over"].as_str(), p["short_kib"].clone(), p["blocked"].clone()), (Some("size"), 0.into(), serde_json::Value::Null));
        assert_eq!(stop(&p), [9], "the idle server links to /h/c1: stopped first");
        let mut scan = over(5000);
        scan["pins"] = serde_json::json!({ "b-idle": { "h/c3": true } });
        assert_eq!(stop(&run(scan)), Vec::<u64>::new(), "it links to nothing the plan removes: left running");

        // A server ran a command 100 s ago: what it links to stays, everything
        // else (bases without a server, other repo entries) still goes; the
        // plan falls short.
        let p = run(over(100));
        assert_eq!(paths(&p), ["/b-old", "/d1", "/h/c3"]);
        assert_eq!((p["blocked"].as_str(), stop(&p), p["short_kib"].clone(), p["pinned_kib"].clone()), (Some("server busy in b-idle"), vec![], (2 * G).into(), (6 * G).into()));
        // A client holding a base keeps it and what it links to, even with no server.
        let mut scan = over(5000);
        scan["bases"][1]["busy"] = true.into();
        scan["pins"]["b-old"] = serde_json::json!({ "h/c3": true });
        let p = run(scan);
        assert_eq!(paths(&p), ["/h/c1", "/d1", "/b-idle"]);
        assert_eq!((p["blocked"].as_str(), stop(&p)), (Some("server busy in b-old"), vec![9]));

        // Low disk (10% free) with the caches under max_gb: free up to min_free_percent.
        let p = run(serde_json::json!({ "df": df(100, 10), "disk_kib": 0, "bases": [], "entries": [entry("download", "/d1", 6, 9000), entry("download", "/d2", 6, 8000)], "pins": {} }));
        assert_eq!((p["over"].as_str(), paths(&p)), (Some("disk"), vec!["/d1".to_string()]));

    }

    /// bazel-cache: scan_sh and evict_sh on a fake cache tree, with fake
    /// Bazel servers and a client (`sh -c 'sleep 60; true' A-server.jar
    /// --output_base=…`: the pattern is in the args, as a real server's is).
    #[test]
    fn bazel_cache_scripts_on_a_fake_tree() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let m = bazel_cache_module(&lua);
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        let root = std::env::temp_dir().join(format!("kt-bazel-{}", kitchen_core::util::new_id()));
        let r = root.display().to_string();
        let sh = |script: &str, stdin: &str| -> String {
            use std::io::Write;
            let mut c = std::process::Command::new("sh").arg("-c").arg(script).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
            c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
            let out = c.wait_with_output().unwrap();
            assert!(out.status.success(), "script failed");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        // A process whose args are `args`; reaped in the background so a kill leaves no zombie.
        let fake = |args: &[&str]| -> u32 {
            let mut c = std::process::Command::new("sh").arg("-c").arg("sleep 60; true").args(args).spawn().unwrap();
            let pid = c.id();
            std::thread::spawn(move || c.wait());
            pid
        };
        let client = fake(&["bazel-client"]);
        sh(
            &format!(
                "set -e; mkdir -p {r:?}; cd {r:?}; mkdir -p workspace/live workspace/kept workspace/orphan/execroot workspace/install repo/contents/h/u1 repo/contents/h/u2 \
                 repo/content_addressable/sha256/d disk; \
                 printf 'WORKSPACE: %s\\n\\nmore\\n' {r:?} > workspace/live/README; cp workspace/live/README workspace/kept/README; \
                 printf 'WORKSPACE: /nonexistent/wt\\n' > workspace/orphan/README; \
                 printf 'pid=999999\\nowner=client\\n' > workspace/live/lock; printf 'pid={client}\\nowner=client\\n' > workspace/kept/lock; \
                 touch -t 202001010000 workspace/live/lock; \
                 echo x > workspace/orphan/execroot/f; chmod 444 workspace/orphan/execroot/f; chmod 555 workspace/orphan/execroot; \
                 echo x > repo/contents/h/u1/f; touch -t 202001010000 repo/contents/h/u1.recorded_inputs; echo x > repo/contents/h/u2/f; \
                 mkdir repo/contents/h/u3; touch repo/contents/h/u3.recorded_inputs; \
                 echo x > repo/content_addressable/sha256/d/file; touch -t 202001010000 repo/content_addressable/sha256/d/file; echo x > disk/f; \
                 mkdir workspace/live/external workspace/kept/external workspace/orphan/external; \
                 ln -s {r:?}/repo/contents/h/u1 workspace/live/external/a; ln -s /elsewhere/x workspace/live/external/b; \
                 ln -s {r:?}/repo/contents/h/u2 workspace/kept/external/a; ln -s {r:?}/repo/contents/h/u3 workspace/orphan/external/a"
            ),
            "",
        );
        let server = fake(&["A-server.jar", &format!("--output_base={r}/workspace/live")]);
        // A server whose output base is spelled through a symlink (Bazel resolves them).
        sh(&format!("mkdir {r:?}/workspace/aliased && ln -s {r:?} {r:?}-alias"), "");
        let aliased = fake(&["A-server.jar", &format!("--output_base={r}-alias/workspace/aliased")]);
        std::thread::sleep(std::time::Duration::from_millis(200));

        let scan_sh: String = m.get::<mlua::Function>("scan_sh").unwrap().call(r.as_str()).unwrap();
        let scan = m.get::<mlua::Function>("parse_scan").unwrap().call::<mlua::Value>(sh(&scan_sh, "")).unwrap();
        let s = to_json(scan);
        let bases: std::collections::BTreeMap<String, serde_json::Value> =
            s["bases"].as_array().unwrap().iter().map(|b| (b["path"].as_str().unwrap().rsplit('/').next().unwrap().to_string(), b.clone())).collect();
        assert_eq!(bases.keys().collect::<Vec<_>>(), ["aliased", "kept", "live", "orphan"], "not install/");
        assert_eq!(bases["aliased"]["pid"], aliased, "matched by folder name");
        assert_eq!(bases["live"]["pid"], server, "the fake server");
        assert_eq!((bases["live"]["exists"].as_bool(), bases["live"]["busy"].as_bool()), (Some(true), Some(false)), "lock's pid is gone");
        let in_2020 = |v: &serde_json::Value| (1577750000..1577930000).contains(&v.as_i64().unwrap());
        assert!(in_2020(&bases["live"]["active"]), "the backdated lock: {}", bases["live"]["active"]);
        assert_eq!(bases["kept"]["busy"], true, "a bazel client holds it");
        assert_eq!((bases["orphan"]["exists"].as_bool(), bases["orphan"]["workspace"].as_str()), (Some(false), Some("/nonexistent/wt")));
        let mut entries: Vec<(String, String, bool)> =
            s["entries"].as_array().unwrap().iter().map(|e| (e["kind"].as_str().unwrap().into(), e["path"].as_str().unwrap().rsplit('/').next().unwrap().into(), in_2020(&e["used"]))).collect();
        entries.sort();
        assert_eq!(entries, [("contents".to_string(), "u1".to_string(), true), ("contents".into(), "u3".into(), false), ("download".into(), "d".into(), true)], "u2 has no marker yet");
        assert_eq!(s["pins"], serde_json::json!({ "live": { "h/u1": true }, "kept": { "h/u2": true } }), "links of the server's and the client's bases, into repo/contents only");
        assert!(s["disk_kib"].as_u64().unwrap() > 0 && s["df"]["size"].as_u64().unwrap() > 0);

        let evict: mlua::Function = m.get("evict_sh").unwrap();
        let run = |plan: serde_json::Value| -> String {
            let (script, input): (String, String) = evict.call((lua.to_value(&plan).unwrap(), r.as_str())).unwrap();
            sh(&script, &input)
        };
        let item = |kind: &str, rel: &str| serde_json::json!({ "kind": kind, "path": format!("{r}/{rel}"), "kib": 1 });
        let out = run(serde_json::json!({ "stop": [], "evict": [item("base", "workspace/live"), item("base", "workspace/kept"), item("base", "workspace/orphan"), item("contents", "repo/contents/h/u1"), item("contents", "repo/contents/h/u3"), item("download", "repo/content_addressable/sha256/d")] }));
        assert_eq!(
            out,
            format!("skip {r}/workspace/live server\nskip {r}/workspace/kept client\nfreed {r}/workspace/orphan\nskip {r}/repo/contents/h/u1 linked\nskip {r}/repo/contents/h/u3 used\nfreed {r}/repo/content_addressable/sha256/d\n"),
            "a running server keeps what its output base links to, a fresh marker keeps its entry, the rest goes; read-only files too"
        );
        let out = run(serde_json::json!({ "stop": [], "evict": [item("base", "workspace/aliased")] }));
        assert_eq!(out, format!("skip {r}/workspace/aliased server\n"), "a server spelling root another way still counts");
        // Can't tell what's linked (here mktemp fails; a full disk would too): keep contents.
        let (script, input): (String, String) = evict.call((lua.to_value(&serde_json::json!({ "stop": [], "evict": [item("contents", "repo/contents/h/u1")] })).unwrap(), r.as_str())).unwrap();
        assert_eq!(sh(&format!("mktemp() {{ return 1; }}\n{script}"), &input), format!("skip {r}/repo/contents/h/u1 links unknown\n"));
        // Stopping the idle server frees what it linked to; a contents entry loses its marker too.
        let out = run(serde_json::json!({ "stop": [server], "evict": [item("contents", "repo/contents/h/u1"), item("base", "workspace/live")] }));
        assert_eq!(out, format!("freed {r}/repo/contents/h/u1\nfreed {r}/workspace/live\n"));
        assert!(!root.join("repo/contents/h/u1.recorded_inputs").exists() && root.join("repo/contents/h/u2").exists());
        let parsed = to_json(m.get::<mlua::Function>("parse_evict").unwrap().call("freed /a\nskip /b server\nstuck 4\n").unwrap());
        assert_eq!(parsed, serde_json::json!({ "freed": { "/a": true }, "skipped": ["/b server"], "stuck": 1 }));

        let _ = std::process::Command::new("kill").args([client.to_string(), aliased.to_string()]).status();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(format!("{r}-alias"));
    }

    fn mcp_token_sync_module(lua: &mlua::Lua) -> mlua::Table {
        lua.load("kitchen = { on = function() end, command = function() end, every = function() return {} end, config = {}, json = {} }").exec().unwrap();
        preload_util(lua);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/mcp-token-sync/init.lua");
        lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap()
    }

    /// mcp-token-sync: finding the mac's entries by serverName without their
    /// refresh tokens, hosts, payload, and reading the box's answers.
    #[test]
    fn mcp_token_sync_picks_entries_and_reads_answers() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let m = mcp_token_sync_module(&lua);
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        let val = |j: serde_json::Value| lua.to_value(&j).unwrap();
        let f = |name: &str| m.get::<mlua::Function>(name).unwrap();

        let slack = "plugin:slack:slack";
        let store = val(serde_json::json!({ "mcpOAuth": {
            "plugin:slack:slack|old": { "serverName": slack, "accessToken": "tok-old", "expiresAt": 1000, "refreshToken": "ref-old" },
            "plugin:slack:slack|live": {
                "serverName": slack, "accessToken": "tok-live", "expiresAt": 2_000_000_000_000i64, "refreshToken": "ref-live",
                "clientSecret": "sec", "clientId": "cid", "scope": "s", "discoveryState": { "oauthMetadataFound": true },
            },
            "plugin:slack:slack|noexp": { "serverName": slack, "accessToken": "tok-noexp" },
            "linear|h": { "serverName": "linear", "refreshToken": "ref-only" },
            "junk": "not an entry",
        }}));
        let names = val(serde_json::json!([slack, "linear", "gone"]));
        let got = to_json(f("mac_entries").call((store.clone(), names.clone())).unwrap());
        assert_eq!(
            got,
            serde_json::json!([
                {
                    "name": slack, "key": "plugin:slack:slack|live", "expires_at": 2_000_000_000_000i64,
                    "entry": { "serverName": slack, "accessToken": "tok-live", "expiresAt": 2_000_000_000_000i64, "clientId": "cid", "scope": "s", "discoveryState": { "oauthMetadataFound": true } },
                },
                { "name": "linear", "missing": true },
                { "name": "gone", "missing": true },
            ]),
            "the longest-lived entry, without refreshToken / clientSecret; no accessToken = missing"
        );
        let only_noexp = val(serde_json::json!({ "mcpOAuth": { "a|1": { "serverName": "a", "accessToken": "t" } } }));
        let got = to_json(f("mac_entries").call((only_noexp, val(serde_json::json!(["a"])))).unwrap());
        assert_eq!(got, serde_json::json!([{ "name": "a", "key": "a|1", "entry": { "serverName": "a", "accessToken": "t" } }]), "no expiresAt: picked, no expiry");
        let none = to_json(f("mac_entries").call((val(serde_json::json!({})), val(serde_json::json!(["a"])))).unwrap());
        assert_eq!(none, serde_json::json!([{ "name": "a", "missing": true }]), "no mcpOAuth at all");

        let now = 1_000_000.0;
        let left = |e: serde_json::Value| -> Option<f64> { f("seconds_left").call((val(e), now)).unwrap() };
        assert_eq!(left(serde_json::json!({ "expires_at": (1_000_000 + 301) * 1000 })), Some(301.0));
        assert_eq!(left(serde_json::json!({ "name": "a" })), None, "no expiry");
        assert_eq!(left(serde_json::json!({ "missing": true, "expires_at": 5 })), None);

        let entries = val(serde_json::json!([
            { "name": "live", "key": "live|1", "entry": { "accessToken": "t1" }, "expires_at": 2_000_000_000i64 },
            { "name": "expired", "key": "expired|1", "entry": { "accessToken": "t2" }, "expires_at": 999_000_000i64 },
            { "name": "forever", "key": "forever|1", "entry": { "accessToken": "t3" } },
            { "name": "gone", "missing": true },
        ]));
        let payload = to_json(f("payload").call((entries, now)).unwrap());
        assert_eq!(
            payload,
            serde_json::json!({ "servers": [
                { "name": "live", "key": "live|1", "entry": { "accessToken": "t1" } },
                { "name": "forever", "key": "forever|1", "entry": { "accessToken": "t3" } },
            ] }),
            "missing and expired entries stay home"
        );
        let entries = f("mac_entries").call::<mlua::Value>((store, names)).unwrap();
        let text = to_json(f("payload").call((entries, now)).unwrap()).to_string();
        assert!(!text.contains("refreshToken") && !text.contains("ref-") && !text.contains("sec"), "{text}");

        let status = |code: i32, out: &str, err: &str| -> String { f("box_status").call((code, out, err)).unwrap() };
        assert_eq!(status(0, "plugin:slack:slack:\n  Scope: x\n  Status: ✔ Connected\n  Type: http\n", ""), "connected");
        assert_eq!(status(0, "  Status: ✔ Connected", ""), "connected", "last line, no newline");
        assert_eq!(status(1, "", "No MCP server named \"x\". Configured servers: a"), "missing");
        assert_eq!(status(0, "  Status: ⚠ Needs authentication\n", ""), "⚠ Needs authentication");
        assert_eq!(status(127, "", "sh: claude: not found"), "unknown");
    }

    /// mcp-token-sync: MERGE_PY against a temp HOME — creates the file (600),
    /// keeps other keys, matches by serverName, writes only on change, never
    /// clobbers a broken file; then clears the server from the needs-auth cache.
    #[test]
    fn mcp_token_sync_merge_script_on_a_temp_home() {
        use std::io::Write;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let lua = mlua::Lua::new();
        let script: String = mcp_token_sync_module(&lua).get("MERGE_PY").unwrap();
        let home = std::env::temp_dir().join(format!("kt-mcp-{}", kitchen_core::util::new_id()));
        std::fs::create_dir_all(&home).unwrap();
        let (dir, file) = (home.join(".claude"), home.join(".claude/.credentials.json"));
        let run = |payload: &serde_json::Value| -> (bool, String) {
            let mut c = std::process::Command::new("python3")
                .arg("-c")
                .arg(&script)
                .env("HOME", &home)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            c.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
            let out = c.wait_with_output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let read = || -> serde_json::Value { serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap() };
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let entry = serde_json::json!({ "serverName": "plugin:slack:slack", "accessToken": "tok-1", "expiresAt": 5 });
        let payload = serde_json::json!({ "servers": [{ "name": "plugin:slack:slack", "key": "plugin:slack:slack|mac", "entry": entry }] });

        assert_eq!(run(&payload), (true, "updated plugin:slack:slack\n".into()), "no ~/.claude yet");
        assert_eq!((mode(&dir), mode(&file)), (0o700, 0o600));
        assert_eq!(read(), serde_json::json!({ "mcpOAuth": { "plugin:slack:slack|mac": entry } }));
        let before = std::fs::metadata(&file).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(run(&payload), (true, String::new()), "unchanged: nothing printed");
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!((after.ino(), after.mtime_nsec(), after.mtime()), (before.ino(), before.mtime_nsec(), before.mtime()), "unchanged: not rewritten");

        // The box hashed the server under another key; other keys and servers stay.
        let other = serde_json::json!({
            "claudeAiOauth": { "accessToken": "keep" },
            "mcpOAuth": {
                "plugin:slack:slack|box": { "serverName": "plugin:slack:slack", "accessToken": "stale" },
                "linear|h": { "serverName": "linear", "accessToken": "lin" },
                "weird": 3,
            },
        });
        std::fs::write(&file, other.to_string()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(run(&payload), (true, "updated plugin:slack:slack\n".into()));
        assert_eq!(
            read(),
            serde_json::json!({
                "claudeAiOauth": { "accessToken": "keep" },
                "mcpOAuth": { "plugin:slack:slack|box": entry, "linear|h": { "serverName": "linear", "accessToken": "lin" }, "weird": 3 },
            }),
            "written under the box's key, not the mac's"
        );
        assert_eq!(mode(&file), 0o600, "a 644 file comes back 600");

        for broken in ["{not json", r#"{"mcpOAuth": null}"#, "[]", ""] {
            std::fs::write(&file, broken).unwrap();
            assert!(!run(&payload).0, "{broken:?}: fails");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), broken, "{broken:?}: left alone");
        }
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, [".credentials.json"], "no temp files left");

        // Claude's needs-auth cache: the pushed server's mark goes, others stay.
        let cache = dir.join("mcp-needs-auth-cache.json");
        std::fs::write(&file, "{}").unwrap();
        std::fs::write(&cache, serde_json::json!({ "plugin:slack:slack": { "timestamp": 1 }, "linear": { "timestamp": 2 } }).to_string()).unwrap();
        assert_eq!(run(&payload), (true, "updated plugin:slack:slack\ncleared plugin:slack:slack\n".into()));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&cache).unwrap()).unwrap(), serde_json::json!({ "linear": { "timestamp": 2 } }));
        std::fs::write(&cache, serde_json::json!({ "plugin:slack:slack": { "timestamp": 3 } }).to_string()).unwrap();
        assert_eq!(run(&payload), (true, "cleared plugin:slack:slack\n".into()), "cleared though the token is unchanged");
        let before = std::fs::metadata(&cache).unwrap();
        assert_eq!(run(&payload), (true, String::new()), "no mark: nothing printed");
        assert_eq!(std::fs::metadata(&cache).unwrap().ino(), before.ino(), "no mark: not rewritten");
        for broken in ["{not json", "[]", ""] {
            std::fs::write(&cache, broken).unwrap();
            assert_eq!(run(&payload), (true, String::new()), "{broken:?}: the token still goes");
            assert_eq!(std::fs::read_to_string(&cache).unwrap(), broken, "{broken:?}: left alone");
        }
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, [".credentials.json", "mcp-needs-auth-cache.json"], "no temp files left");
        let _ = std::fs::remove_dir_all(&home);
    }

    fn cli_token_sync_module(lua: &mlua::Lua) -> mlua::Table {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/cli-token-sync");
        lua.load("kitchen = { on = function() end, command = function() end, every = function() return {} end, config = {}, json = {} }").exec().unwrap();
        lua.load(format!("package.path = {:?} .. ';' .. package.path", format!("{}/lua/?.lua", dir.display()))).exec().unwrap();
        preload_util(lua);
        lua.load(std::fs::read_to_string(dir.join("init.lua")).unwrap()).eval().unwrap()
    }

    /// The `name` source (lua/sources/<name>.lua) of cli-token-sync.
    fn cli_token_source(lua: &mlua::Lua, name: &str) -> mlua::Table {
        cli_token_sync_module(lua).get::<mlua::Table>("sources").unwrap().get(name).unwrap()
    }

    /// Runs `python3 -c script` with `stdin` and the given environment
    /// (`None` removes a variable): (success, stdout).
    fn run_python(script: &str, stdin: &serde_json::Value, env: &[(&str, Option<&std::path::Path>)]) -> (bool, String) {
        use std::io::Write;
        let mut cmd = std::process::Command::new("python3");
        cmd.arg("-c").arg(script).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        for (k, v) in env {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
        let mut c = cmd.spawn().unwrap();
        c.stdin.take().unwrap().write_all(stdin.to_string().as_bytes()).unwrap();
        let out = c.wait_with_output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn unix_now() -> i64 {
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() as i64
    }

    /// cli-token-sync: the payload carries only the source's token fields and
    /// only tokens with time left; what is worth a toast.
    #[test]
    fn cli_token_sync_payload_and_problems() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let m = cli_token_sync_module(&lua);
        let sources: mlua::Table = m.get("sources").unwrap();
        let (shipyard, buildkite): (mlua::Table, mlua::Table) = (sources.get("shipyard").unwrap(), sources.get("buildkite").unwrap());
        let to_json = |v: mlua::Value| -> serde_json::Value { lua.from_value(v).unwrap() };
        let val = |j: serde_json::Value| lua.to_value(&j).unwrap();
        let f = |name: &str| m.get::<mlua::Function>(name).unwrap();

        let label = |src: &mlua::Table, key: &str| -> String { src.get::<mlua::Function>("label").unwrap().call(key).unwrap() };
        assert_eq!(label(&shipyard, "https://shipyard.prod.p.perplexity.ai/"), "shipyard.prod.p.perplexity.ai");
        assert_eq!(label(&buildkite, "perplexity"), "buildkite.com/perplexity");

        let now = 1_000_000;
        let entry = |tok: &str, exp: i64| serde_json::json!({ "access_token": tok, "expires_at": exp, "issuer": "https://okta", "client_id": "cid", "refresh_token": "ref-leak" });
        let report = serde_json::json!({ "servers": [
            { "key": "https://live", "expires_at": now + 3000, "entry": entry("t1", now + 3000) },
            { "key": "https://soon", "expires_at": now + 60, "entry": entry("t2", now + 60) },
            { "key": "https://forever", "entry": { "access_token": "t3" } },
            { "key": "https://empty", "entry": { "access_token": "" } },
            { "key": "https://raced", "entry": {} },
            { "key": "https://refused", "error": "HTTP 400" },
        ] });
        assert_eq!(
            to_json(f("payload").call((shipyard.clone(), val(report.clone()), now)).unwrap()),
            serde_json::json!({ "servers": [
                { "key": "https://live", "entry": { "access_token": "t1", "expires_at": now + 3000, "issuer": "https://okta", "client_id": "cid" } },
                { "key": "https://forever", "entry": { "access_token": "t3" } },
            ] }),
            "no refresh token; a token with a minute or less left, or none, stays home"
        );
        assert_eq!(
            to_json(f("payload").call((buildkite.clone(), val(report), now)).unwrap())["servers"][0],
            serde_json::json!({ "key": "https://live", "entry": { "access_token": "t1", "expires_at": now + 3000 } }),
            "each source sends only its own fields"
        );

        let problem = |src: &mlua::Table, row: serde_json::Value, login_exp: Option<i64>| -> Option<String> { f("problem").call((src.clone(), val(row), login_exp, now, 7)).unwrap() };
        let row = |exp: i64| serde_json::json!({ "key": "https://s", "expires_at": exp, "entry": { "access_token": "t", "expires_at": exp } });
        let with = |mut r: serde_json::Value, k: &str, v: serde_json::Value| {
            r[k] = v;
            r
        };
        assert_eq!(problem(&shipyard, row(now + 3000), None), None);
        assert_eq!(problem(&shipyard, row(now + 3000), Some(now + 8 * 86400)), None, "more than warn_days left");
        assert_eq!(problem(&shipyard, row(now + 3000), Some(1_500_000)), Some("s: the mac's Shipyard login ends 1970-01-18 08:40 UTC; run bin/shipyard auth login on the mac before then".into()));
        assert_eq!(problem(&shipyard, with(row(now + 300), "error", "HTTP 503".into()), None), None, "still valid: retried next pass");
        assert_eq!(
            problem(&shipyard, with(row(now - 1), "error", "HTTP 503".into()), None),
            Some("s: the mac's Shipyard token expired and refreshing failed (HTTP 503); run bin/shipyard auth login on the mac".into())
        );
        assert_eq!(
            problem(&shipyard, with(row(now + 3000), "login_active", false.into()), Some(now + 86400 * 30)),
            Some("s: the mac's Shipyard login has ended; run bin/shipyard auth login on the mac".into())
        );
        assert_eq!(
            problem(&buildkite, serde_json::json!({ "key": "perplexity", "error": "HTTP 503" }), None),
            Some("buildkite.com/perplexity: the mac's Buildkite token expired and refreshing failed (HTTP 503); run bin/bk auth login on the mac".into()),
            "no entry: the token doesn't work"
        );

        let serval: mlua::Table = sources.get("serval").unwrap();
        assert_eq!(label(&serval, "default"), "serval profile default");
        let report = serde_json::json!({ "servers": [{ "key": "default", "expires_at": now + 3000, "entry": {
            "access_token": "t", "expires_at": now + 3000, "org_id": "o", "org_name": "Perplexity", "instance_url": "",
            "refresh_token": "ref-leak", "stored_at": "2026-12-01T01:58:42Z",
        } }] });
        assert_eq!(
            to_json(f("payload").call((serval.clone(), val(report), now)).unwrap()),
            serde_json::json!({ "servers": [{ "key": "default", "entry": { "access_token": "t", "expires_at": now + 3000, "org_id": "o", "org_name": "Perplexity", "instance_url": "" } }] }),
            "no refresh token, no stored_at"
        );
        // mac_input reads its own config table, not kitchen.config (a stub here).
        let mac_input = |config: serde_json::Value| to_json(serval.get::<mlua::Function>("mac_input").unwrap().call((val(config), 900)).unwrap());
        assert_eq!(mac_input(serde_json::json!({ "serval_dir": "d", "serval_refresh_minutes": 720 })), serde_json::json!({ "path": "d", "window": 43200 }));
        assert_eq!(mac_input(serde_json::json!({ "serval_dir": "d" })), serde_json::json!({ "path": "d", "window": 900 }), "unset: the global window");
    }

    /// cli-token-sync, shipyard: MERGE_PY against a temp HOME — creates the file
    /// (600) in ~/.config or $XDG_CONFIG_HOME, writes only a token that lasts
    /// longer, keeps the box's own refresh token, never clobbers a broken file.
    #[test]
    fn cli_token_sync_shipyard_merge_on_a_temp_home() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let lua = mlua::Lua::new();
        let script: String = cli_token_source(&lua, "shipyard").get("MERGE_PY").unwrap();
        let home = std::env::temp_dir().join(format!("kt-shipyard-{}", kitchen_core::util::new_id()));
        std::fs::create_dir_all(&home).unwrap();
        let (dir, file) = (home.join(".config/shipyard"), home.join(".config/shipyard/tokens.json"));
        let run = |payload: &serde_json::Value| run_python(&script, payload, &[("HOME", Some(&home)), ("XDG_CONFIG_HOME", None)]);
        let read = || -> serde_json::Value { serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap() };
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let key = "https://shipyard.prod.p.perplexity.ai";
        let entry = |tok: &str, exp: i64| serde_json::json!({ "access_token": tok, "expires_at": exp, "issuer": "https://okta", "client_id": "cid" });
        let payload = |e: &serde_json::Value| serde_json::json!({ "servers": [{ "key": key, "entry": e }] });

        let mac = entry("mac-1", 2000);
        assert_eq!(run(&payload(&mac)), (true, format!("updated {key}\n")), "no ~/.config/shipyard yet");
        assert_eq!((mode(&dir), mode(&file)), (0o700, 0o600));
        assert_eq!(read(), serde_json::json!({ "servers": { key: mac } }));
        let before = std::fs::metadata(&file).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(run(&payload(&mac)), (true, String::new()), "unchanged: nothing printed");
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!((after.ino(), after.mtime_nsec()), (before.ino(), before.mtime_nsec()), "unchanged: not rewritten");

        // The box's own login: its refresh token stays, other servers and keys stay.
        let boxed = serde_json::json!({
            "servers": {
                key: { "access_token": "box-1", "expires_at": 1000, "issuer": "https://okta", "client_id": "cid", "refresh_token": "box-ref" },
                "https://shipyard.testing": { "access_token": "t", "refresh_token": "r" },
            },
            "extra": 1,
        });
        std::fs::write(&file, boxed.to_string()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(run(&payload(&mac)), (true, format!("updated {key}\n")));
        let mut kept = mac.clone();
        kept["refresh_token"] = "box-ref".into();
        assert_eq!(read(), serde_json::json!({ "servers": { key: kept, "https://shipyard.testing": { "access_token": "t", "refresh_token": "r" } }, "extra": 1 }));
        assert_eq!(mode(&file), 0o600, "a 644 file comes back 600");
        assert_eq!(run(&payload(&entry("mac-0", 1500))), (true, String::new()), "the box's token lasts longer: left alone");

        // A refresh token minted for another client is not carried over.
        std::fs::write(&file, serde_json::json!({ "servers": { key: { "access_token": "x", "expires_at": 1, "issuer": "https://okta", "client_id": "other", "refresh_token": "r" } } }).to_string()).unwrap();
        assert_eq!(run(&payload(&mac)), (true, format!("updated {key}\n")));
        assert_eq!(read(), serde_json::json!({ "servers": { key: mac } }));

        // A legacy flat file: bin/shipyard discards it, so does the merge.
        std::fs::write(&file, r#"{"access_token": "legacy", "expires_at": 9999999999}"#).unwrap();
        assert_eq!(run(&payload(&mac)), (true, format!("updated {key}\n")));
        assert_eq!(read(), serde_json::json!({ "servers": { key: mac } }));

        for broken in ["{not json", r#"{"servers": []}"#, "[]", ""] {
            std::fs::write(&file, broken).unwrap();
            assert!(!run(&payload(&mac)).0, "{broken:?}: fails");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), broken, "{broken:?}: left alone");
        }
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["tokens.json"], "no temp files left");

        let xdg = home.join("xdg");
        let (ok, _) = run_python(&script, &payload(&mac), &[("HOME", Some(&home)), ("XDG_CONFIG_HOME", Some(&xdg))]);
        assert!(ok && xdg.join("shipyard/tokens.json").exists(), "$XDG_CONFIG_HOME wins, as in Go's os.UserConfigDir");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// cli-token-sync, shipyard: MAC_PY against a fake Okta — refreshes only near
    /// expiry, with bin/shipyard's form; writes the rotated refresh token back
    /// (600) and keeps it out of the report; asks introspection when the login
    /// ends; a failed refresh leaves the file alone.
    #[test]
    fn cli_token_sync_shipyard_mac_against_a_fake_okta() {
        use mlua::LuaSerdeExt;
        use std::io::BufRead;
        use std::os::unix::fs::PermissionsExt;
        let lua = mlua::Lua::new();
        let script: String = cli_token_source(&lua, "shipyard").get("MAC_PY").unwrap();
        let root = std::env::temp_dir().join(format!("kt-okta-{}", kitchen_core::util::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let (file, log) = (root.join("tokens.json"), root.join("requests.jsonl"));
        let okta = r#"
import http.server, json, sys, urllib.parse
log = sys.argv[1]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def reply(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)
    def do_GET(self):
        base = "http://127.0.0.1:%d" % self.server.server_port
        self.reply(200, {"token_endpoint": base + "/token", "introspection_endpoint": base + "/introspect"})
    def do_POST(self):
        form = dict(urllib.parse.parse_qsl(self.rfile.read(int(self.headers["Content-Length"])).decode()))
        with open(log, "a") as f:
            f.write(json.dumps({"path": self.path, "form": form}) + "\n")
        if self.path == "/token":
            if form.get("refresh_token") == "dead":
                return self.reply(400, {"error": "invalid_grant", "error_description": "The refresh token is invalid or expired."})
            if form.get("refresh_token") == "race":  # bin/shipyard refreshes at the same time
                with open(sys.argv[2]) as f:
                    store = json.load(f)
                store["servers"]["https://a"] = dict(store["servers"]["https://a"], access_token="acc-cli", refresh_token="ref-cli", expires_at=9999999999)
                with open(sys.argv[2], "w") as f:
                    json.dump(store, f)
            return self.reply(200, {"access_token": "acc-new", "refresh_token": "ref-new", "expires_in": 3600})
        self.reply(200, {"active": form.get("token") != "dead", "exp": 2000000000})
s = http.server.HTTPServer(("127.0.0.1", 0), H)
print(s.server_port, flush=True)
s.serve_forever()
"#;
        let mut server = std::process::Command::new("python3").arg("-c").arg(okta).arg(&log).arg(&file).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut port = String::new();
        std::io::BufReader::new(server.stdout.take().unwrap()).read_line(&mut port).unwrap();
        let issuer = format!("http://127.0.0.1:{}", port.trim());
        let requests = || -> Vec<serde_json::Value> {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            let _ = std::fs::remove_file(&log);
            text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        };
        let run = |introspect: bool| -> (bool, serde_json::Value, String) {
            let (ok, out) = run_python(&script, &serde_json::json!({ "path": file, "window": 900, "introspect": introspect }), &[]);
            (ok, serde_json::from_str(&out).unwrap_or_default(), out)
        };

        let now = unix_now();
        let token = |acc: &str, refresh: &str, exp: i64| serde_json::json!({ "access_token": acc, "refresh_token": refresh, "expires_at": exp, "issuer": issuer, "client_id": "cid" });
        std::fs::write(&file, serde_json::json!({ "servers": { "https://a": token("acc-old", "ref-old", now + 60), "https://b": token("acc-b", "ref-b", now + 7200) }, "other": 1 }).to_string()).unwrap();
        let (ok, report, out) = run(false);
        assert!(ok, "{out}");
        assert!(!out.contains("ref-"), "no refresh token in the report: {out}");
        let rows = report["servers"].as_array().unwrap();
        let a_exp = rows[0]["expires_at"].as_i64().unwrap();
        assert!((now + 3590..now + 3610).contains(&a_exp), "{a_exp}");
        assert_eq!(
            report,
            serde_json::json!({ "servers": [
                { "key": "https://a", "expires_at": a_exp, "refreshed": true, "login_active": true, "login_expires_at": 2000000000,
                  "entry": { "access_token": "acc-new", "expires_at": a_exp, "issuer": issuer, "client_id": "cid" } },
                { "key": "https://b", "expires_at": now + 7200, "entry": { "access_token": "acc-b", "expires_at": now + 7200, "issuer": issuer, "client_id": "cid" } },
            ] }),
            "a is in the window: refreshed, then introspected; b is not touched"
        );
        assert_eq!(
            requests(),
            [
                serde_json::json!({ "path": "/token", "form": { "grant_type": "refresh_token", "refresh_token": "ref-old", "client_id": "cid", "scope": "openid email profile groups offline_access" } }),
                serde_json::json!({ "path": "/introspect", "form": { "token": "ref-new", "token_type_hint": "refresh_token", "client_id": "cid" } }),
            ]
        );
        let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written, serde_json::json!({ "servers": { "https://a": token("acc-new", "ref-new", a_exp), "https://b": token("acc-b", "ref-b", now + 7200) }, "other": 1 }), "the rotated refresh token is kept");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        let left: Vec<String> = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["tokens.json"], "no temp files left");

        let (ok, report, _) = run(true);
        assert!(ok && report["servers"].as_array().unwrap().iter().all(|r| r["login_active"] == true && r.get("refreshed").is_none()));
        assert_eq!(requests().iter().map(|r| r["path"].as_str().unwrap().to_string()).collect::<Vec<_>>(), ["/introspect", "/introspect"], "introspect asked: no refresh");

        // bin/shipyard refreshed while the plugin did: the file's token wins.
        std::fs::write(&file, serde_json::json!({ "servers": { "https://a": token("acc-old", "race", now + 60) } }).to_string()).unwrap();
        let (ok, report, _) = run(false);
        assert!(ok);
        assert_eq!(
            report,
            serde_json::json!({ "servers": [{ "key": "https://a", "expires_at": 9999999999i64, "entry": { "access_token": "acc-cli", "expires_at": 9999999999i64, "issuer": issuer, "client_id": "cid" } }] }),
            "not marked refreshed, so not introspected"
        );
        let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written["servers"]["https://a"]["refresh_token"], "ref-cli");
        assert_eq!(requests().len(), 1, "the refresh only");

        // Okta refuses the refresh: the error, no token, the file left alone.
        let dead = serde_json::json!({ "servers": { "https://a": token("acc-old", "dead", now - 10) } }).to_string();
        std::fs::write(&file, &dead).unwrap();
        let (ok, report, _) = run(true);
        assert!(ok);
        assert_eq!(report["servers"][0]["error"], "HTTP 400 invalid_grant The refresh token is invalid or expired.");
        assert_eq!(report["servers"][0]["login_active"], false);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), dead);
        let m = cli_token_sync_module(&lua);
        let src: mlua::Table = m.get::<mlua::Table>("sources").unwrap().get("shipyard").unwrap();
        let problem: Option<String> = m.get::<mlua::Function>("problem").unwrap().call((src, lua.to_value(&report["servers"][0]).unwrap(), mlua::Nil, now, 7)).unwrap();
        assert_eq!(problem.as_deref(), Some("a: the mac's Shipyard login has ended; run bin/shipyard auth login on the mac"));

        std::fs::remove_file(&file).unwrap();
        assert_eq!(run(false).1, serde_json::json!({ "missing": true }));
        let _ = server.kill();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// cli-token-sync, buildkite: MAC_PY against a fake `security` and a fake
    /// Buildkite — refreshes only near expiry or after a 401, with bk's form;
    /// writes both tokens back as go-keyring does and keeps the refresh token
    /// out of the report; a refusal after bk rotated uses bk's tokens.
    #[test]
    fn cli_token_sync_buildkite_mac_against_a_fake_keychain_and_api() {
        use std::io::BufRead;
        use std::os::unix::fs::PermissionsExt;
        let lua = mlua::Lua::new();
        let script: String = cli_token_source(&lua, "buildkite").get("MAC_PY").unwrap();
        let root = std::env::temp_dir().join(format!("kt-bk-{}", kitchen_core::util::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let (keychain, log, security) = (root.join("keychain.json"), root.join("requests.jsonl"), root.join("security"));
        std::fs::write(
            &security,
            r#"#!/usr/bin/env python3
import json, os, shlex, sys
path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "keychain.json")
def load():
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        return {}
args = sys.argv[1:]
if args[:1] == ["find-generic-password"]:
    v = load().get(args[args.index("-s") + 1] + "|" + args[args.index("-wa") + 1])
    if v is None:
        sys.exit(print("security: The specified item could not be found in the keychain.", file=sys.stderr) or 44)
    print(v)
elif args == ["-i"]:
    for line in sys.stdin:
        w = shlex.split(line)
        store = load()
        store[w[w.index("-s") + 1] + "|" + w[w.index("-a") + 1]] = w[w.index("-w") + 1]
        with open(path, "w") as f:
            json.dump(store, f)
else:
    sys.exit(2)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o755)).unwrap();
        let api = r#"
import base64, http.server, json, sys, time, urllib.parse
log, keychain = sys.argv[1], sys.argv[2]
LEFT = {"acc-far": 3000, "acc-soon": 300, "acc-new": 3600, "acc-bk": 3500}
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def reply(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)
    def note(self, entry):
        with open(log, "a") as f:
            f.write(json.dumps(entry) + "\n")
    def do_GET(self):
        token = self.headers.get("Authorization", "")[len("Bearer "):]
        self.note({"path": self.path, "token": token})
        if token == "acc-forever":
            return self.reply(200, {"uuid": "u", "expires_at": None})
        if token not in LEFT:
            return self.reply(401, {"message": "Authentication required."})
        exp = time.strftime("%Y-%m-%dT%H:%M:%S.123Z", time.gmtime(time.time() + LEFT[token]))
        self.reply(200, {"uuid": "u", "expires_at": exp})
    def do_POST(self):
        form = dict(urllib.parse.parse_qsl(self.rfile.read(int(self.headers["Content-Length"])).decode()))
        self.note({"path": self.path, "form": form})
        ref = form.get("refresh_token")
        if ref == "flaky":
            return self.reply(503, {})
        if ref == "race":  # bk refreshed at the same time
            with open(keychain) as f:
                store = json.load(f)
            enc = lambda v: "go-keyring-base64:" + base64.b64encode(v.encode()).decode()
            store.update({"buildkite-cli|perplexity": enc("acc-bk"), "buildkite-cli-refresh|perplexity": enc("ref-bk")})
            with open(keychain, "w") as f:
                json.dump(store, f)
        if ref != "ref-ok":
            return self.reply(400, {"error": "invalid_grant", "error_description": "The refresh token is invalid."})
        self.reply(200, {"access_token": "acc-new", "refresh_token": "ref-new", "expires_in": 3600, "token_type": "Bearer"})
s = http.server.HTTPServer(("127.0.0.1", 0), H)
print(s.server_port, flush=True)
s.serve_forever()
"#;
        let mut server = std::process::Command::new("python3").arg("-c").arg(api).arg(&log).arg(&keychain).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut port = String::new();
        std::io::BufReader::new(server.stdout.take().unwrap()).read_line(&mut port).unwrap();
        let base = format!("http://127.0.0.1:{}", port.trim());
        // go-keyring's encoding: its prefix, then standard base64.
        let b64 = |v: &str| {
            const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::from("go-keyring-base64:");
            for chunk in v.as_bytes().chunks(3) {
                let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
                for i in 0..4 {
                    out.push(if i <= chunk.len() { ABC[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
                }
            }
            out
        };
        let seed = |access: &str, refresh: &str| {
            std::fs::write(&keychain, serde_json::json!({ "buildkite-cli|perplexity": b64(access), "buildkite-cli-refresh|perplexity": refresh }).to_string()).unwrap();
        };
        let stored = || -> serde_json::Value { serde_json::from_str(&std::fs::read_to_string(&keychain).unwrap()).unwrap() };
        let requests = || -> Vec<serde_json::Value> {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            let _ = std::fs::remove_file(&log);
            text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        };
        let run = || -> (serde_json::Value, String) {
            let req = serde_json::json!({ "org": "perplexity", "window": 900, "security": security, "api": base, "oauth": base });
            let (ok, out) = run_python(&script, &req, &[]);
            assert!(ok, "{out}");
            (serde_json::from_str(&out).unwrap(), out)
        };
        let row = |report: &serde_json::Value| report["servers"][0].clone();
        let exp_near = |r: &serde_json::Value, left: i64| {
            let exp = r["expires_at"].as_i64().unwrap();
            assert!((unix_now() + left - 10..=unix_now() + left).contains(&exp), "{exp}");
            assert_eq!(r["entry"]["expires_at"], exp);
            exp
        };

        // Far from expiry: one lookup, no refresh. The refresh token is stored plain.
        seed("acc-far", "ref-ok");
        let (report, _) = run();
        exp_near(&row(&report), 3000);
        assert_eq!((row(&report)["key"].as_str(), row(&report)["entry"]["access_token"].as_str(), row(&report).get("refreshed")), (Some("perplexity"), Some("acc-far"), None));
        assert_eq!(requests(), [serde_json::json!({ "path": "/v2/access-token", "token": "acc-far" })]);

        // In the window, and after a 401: refreshed with bk's form, both tokens written back base64'd.
        for access in ["acc-soon", "acc-gone"] {
            seed(access, "ref-ok");
            let (report, out) = run();
            assert!(!out.contains("ref-"), "no refresh token in the report: {out}");
            assert_eq!((row(&report)["refreshed"].as_bool(), row(&report)["entry"]["access_token"].as_str()), (Some(true), Some("acc-new")), "{access}");
            exp_near(&row(&report), 3600);
            assert_eq!(stored(), serde_json::json!({ "buildkite-cli|perplexity": b64("acc-new"), "buildkite-cli-refresh|perplexity": b64("ref-new") }));
            let posts: Vec<_> = requests().into_iter().filter(|r| r["path"] == "/oauth/token").collect();
            assert_eq!(posts, [serde_json::json!({ "path": "/oauth/token", "form": { "grant_type": "refresh_token", "refresh_token": "ref-ok", "client_id": "5214b230f06b48938ab5" } })]);
        }

        // Refused: the login has ended; the keychain is left alone, no token goes out.
        seed("acc-gone", "dead");
        let before = stored();
        let (report, _) = run();
        assert_eq!(row(&report), serde_json::json!({ "key": "perplexity", "expires_at": 0, "error": "HTTP 400 invalid_grant The refresh token is invalid.", "login_active": false }));
        assert_eq!(stored(), before);

        // Refused because bk rotated meanwhile: bk's tokens win.
        seed("acc-gone", "race");
        let (report, _) = run();
        assert_eq!((row(&report)["entry"]["access_token"].as_str(), row(&report).get("error"), row(&report).get("refreshed")), (Some("acc-bk"), None, None));
        exp_near(&row(&report), 3500);

        // A transient failure while the token still works: reported, the token still goes.
        seed("acc-soon", "flaky");
        let (report, _) = run();
        assert_eq!((row(&report)["error"].as_str(), row(&report)["entry"]["access_token"].as_str(), row(&report).get("login_active")), (Some("HTTP 503"), Some("acc-soon"), None));

        // A token without an expiry is never refreshed.
        seed("acc-forever", "ref-ok");
        let (report, _) = run();
        assert_eq!(row(&report), serde_json::json!({ "key": "perplexity", "expires_at": 0, "entry": { "access_token": "acc-forever", "expires_at": 0 } }));

        std::fs::write(&keychain, "{}").unwrap();
        assert_eq!(run().0, serde_json::json!({ "missing": true }));
        let _ = server.kill();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// cli-token-sync, buildkite: MERGE_PY against a temp store path — creates
    /// it (700/600) under bk's lock, writes the token with "shm" preferred,
    /// keeps the box's refresh token and other orgs, writes only on change,
    /// never clobbers a broken file.
    #[test]
    fn cli_token_sync_buildkite_merge_on_a_temp_store() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let lua = mlua::Lua::new();
        let script: String = cli_token_source(&lua, "buildkite").get("MERGE_PY").unwrap();
        let root = std::env::temp_dir().join(format!("kt-bkshm-{}", kitchen_core::util::new_id()));
        let (dir, file) = (root.join("buildkite-cli-1000"), root.join("buildkite-cli-1000/credentials.json"));
        let run = |token: &str| run_python(&script, &serde_json::json!({ "servers": [{ "key": "perplexity", "entry": { "access_token": token, "expires_at": 5 } }] }), &[("BUILDKITE_CREDENTIAL_STORE_PATH", Some(&file))]);
        let read = || -> serde_json::Value { serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap() };
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        assert_eq!(run("acc-1"), (true, "updated perplexity\n".into()), "no store yet");
        assert_eq!((mode(&dir), mode(&file), mode(&dir.join(".credentials.lock"))), (0o700, 0o600, 0o600));
        assert_eq!(read(), serde_json::json!({ "services": { "buildkite-cli": { "perplexity": "acc-1" } }, "preferred_stores": { "buildkite-cli": { "perplexity": "shm" } } }));
        let before = std::fs::metadata(&file).unwrap();
        assert_eq!(run("acc-1"), (true, String::new()), "unchanged: nothing printed");
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), before.ino(), "unchanged: not rewritten");

        let boxed = serde_json::json!({
            "services": { "buildkite-cli": { "perplexity": "box-acc", "other": "o" }, "buildkite-cli-refresh": { "perplexity": "box-ref" } },
            "preferred_stores": { "buildkite-cli-refresh": { "perplexity": "shm" } },
        });
        std::fs::write(&file, boxed.to_string()).unwrap();
        assert_eq!(run("acc-2"), (true, "updated perplexity\n".into()));
        assert_eq!(
            read(),
            serde_json::json!({
                "services": { "buildkite-cli": { "perplexity": "acc-2", "other": "o" }, "buildkite-cli-refresh": { "perplexity": "box-ref" } },
                "preferred_stores": { "buildkite-cli-refresh": { "perplexity": "shm" }, "buildkite-cli": { "perplexity": "shm" } },
            }),
            "the box's refresh token and other orgs stay"
        );
        std::fs::write(&file, "").unwrap();
        assert_eq!(run("acc-3"), (true, "updated perplexity\n".into()), "an empty file is an empty store, as for bk");

        for broken in ["{not json", "[]", r#"{"services": []}"#, r#"{"services": {"buildkite-cli": 3}}"#] {
            std::fs::write(&file, broken).unwrap();
            assert!(!run("acc-4").0, "{broken:?}: fails");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), broken, "{broken:?}: left alone");
        }
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, [".credentials.lock", "credentials.json"], "no temp files left");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `unix` as RFC 3339 at UTC offset `offset` (seconds) with `frac` after the
    /// seconds, as Go writes a local time: rfc3339(0, -8 * 3600, ".5") ==
    /// "1969-12-31T16:00:00.5-08:00".
    fn rfc3339(unix: i64, offset: i64, frac: &str) -> String {
        let t = unix + offset;
        let (days, secs) = (t.div_euclid(86400), t.rem_euclid(86400));
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
        let year = yoe + era * 400 + i64::from(month <= 2);
        let zone = if offset == 0 { "Z".to_string() } else { format!("{}{:02}:{:02}", if offset < 0 { '-' } else { '+' }, offset.abs() / 3600, offset.abs() % 3600 / 60) };
        format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{frac}{zone}", secs / 3600, secs % 3600 / 60, secs % 60)
    }

    /// cli-token-sync, serval: MERGE_PY against a temp config dir — creates the
    /// profile (600) and config.json in $XDG_CONFIG_HOME or ~/.config/serval
    /// (dirs 700), writes RFC 3339 times, writes only a token that lasts
    /// longer, keeps the box's own refresh token for the same org, never
    /// touches an existing config.json or clobbers a broken profile.
    #[test]
    fn cli_token_sync_serval_merge_on_a_temp_home() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let lua = mlua::Lua::new();
        let script: String = cli_token_source(&lua, "serval").get("MERGE_PY").unwrap();
        let home = std::env::temp_dir().join(format!("kt-serval-{}", kitchen_core::util::new_id()));
        let xdg = home.join("xdg");
        std::fs::create_dir_all(&home).unwrap();
        let (dir, profiles) = (xdg.join("serval"), xdg.join("serval/profiles"));
        let (file, config) = (profiles.join("default.json"), dir.join("config.json"));
        let run = |payload: &serde_json::Value| run_python(&script, payload, &[("HOME", Some(&home)), ("XDG_CONFIG_HOME", Some(&xdg))]);
        let read = |p: &std::path::Path| -> serde_json::Value { serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap() };
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let left = || -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&profiles).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        };
        let exp = 1_900_000_000i64; // 2030-03-17T17:46:40Z
        let entry = |tok: &str, exp: i64, org: &str| serde_json::json!({ "access_token": tok, "expires_at": exp, "org_id": org, "org_name": "Perplexity", "instance_url": "" });
        let payload = |key: &str, e: &serde_json::Value| serde_json::json!({ "servers": [{ "key": key, "entry": e }] });
        let boxed = |expires_at: &str, org: &str| {
            let p = serde_json::json!({ "access_token": "box", "refresh_token": "box-ref", "expires_at": expires_at, "org_id": org, "org_name": "Perplexity", "instance_url": "", "extra": 1 });
            std::fs::write(&file, p.to_string()).unwrap();
        };
        let mac = entry("mac-1", exp, "org-1");

        assert_eq!(run(&payload("default", &mac)), (true, "updated default\n".into()), "no ~/.config/serval yet");
        assert_eq!((mode(&dir), mode(&profiles), mode(&file), mode(&config)), (0o700, 0o700, 0o600, 0o600));
        let mut got = read(&file);
        assert!(got["stored_at"].as_str().unwrap().ends_with('Z'), "{got}");
        got.as_object_mut().unwrap().remove("stored_at");
        assert_eq!(got, serde_json::json!({ "access_token": "mac-1", "expires_at": "2030-03-17T17:46:40Z", "org_id": "org-1", "org_name": "Perplexity", "instance_url": "", "refresh_token": "" }));
        assert_eq!(read(&config), serde_json::json!({ "active_profile": "default" }));
        assert_eq!(left(), ["default.json"]);

        let before = std::fs::metadata(&file).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(run(&payload("default", &mac)), (true, String::new()), "unchanged: nothing printed");
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!((after.ino(), after.mtime_nsec()), (before.ino(), before.mtime_nsec()), "unchanged: not rewritten");

        // The box's own login, same org: its refresh token and other keys stay.
        boxed("2029-01-01T00:00:00Z", "org-1");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(run(&payload("default", &mac)), (true, "updated default\n".into()));
        let got = read(&file);
        assert_eq!((&got["access_token"], &got["refresh_token"], &got["extra"]), (&"mac-1".into(), &"box-ref".into(), &1.into()));
        assert_eq!(mode(&file), 0o600, "a 644 file comes back 600");

        // Go's local form: the same instant is not longer; one second less is.
        boxed("2030-03-17T09:46:40.123456789-08:00", "org-1");
        assert_eq!(run(&payload("default", &mac)), (true, String::new()), "the box's token lasts as long: left alone");
        boxed("2030-03-17T09:46:39-08:00", "org-1");
        assert_eq!(run(&payload("default", &mac)), (true, "updated default\n".into()));

        // Another org, or no org on either side: the box's refresh token goes.
        for (box_org, mac_org) in [("org-2", "org-1"), ("", "")] {
            boxed("2029-01-01T00:00:00Z", box_org);
            assert_eq!(run(&payload("default", &entry("mac-1", exp, mac_org))), (true, "updated default\n".into()));
            let got = read(&file);
            assert_eq!((&got["refresh_token"], got.get("extra")), (&"".into(), None), "{box_org:?}");
        }

        // An existing config.json is the box's choice of profile.
        std::fs::write(&config, r#"{"active_profile":"staging"}"#).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(run(&payload("default", &mac)), (true, "updated default\n".into()));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), r#"{"active_profile":"staging"}"#);

        for bad in ["../x", ".hidden", "default\n", ""] {
            assert!(!run(&payload(bad, &mac)).0, "{bad:?}: fails");
        }
        assert!(!xdg.join("serval/x.json").exists());
        assert_eq!(left(), ["default.json"], "bad names write nothing");
        assert_eq!(run(&payload("default", &entry("mac-2", 0, "org-1"))), (true, String::new()), "no expiry: skipped");

        for broken in ["{not json", "[]", ""] {
            std::fs::write(&file, broken).unwrap();
            assert!(!run(&payload("default", &entry("mac-3", exp + 1, "org-1"))).0, "{broken:?}: fails");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), broken, "{broken:?}: left alone");
        }
        assert_eq!(left(), ["default.json"], "no temp files left");

        let (ok, _) = run_python(&script, &payload("default", &mac), &[("HOME", Some(&home)), ("XDG_CONFIG_HOME", None)]);
        assert!(ok && home.join(".config/serval/profiles/default.json").exists(), "no $XDG_CONFIG_HOME: ~/.config");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// cli-token-sync, serval: MAC_PY against a fake Connect server — reads the
    /// active profile, refreshes only inside the window with serval's request,
    /// stores the rotated tokens (600) and keeps the refresh token out of the
    /// report; serval's own rotation wins a race; a refusal ends the login, a
    /// proxy's 403 does not.
    #[test]
    fn cli_token_sync_serval_mac_against_a_fake_api() {
        use mlua::LuaSerdeExt;
        use std::io::BufRead;
        use std::os::unix::fs::PermissionsExt;
        let lua = mlua::Lua::new();
        let script: String = cli_token_source(&lua, "serval").get("MAC_PY").unwrap();
        let root = std::env::temp_dir().join(format!("kt-serval-api-{}", kitchen_core::util::new_id()));
        let profiles = root.join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        let (file, config, log) = (profiles.join("work.json"), root.join("config.json"), root.join("requests.jsonl"));
        let fake = r#"
import http.server, json, os, sys, time
log, profile = sys.argv[1], sys.argv[2]
def edit(**kw):
    with open(profile) as f:
        p = json.load(f)
    p.update(kw)
    with open(profile, "w") as f:
        json.dump(p, f)
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def reply(self, code, body, ctype="application/json"):
        b = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        with open(log, "a") as f:
            f.write(json.dumps({"path": self.path, "type": self.headers["Content-Type"], "connect": self.headers["Connect-Protocol-Version"], "body": body}) + "\n")
        rt = body.get("refreshToken")
        if rt in ("race", "rotated"):  # serval refreshes at the same time
            edit(access_token="acc-cli", refresh_token="ref-cli", expires_at="2099-01-01T00:00:00Z")
        if rt in ("dead", "rotated"):
            return self.reply(403, {"code": "permission_denied", "message": "invalid_grant"})
        if rt == "proxy":
            return self.reply(403, b"<html>Forbidden</html>", "text/html")
        if rt == "touch":
            edit(stored_at="2026-01-01T00:00:00Z", org_name="Renamed")
        if rt == "readonly":
            os.chmod(os.path.dirname(profile), 0o500)
        info = {"accessToken": "acc-new", "tokenType": "Bearer", "expiresIn": 86400, "refreshToken": "ref-new"}
        if rt != "nounix":
            info["expiresAt"] = str(int(time.time()) + 86400)
        self.reply(200, {"authTokenInfo": info})
s = http.server.HTTPServer(("127.0.0.1", 0), H)
print(s.server_port, flush=True)
s.serve_forever()
"#;
        let mut server = std::process::Command::new("python3").arg("-c").arg(fake).arg(&log).arg(&file).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut port = String::new();
        std::io::BufReader::new(server.stdout.take().unwrap()).read_line(&mut port).unwrap();
        let api = format!("http://127.0.0.1:{}", port.trim());
        let requests = || -> Vec<serde_json::Value> {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            let _ = std::fs::remove_file(&log);
            text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        };
        let run = || -> (bool, serde_json::Value, String) {
            let (ok, out) = run_python(&script, &serde_json::json!({ "path": root, "window": 43200, "api": api }), &[]);
            (ok, serde_json::from_str(&out).unwrap_or_default(), out)
        };
        let read = || -> serde_json::Value { serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap() };
        let now = unix_now();
        let profile = |refresh: &str, expires_at: &str| {
            let p = serde_json::json!({ "instance_url": "", "org_id": "org-1", "org_name": "Perplexity", "access_token": "acc-old", "refresh_token": refresh, "expires_at": expires_at, "stored_at": "2026-12-01T01:58:42.73Z" });
            std::fs::write(&file, p.to_string()).unwrap();
        };
        let near_exp = now + 7200; // inside the 12 h window
        let near = rfc3339(near_exp, -8 * 3600, ".123456789"); // as the mac's serval writes it
        let new_exp = |r: &serde_json::Value| {
            let e = r["servers"][0]["expires_at"].as_i64().unwrap();
            assert!((now + 86390..now + 86410).contains(&e), "{e}");
            e
        };
        std::fs::write(&config, r#"{"active_profile": "work"}"#).unwrap();

        // 20 h left: nothing to do.
        profile("ref-old", &rfc3339(now + 72000, 0, ""));
        let (ok, report, out) = run();
        assert!(ok, "{out}");
        assert_eq!(report["servers"][0]["key"], "work");
        assert_eq!(report["servers"][0]["expires_at"], now + 72000);
        assert_eq!(report["servers"][0]["entry"]["access_token"], "acc-old");
        assert!(requests().is_empty(), "outside the window: no request");

        // 2 h left: refreshed with serval's request, stored, reported without the refresh token.
        profile("ref-old", &near);
        let (ok, report, out) = run();
        assert!(ok, "{out}");
        assert!(!out.contains("ref-"), "no refresh token in the report: {out}");
        let e = new_exp(&report);
        assert_eq!(
            report,
            serde_json::json!({ "servers": [{ "key": "work", "expires_at": e, "refreshed": true,
                "entry": { "access_token": "acc-new", "expires_at": e, "org_id": "org-1", "org_name": "Perplexity", "instance_url": "" } }] })
        );
        assert_eq!(
            requests(),
            [serde_json::json!({ "path": "/v1/svauth/svauth.user.SvUserAuthService/RefreshToken", "type": "application/json", "connect": "1", "body": { "refreshToken": "ref-old" } })]
        );
        let written = read();
        assert_eq!((&written["access_token"], &written["refresh_token"], &written["org_id"]), (&"acc-new".into(), &"ref-new".into(), &"org-1".into()));
        assert_eq!(written["expires_at"], rfc3339(e, 0, ""));
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

        // serval rotated the refresh token meanwhile: its tokens win.
        profile("race", &near);
        let (ok, report, _) = run();
        assert!(ok);
        assert_eq!(report["servers"][0].get("refreshed"), None);
        assert_eq!(report["servers"][0]["entry"]["access_token"], "acc-cli");
        assert_eq!((&read()["access_token"], &read()["refresh_token"]), (&"acc-cli".into(), &"ref-cli".into()));

        // serval changed something else meanwhile: ours is stored over its change.
        profile("touch", &near);
        let (ok, report, _) = run();
        assert!(ok && report["servers"][0]["refreshed"] == true);
        assert_eq!((&read()["refresh_token"], &read()["org_name"]), (&"ref-new".into(), &"Renamed".into()));

        profile("nounix", &near);
        let (ok, report, _) = run();
        assert!(ok);
        new_exp(&report);

        // Serval refuses the refresh token: the login has ended.
        profile("dead", &near);
        let dead = std::fs::read_to_string(&file).unwrap();
        let (ok, report, _) = run();
        assert!(ok);
        let row = &report["servers"][0];
        assert_eq!((&row["error"], &row["login_active"]), (&"HTTP 403 permission_denied invalid_grant".into(), &false.into()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), dead, "the file is left alone");
        let m = cli_token_sync_module(&lua);
        let src: mlua::Table = m.get::<mlua::Table>("sources").unwrap().get("serval").unwrap();
        let problem = |row: &serde_json::Value| -> Option<String> { m.get::<mlua::Function>("problem").unwrap().call((src.clone(), lua.to_value(row).unwrap(), mlua::Nil, unix_now(), 7)).unwrap() };
        assert_eq!(problem(row).as_deref(), Some("serval profile work: the mac's Serval login has ended; run serval login on the mac"));
        assert_eq!(row["entry"]["access_token"], "acc-old", "still works for 2 h: still pushed");

        // An expired token that cannot be refreshed is not pushed.
        profile("dead", &rfc3339(now - 10, 0, ""));
        let (_, report, _) = run();
        let usable: bool = m.get::<mlua::Function>("usable").unwrap().call((lua.to_value(&report["servers"][0]).unwrap(), unix_now())).unwrap();
        assert!(!usable);

        // A proxy's 403 is not Serval refusing the token: retried next pass.
        profile("proxy", &near);
        let (_, report, _) = run();
        assert_eq!((&report["servers"][0]["error"], report["servers"][0].get("login_active")), (&"HTTP 403".into(), None));

        // A refusal after serval rotated the token: serval's tokens, no error.
        profile("rotated", &near);
        let (_, report, _) = run();
        assert_eq!((report["servers"][0].get("error"), &report["servers"][0]["entry"]["access_token"]), (None, &"acc-cli".into()));
        requests();

        let mut other = read();
        other["instance_url"] = "https://x".into();
        other["expires_at"] = near.clone().into();
        std::fs::write(&file, other.to_string()).unwrap();
        let (_, report, _) = run();
        assert_eq!((&report["servers"][0]["error"], &report["servers"][0]["entry"]["access_token"]), (&"unsupported instance_url".into(), &"acc-cli".into()));

        profile("ref-old", "garbage");
        let (_, report, _) = run();
        assert_eq!((&report["servers"][0]["error"], report["servers"][0].get("entry")), (&"unreadable expires_at".into(), None));
        assert!(requests().is_empty(), "no refresh for an instance_url or an unreadable expiry");

        // The profile can't be stored after the RPC: the new token still goes out.
        profile("readonly", &near);
        let (ok, report, _) = run();
        std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(ok);
        assert!(report["servers"][0]["error"].as_str().unwrap().starts_with("refreshed but not stored"), "{report}");
        assert_eq!(report["servers"][0]["entry"]["access_token"], "acc-new");
        requests();

        let mut left: Vec<String> = std::fs::read_dir(&profiles).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["work.json"], "no temp files left");

        // No config.json means "default", and there is no default profile.
        std::fs::remove_file(&config).unwrap();
        assert_eq!(run().1, serde_json::json!({ "missing": true }));
        let _ = server.kill();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `kitchen.every` runs on schedule and records its runs (stats, errors,
    /// SQLite); `t:run()` starts one now; a reload never overlaps a run that is
    /// still going. `kitchen.dashboard` sections follow the dashboard event.
    #[test]
    fn plugin_timers_and_dashboard() {
        let root = std::env::temp_dir().join(format!("kt-timers-{}", kitchen_core::util::new_id()));
        let dir = root.join("tick");
        std::fs::create_dir_all(&dir).unwrap();
        let out = root.join("slow.txt");
        std::fs::write(dir.join("plugin.toml"), format!("name = \"tick\"\napi = 6\n[config]\nout = {:?}\n", out.display().to_string())).unwrap();
        std::fs::write(
            dir.join("init.lua"),
            r#"
local n = 0
kitchen.every("fast", 0.05, function()
  n = n + 1
  if n == 1 then error("boom") end
  return { n = n }, { w1 = { here = n } }
end, { desc = "fast one", first_delay = 0 })
local function note(s)
  local f = io.open(kitchen.config.out, "a"); f:write(s .. "\n"); f:close()
end
local slow = kitchen.every("slow", 3600, function()
  note("start")
  kitchen.run_sync({ sh = "sleep 0.6" })
  note("end")
  return { ok = 1 }
end, { first_delay = 3600 })
kitchen.command("slow", function() slow:run() end)
kitchen.on("dashboard", function(ev)
  if ev.open then
    kitchen.dashboard.set(ev.workspace, { { title = "T", rows = { { label = "a", value = "1", fraction = 0.5 } } } })
  end
end)
"#,
        )
        .unwrap();
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![root.clone()]);
        let info = |name: &str| host.timers.list().into_iter().find(|t| t.name == name);
        wait(&|| info("fast").is_some_and(|t| t.state.runs >= 3 && t.state.last_error.is_none()));
        let fast = info("fast").unwrap();
        assert_eq!((fast.desc.as_str(), fast.interval_secs), ("fast one", 0.05));
        assert!(fast.state.stats["n"].as_i64().unwrap() >= 2 && fast.state.workspaces["w1"]["here"].is_number());
        assert!(engine.state().toasts.iter().any(|t| t.text.contains("boom")), "a failing run is reported");
        let saved = engine.db().timer_state("tick", "fast").unwrap().unwrap();
        assert!(serde_json::from_str::<TimerState>(&saved).unwrap().runs >= 2, "{saved}");

        // Start the slow one; while it runs, reload and ask the new load to run it again.
        let read = || std::fs::read_to_string(&out).unwrap_or_default();
        host.invoke("tick.slow", serde_json::json!({}), false).unwrap();
        wait(&|| read() == "start\n");
        host.reload(Some("tick")).unwrap();
        wait(&|| {
            let generation = lock(&host.slots)[0].generation;
            host.registry().commands.iter().any(|c| c.name == "tick.slow") && host.current("tick", generation)
        });
        host.invoke("tick.slow", serde_json::json!({}), false).unwrap();
        wait(&|| read() == "start\nend\n");
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(read(), "start\nend\n", "no second run while the first was going, none right after");
        assert_eq!(info("slow").unwrap().state.runs, 1);
        host.invoke("tick.slow", serde_json::json!({}), false).unwrap();
        wait(&|| read() == "start\nend\nstart\nend\n");
        wait(&|| info("slow").is_some_and(|t| t.state.runs == 2 && !t.running));

        // Dashboard sections arrive when the dashboard opens and go with the plugin.
        host.dashboard_shown("w1", true);
        wait(&|| host.dashboard.get("w1").is_some());
        assert_eq!(host.dashboard.get("w1").unwrap()[0].1[0].rows[0].fraction, Some(0.5));
        assert_eq!(host.dashboard.showing(), ["w1"]);
        host.reload(Some("tick")).unwrap();
        assert!(host.dashboard.get("w1").is_none(), "cleared on unload");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `kitchen.conversation`: a plugin answers the `conversation` event
    /// with a PR view's entries and suggestions; `showing()` lists the
    /// views on screen; `compose` asks the tab's viewer for its comment box;
    /// a reload clears the plugin's part.
    #[test]
    fn plugin_conversation() {
        let root = std::env::temp_dir().join(format!("kt-conv-{}", kitchen_core::util::new_id()));
        let dir = root.join("thread");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.toml"), "name = \"thread\"\napi = 18\n").unwrap();
        std::fs::write(
            dir.join("init.lua"),
            r#"
kitchen.on("conversation", function(ev)
  if ev.open then
    local n = #kitchen.conversation.showing()
    kitchen.conversation.set({ host = ev.host, worktree = ev.worktree }, {
      repo = "o/r",
      entries = { { id = "c1", title = "@al · " .. ev.tab, body = "showing " .. n } },
      suggestions = { { text = "atlantis plan", detail = "every project" } },
    })
    kitchen.conversation.compose(ev.tab, "atlantis apply ")
  end
end)
"#,
        )
        .unwrap();
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![root.clone()]);
        wait(&|| !host.listeners("conversation").is_empty());
        let view = PrView { host: "local".into(), worktree: "/w/repo-kitchen-pr-12".into() };
        host.conversation_shown(&view, "t1", true);
        wait(&|| host.conversation.get(&view).is_some());
        let c = host.conversation.get(&view).unwrap();
        assert_eq!((c.entries[0].title.as_str(), c.entries[0].body.as_str()), ("@al · t1", "showing 1"));
        assert_eq!((c.suggestions[0].text.as_str(), c.repo.as_deref()), ("atlantis plan", Some("o/r")));
        let pushed = std::cell::RefCell::new(Vec::new());
        wait(&|| {
            pushed.borrow_mut().extend(engine.take_ui_commands());
            pushed.borrow().iter().any(|c| matches!(c, crate::engine::UiCommand::Compose { tab_id, text } if tab_id == "t1" && text == "atlantis apply "))
        });
        host.conversation_shown(&view, "t1", false);
        assert!(host.conversation.showing().is_empty());
        host.reload(Some("thread")).unwrap();
        assert!(host.conversation.get(&view).is_none(), "cleared on unload");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reload_drops_a_plugin_chord_that_now_collides() {
        let root = std::env::temp_dir().join(format!("kt-plugins-{}", kitchen_core::util::new_id()));
        let dir = root.join("demo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.toml"), "name = \"demo\"\n").unwrap();
        std::fs::write(
            dir.join("init.lua"),
            "kitchen.command(\"hi\", function() end)\nkitchen.keymap(\"cmd+shift+y\", \"demo.hi\")\nkitchen.keymap(\"viewer\", \"<leader>h\", \"demo.hi\")\n",
        )
        .unwrap();
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![root.clone()]);
        wait(&|| host.registry().chords.len() == 1 && host.registry().viewer_maps.len() == 1);
        host.recheck_chords();
        assert_eq!(host.registry().chords.len(), 1, "no collision under the defaults");
        let km = crate::keybindings::Keymap::with_user("[global]\nquit = [\"cmd+shift+y\"]\n[vim]\nscroll_center = [\"\\\\h\"]\n");
        crate::keybindings::with_keymap(km, || host.recheck_chords());
        assert!(host.registry().chords.is_empty(), "⌘⇧Y is quit now");
        assert!(host.registry().viewer_maps.is_empty(), "\\h is a vim key now");
        let log = std::fs::read_to_string(PluginHost::log_path("demo")).unwrap_or_default();
        assert!(log.contains("built-in shortcut"), "{log}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bundled_plugins() {
        let repo_plugins = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![repo_plugins]);
        wait(&|| host.list().len() == 12 && host.registry().viewer_maps.len() == 5 && host.registry().providers.len() == 2 && host.listeners("open") == ["github"]);
        assert!(host.has_provider("definition", "py") && !host.has_provider("definition", "rs"));
        for p in host.list() {
            assert_eq!(p.status, Status::Running, "{}", p.name);
        }
        let wt = std::env::temp_dir().join(format!("kt-bundled-{}", kitchen_core::util::new_id()));
        std::fs::create_dir_all(&wt).unwrap();
        let text = "import os\n\ndef f():\n\t# TODO: é tidy\n\treturn undefined_name\n";
        let key = FileKey { host: "local".into(), worktree: wt.display().to_string(), path: "m.py".into() };
        host.file_loaded(key.clone(), Arc::from(text), false);
        let v = content_hash(text);
        wait(&|| host.decor.get(&key).is_some_and(|d| !d.highlights(&v).is_empty()));
        let d = host.decor.get(&key).unwrap();
        let h = &d.highlights(&v)[0];
        assert_eq!((h.line, h.col, h.end_col), (4, 4, Some(8)));
        // markdown renders .md files as they open, and binds ⌘⇧V.
        let md = FileKey { path: "README.md".into(), ..key.clone() };
        host.file_loaded(md.clone(), Arc::from("# Hi\n\ntext\n"), false);
        let mv = content_hash("# Hi\n\ntext\n");
        wait(&|| host.decor.get(&md).is_some_and(|d| d.render(&mv).is_some()));
        assert_eq!(host.decor.get(&md).unwrap().render(&mv).unwrap()[0].markdown, "# Hi\n\ntext");
        assert!(host.registry().chords.iter().any(|c| c.command == "markdown.toggle" && c.chord.label() == "⌘⇧V"));
        // The default keybindings.toml lists every bundled plugin's own keys.
        let listed: HashMap<String, String> = include_str!("../../assets/keybindings.toml")
            .split_once("\n[plugins]")
            .unwrap()
            .1
            .lines()
            .filter_map(|l| {
                let (name, rest) = l.strip_prefix("# \"")?.split_once("\" = [\"")?;
                Some((name.to_string(), rest.split_once('"')?.0.to_string()))
            })
            .collect();
        let reg = host.registry();
        for c in &reg.chords {
            let key = listed.get(&c.command).unwrap_or_else(|| panic!("keybindings.toml [plugins] lacks {}", c.command));
            assert_eq!(Binding::parse(key, &[]).unwrap(), c.chord, "{}", c.command);
        }
        for m in &reg.viewer_maps {
            assert_eq!(listed.get(&m.command), Some(&format!("<leader>{}", m.keys)), "keybindings.toml [plugins] {}", m.command);
        }
        if std::process::Command::new("ruff").arg("--version").output().is_ok() {
            wait(&|| host.decor.get(&key).is_some_and(|d| !d.diagnostics(&v).is_empty()));
            let d = host.decor.get(&key).unwrap();
            let codes: Vec<(Option<&str>, usize, usize)> = d.diagnostics(&v).iter().map(|(_, d)| (d.code.as_deref(), d.line, d.col)).collect();
            assert!(codes.contains(&(Some("F401"), 1, 8)), "{codes:?}");
            assert!(codes.contains(&(Some("F821"), 5, 9)), "{codes:?}");
        }
        let _ = std::fs::remove_dir_all(&wt);
    }

    /// ruff over ssh on a real devbox worktree (KT_VIEWER_HOST / KT_VIEWER_WT).
    #[test]
    #[ignore]
    fn devbox_ruff() {
        let (h, wt) = (std::env::var("KT_VIEWER_HOST").unwrap(), std::env::var("KT_VIEWER_WT").unwrap());
        let repo_plugins = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![repo_plugins]);
        wait(&|| host.list().len() == 11 && host.registry().viewer_maps.len() == 2);
        let text = "import os\n\nprint(nope)\n";
        let key = FileKey { host: h, worktree: wt, path: "aster/kitchen_probe.py".into() };
        let start = Instant::now();
        host.file_loaded(key.clone(), Arc::from(text), false);
        wait(&|| host.decor.get(&key).is_some_and(|d| !d.diagnostics(&content_hash(text)).is_empty()));
        let d = host.decor.get(&key).unwrap();
        for (_, d) in d.diagnostics(&content_hash(text)) {
            eprintln!("{:?} {}:{} {}", d.code, d.line, d.col, d.message);
        }
        eprintln!("round trip {:?}", start.elapsed());
    }

    /// Ask `host` for `kind` at (line, col) of `key` and wait for the answer.
    fn ask(host: &Arc<PluginHost>, kind: &str, key: &FileKey, line: usize, col: usize) -> ProviderReply {
        let (tx, rx) = std::sync::mpsc::channel();
        let file = serde_json::json!({ "host": key.host, "worktree": key.worktree, "path": key.path, "abs": key.abs() });
        let ctx = serde_json::json!({ "viewer": { "path": key.path, "file": file, "line": line, "col": col } });
        assert!(host.provide(kind, &filetype_of(&key.path), ctx, move |r| {
            let _ = tx.send(r);
        }));
        rx.recv_timeout(Duration::from_secs(120)).expect("provider answered")
    }

    /// plugins/teammates/lua/proto.lua as global `M`, with a stub `kitchen`
    /// whose json is serde_json, and an `eq(got, want, what)` helper that
    /// compares as JSON.
    fn teammates_proto() -> mlua::Lua {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let decode = lua
            .create_function(|lua, s: String| lua.to_value(&serde_json::from_str::<serde_json::Value>(&s).map_err(mlua::Error::external)?))
            .unwrap();
        let encode = lua.create_function(|lua, v: mlua::Value| serde_json::to_string(&lua.from_value::<serde_json::Value>(v)?).map_err(mlua::Error::external)).unwrap();
        let json = lua.create_table().unwrap();
        json.set("decode", decode).unwrap();
        json.set("encode", encode).unwrap();
        let k = lua.create_table().unwrap();
        k.set("json", json).unwrap();
        lua.globals().set("kitchen", k).unwrap();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/teammates/lua/proto.lua");
        let m: mlua::Table = lua.load(std::fs::read_to_string(path).unwrap()).eval().unwrap();
        lua.globals().set("M", m).unwrap();
        lua.load(
            r#"
            function eq(got, want, what)
              local g, w = kitchen.json.encode(got), kitchen.json.encode(want)
              if g ~= w then error((what or "") .. ": got " .. g .. ", want " .. w, 2) end
            end
            WS = {
              { id = "w1", name = "kitchen", host = "local", repo_path = "/r", tabs = {
                  { id = "a", title = "A", worktree = "/r-a", branch = "william/a", agent_state = "idle" },
                  { id = "b", title = "B", worktree = "/r-b" } } },
              { id = "w2", name = "agi", host = "box", repo_path = "/agi", tabs = {
                  { id = "c", title = "C", worktree = "/agi-c", agent_state = "working" } } },
            }
            CFG = { workspaces = { "kitchen" } }
            "#,
        )
        .exec()
        .unwrap();
        lua
    }

    /// teammates: addresses, access, replies, the text typed into a session.
    #[test]
    fn teammates_addresses_and_access() {
        teammates_proto()
            .load(
                r#"
                eq(M.root("agent/teammates/task_1"), "agent/teammates", "task suffix dropped")
                eq(M.root("session/s_1"), "session/s_1")
                eq({ M.sid("session/s_1"), M.sid("s_1") }, { "s_1", "s_1" })
                local st = M.new_state()
                eq({ M.allowed("start", "agent/teammates", nil, nil, "w1", CFG, st, WS) }, { true }, "opted in by name")
                local ok, why = M.allowed("start", "agent/teammates", nil, nil, "w2", CFG, st, WS)
                assert(not ok and why:find("not shared"), why)
                eq({ M.allowed("start", "agent/teammates", nil, nil, "w2", { workspaces = { "w2" } }, st, WS) }, { true }, "by id")
                eq({ M.allowed("start", "agent/teammates", nil, nil, "nope", CFG, st, WS) }, { false, "unknown workspace nope" })
                local sess = { origin = "agent/teammates" }
                eq({ M.allowed("send", "agent/teammates/x", sess, "a", "w1", CFG, st, WS) }, { true }, "the origin, any task")
                assert(not M.allowed("send", "agent/other", sess, "a", "w1", CFG, st, WS), "another agent")
                assert(not M.allowed("cancel", "agent/other", {}, "a", "w1", CFG, st, WS), "a t_ tab nobody shared")
                st.shared.a = true
                eq({ M.allowed("send", "agent/other", {}, "a", "w1", CFG, st, WS) }, { true }, "shared")
                eq({ M.allowed("ask", "agent/other", nil, "a", "w1", CFG, M.new_state(), WS) }, { true }, "ask is read-only")
                eq(({ M.allowed("read", "agent/other", nil, "c", "w2", CFG, st, WS) })[1], false, "not in an opted-in workspace")

                local req = { id = "m1", from = "agent/teammates", to = "session/s_1", thread = "th", kind = "ask" }
                eq(M.reply(req, "answer", { request = "m1", text = "x" }, "c1"),
                   { body = { request = "m1", text = "x" }, from = "session/s_1", id = "c1", kind = "answer", thread = "th", to = "agent/teammates" })
                eq(M.event({ reply_to = "agent/teammates", thread = "th" }, "s_1", "turn", { text = "hi" }, "c2"),
                   { body = { text = "hi" }, from = "session/s_1", id = "c2", kind = "turn", thread = "th", to = "agent/teammates" })

                local env = { from = "agent/teammates", thread = "th", body = { prompt = "do it", text = "more" } }
                local p = M.start_prompt(env, "s_1")
                assert(p:find("[kitchen session s_1]", 1, true) and p:find("do it", 1, true) and p:find("message from agent/teammates", 1, true), p)
                eq(M.wrap(env, "s_1"), "[kitchen · message from agent/teammates · session s_1 · thread th]\nmore" .. M.REPLY_NOTE)
                assert(M.REPLY_NOTE:find("teammates.send", 1, true) and p:find(M.REPLY_NOTE, 1, true), "both say how to write back")

                local s = M.decode_state("not json", kitchen.json.decode)
                eq(s.sessions, {}, "garbage gives an empty state")
                s = M.decode_state('{"shared":{"a":true},"seen":["x"]}', kitchen.json.decode)
                eq({ s.shared.a, M.seen(s, "x"), M.seen(s, "y"), #s.pending }, { true, true, false, 0 })
                for i = 1, M.SEEN_MAX + 3 do M.mark_seen(s, "id" .. i) end
                eq({ #s.seen, M.seen(s, "id1"), M.seen(s, "id" .. (M.SEEN_MAX + 3)) }, { M.SEEN_MAX, false, true }, "trimmed")
                "#,
            )
            .exec()
            .unwrap();
    }

    /// teammates: agent-state transitions → state / turn / closed / deliver.
    #[test]
    fn teammates_transitions() {
        teammates_proto()
            .load(
                r#"
                local function kinds(actions)
                  local out = {}
                  for _, a in ipairs(actions) do out[#out + 1] = a.kind .. ":" .. (a.sid or a.entry.sid) .. (a.state and (":" .. a.state) or "") end
                  return out
                end
                local st = M.new_state()
                st.sessions.s_1 = { tab = "a", status = "running", last_state = "working" }
                st.sessions.s_2 = { tab = "b", status = "running", armed = true }
                st.sessions.s_9 = { tab = "a", status = "creating" }
                eq(kinds(M.transitions(st, WS, 100)), { "state:s_1:idle" }, "idle; nil state is never idle; creating ignored")
                eq(st.sessions.s_1.idle_since, 100)
                eq(kinds(M.transitions(st, WS, 102)), {}, "no change")
                st.sessions.s_1.armed = true
                eq(kinds(M.transitions(st, WS, 104)), { "turn:s_1" }, "idle and armed")
                WS[1].tabs[1].agent_state = "needs-you"
                eq(kinds(M.transitions(st, WS, 106)), { "state:s_1:needs-you" })
                WS[1].tabs[1].agent_state = "idle"
                st.sessions.s_1.last_state = "idle"

                local e = { sid = "s_1", env = { body = { text = "x" } }, sending = false, force_at = 0 }
                st.pending = { e }
                eq(kinds(M.transitions(st, WS, 108)), { "turn:s_1" }, "armed: the reply comes first")
                st.sessions.s_1.armed = false
                eq(kinds(M.transitions(st, WS, 110)), { "deliver:s_1" }, "its turn is over")
                e.sending = true
                eq(kinds(M.transitions(st, WS, 112)), {}, "already going")
                e.sending = false
                local e2 = { sid = "s_1", env = {}, sending = false, force_at = 0 }
                st.pending = { e, e2 }
                eq(kinds(M.transitions(st, WS, 113)), { "deliver:s_1" }, "one at a time per session")
                st.pending = { { sid = "s_3", env = {}, sending = false, force_at = 120 } }
                st.sessions.s_3 = { tab = "c", status = "running", armed = true, last_state = "working" }
                eq(kinds(M.transitions(st, WS, 119)), {}, "working, not forced yet")
                eq(kinds(M.transitions(st, WS, 120)), { "deliver:s_3" }, "force_at passed")

                st = M.new_state()
                st.sessions.s_4 = { tab = "gone", status = "running" }
                st.sessions.t_x = { tab = "gone2" }
                for i = 1, 10 do eq(kinds(M.transitions(st, {}, i)), {}, "an empty list closes nothing") end
                local closed = {}
                for i = 1, 8 do
                  for _, k in ipairs(kinds(M.transitions(st, WS, i))) do closed[#closed + 1] = i .. ":" .. k end
                end
                eq(closed, { "5:closed:s_4", "5:closed:t_x" }, "after CLOSED_AFTER polls, once")
                st.sessions.s_5 = { tab = "gone", status = "running" }
                for i = 1, 3 do M.transitions(st, WS, i) end
                st.sessions.s_5.tab = "a"
                M.transitions(st, WS, 4)
                eq(st.sessions.s_5.missing, 0, "a tab that comes back resets the count")
                "#,
            )
            .exec()
            .unwrap();
    }

    /// teammates: transcript tail, project dir, ask job, directory and resolve.
    #[test]
    fn teammates_transcript_and_directory() {
        let lua = teammates_proto();
        lua.load(
            r#"
            local enc = kitchen.json.encode
            local function line(uuid, id, blocks, side)
              return enc({ type = "assistant", uuid = uuid, isSidechain = side or false, message = { id = id, content = blocks } })
            end
            local text = function(t) return { type = "text", text = t } end
            local tool = { type = "tool_use", name = "Bash" }
            local out = table.concat({
              "sess-1",
              line("u1", "m1", { text("hello") }),
              line("u1b", "m1", { text("world") }),
              line("s1", "ms", { text("sidechain") }, true),
              line("u2", "m2", { tool }),
              "<<prs>>", "12", "  https://github.com/o/r/pull/3  ", "",
            }, "\n")
            local t = M.parse_transcript(out, kitchen.json.decode)
            eq(t, { claude_session = "sess-1", prs = { "12", "https://github.com/o/r/pull/3" },
                    reply = { pending_tool = true, text = "hello\n\nworld", uuid = "u1b" } }, "text blocks joined; a later tool call pends")
            t = M.parse_transcript(out:gsub("<<prs>>", line("u3", "m3", { text("done") }) .. "\n<<prs>>"), kitchen.json.decode)
            eq({ t.reply.text, t.reply.uuid, t.reply.pending_tool }, { "done", "u3", false })
            t = M.parse_transcript("\n<<prs>>\n", kitchen.json.decode)
            eq({ t.claude_session, t.reply, #t.prs }, { nil, nil, 0 }, "no transcript")

            local argv, stdin = M.ask_job("sess-1", "-rf why?")
            eq(argv[#argv], "--no-session-persistence")
            for _, a in ipairs(argv) do assert(a ~= "-rf why?", "the question is never an argument") end
            eq(stdin, M.SIDE_QUESTION .. "-rf why?")

            local sh = M.transcript_sh("/r-a", "a", nil, "[kitchen session s_1]")
            assert(sh:find("*'-r-a'", 1, true) and sh:find("<<prs>>", 1, true) and sh:find("'/r-a/.kitchen/tabs/a/prs'", 1, true), sh)

            local st = M.new_state()
            st.sessions.s_1 = { tab = "a", status = "running", origin = "agent/teammates" }
            st.shared.b = true
            local d = M.directory(CFG, st, WS, "mac")
            eq(d, { node = "mac", workspaces = { { host = "local", id = "w1", name = "kitchen", repo = "/r", sessions = {
                { access = "owner", branch = "william/a", origin = "agent/teammates", session = "s_1", state = "idle", tab = "a", title = "A" },
                { access = "shared", session = "t_b", tab = "b", title = "B" } } } } }, "only opted-in workspaces")

            eq(M.resolve(st, WS, CFG, "s_1").tab, "a")
            eq(M.resolve(st, WS, CFG, "t_a").sid, "s_1", "a tab with an s_ session resolves to it")
            local r = M.resolve(st, WS, CFG, "t_b")
            eq({ r.sid, r.worktree, r.host, st.sessions.t_b.tab }, { "t_b", "/r-b", "local", "b" }, "made on demand")
            eq({ M.resolve(st, WS, CFG, "t_c"), M.resolve(st, WS, CFG, "t_zz"), M.resolve(st, WS, CFG, "s_9") }, {}, "not opted in / gone / unknown")
            eq(M.tab_sid(st, "a"), "s_1")
            eq(M.tab_sid(st, "b"), "t_b")
            "#,
        )
        .exec()
        .unwrap();
        let m: mlua::Table = lua.globals().get("M").unwrap();
        let dir: mlua::Function = m.get("project_dir").unwrap();
        for path in ["/Users/w/Documents/the_kitchen-x", "/tmp/a b/c.d/", "/var/é/x", "/home/u/repo"] {
            assert_eq!(dir.call::<String>(path).unwrap(), kitchen_core::trace::project_dir_name(path), "{path}");
        }
    }

    /// teammates: a kitchen agent's outbox files.
    #[test]
    fn teammates_outbox() {
        teammates_proto()
            .load(
                r#"
                eq(M.parse_outbox("to: agent/teammates\nthread: thr_1\n---\nhello\nthere\n"),
                   { text = "hello\nthere", thread = "thr_1", to = "agent/teammates" }, "header")
                eq(M.parse_outbox("  just text\n"), { text = "just text" }, "no header")
                eq(M.parse_outbox("a --- b"), { text = "a --- b" }, "--- only counts on its own line")
                eq({ M.parse_outbox("to: kitchen/mac\n---\nx") }, { nil, "to: must be an agent/<name> address" })
                eq({ M.parse_outbox("to: agent/t\n---\n  \n") }, { nil, "the message is empty" })
                eq({ M.parse_outbox("hi: there\n---\nx") }, { nil, "header lines are 'to:' and 'thread:', then a '---' line" })
                eq(M.split_outbox("<<file a.md>>\nto: agent/t\n---\none\n\n<<file b c.md>>\n\n<<file d>>\ntwo\n"),
                   { { name = "a.md", text = "to: agent/t\n---\none\n" }, { name = "b c.md", text = "" }, { name = "d", text = "two\n" } },
                   "the newline before a marker belongs to it")
                eq(M.split_outbox(""), {})
                local sh = M.outbox_sh("/r-a", "a")
                assert(sh:find("'/r-a/.kitchen/tabs/a/teammates/outbox'", 1, true) and sh:find("last-result.txt", 1, true), sh)
                "#,
            )
            .exec()
            .unwrap();
        // The shell lists files oldest first and skips sent/ and the result file.
        let dir = std::env::temp_dir().join(format!("kt-teammates-outbox-{}", kitchen_core::util::new_id()));
        let outbox = dir.join(".kitchen/tabs/a/teammates/outbox");
        std::fs::create_dir_all(outbox.join("sent")).unwrap();
        std::fs::write(outbox.join("first.md"), "one").unwrap();
        std::fs::write(outbox.join("last-result.txt"), "sent 1").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options().write(true).open(outbox.join("first.md")).unwrap().set_modified(old).unwrap();
        std::fs::write(outbox.join("second file.md"), "two").unwrap();
        let lua = teammates_proto();
        let m: mlua::Table = lua.globals().get("M").unwrap();
        let sh: String = m.get::<mlua::Function>("outbox_sh").unwrap().call((dir.to_str().unwrap(), "a")).unwrap();
        let out = std::process::Command::new("sh").arg("-c").arg(&sh).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "<<file first.md>>\none\n<<file second file.md>>\ntwo\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// teammates: the bridge and the stub broker (`python3 -m unittest`), so
    /// `cargo test` runs the plugin's Python tests too. Skips without python3.
    #[test]
    fn teammates_python_tests() {
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            eprintln!("python3 not installed; skipping");
            return;
        }
        let tests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/teammates/tests");
        let out = std::process::Command::new("python3").args(["-m", "unittest", "discover", "-s"]).arg(&tests).output().unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "python tests failed:\n{log}");
    }

    /// A plugin whose kitchen.lsp server is `testdata/fake_lsp.py`, over a
    /// fresh worktree; None (the test skips) without python3.
    struct FakeLsp {
        host: Arc<PluginHost>,
        name: String,
        wt: PathBuf,
        log: PathBuf,
        _engine: Arc<Engine>,
    }

    impl FakeLsp {
        /// `spec`: extra `kitchen.lsp.define` fields; `env`: `K=V` words for the fake.
        fn start(spec: &str, env: &str, files: &[(&str, &str)]) -> Option<FakeLsp> {
            if std::process::Command::new("python3").arg("--version").output().is_err() {
                eprintln!("python3 not installed; skipping");
                return None;
            }
            let id = kitchen_core::util::new_id();
            let name = format!("fakelsp{id}");
            let root = std::env::temp_dir().join(format!("kt-fakelsp-{id}"));
            let (dir, wt, log) = (root.join("plugins").join(&name), root.join("wt"), root.join("fake.log"));
            std::fs::create_dir_all(&dir).unwrap();
            for (path, text) in files {
                let p = wt.join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text).unwrap();
            }
            std::fs::create_dir_all(&wt).unwrap();
            let fake = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/fake_lsp.py");
            std::fs::write(dir.join("plugin.toml"), format!("name = \"{name}\"\napi = {API_LEVEL}\nfiletypes = [\"py\"]\n")).unwrap();
            let init = format!(
                "local lsp = require(\"kitchen.lsp\")\nlocal server = lsp.define {{\n  name = \"fake\", filetypes = {{ \"py\" }}, language_id = \"python\",\n  root_markers = {{ \"root.marker\" }},\n  cmd = \"exec env FAKE_LOG={} {env} python3 {}\",\n  {spec}\n}}\nkitchen.command(\"restart\", function(ctx) lsp.restart(server, \"local\", ctx.root) end)\n",
                log.display(),
                fake.display()
            );
            std::fs::write(dir.join("init.lua"), init).unwrap();
            let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
            let host = host_with(&engine, vec![root.join("plugins")]);
            wait(&|| host.has_provider("definition", "py"));
            Some(FakeLsp { host, name, wt, log, _engine: engine })
        }

        fn key(&self, path: &str) -> FileKey {
            FileKey { host: "local".into(), worktree: self.wt.display().to_string(), path: path.into() }
        }

        /// Load `path` in the "viewer" and ask `kind` at (line, col); the answer arrives on the receiver.
        fn ask(&self, kind: &str, path: &str, line: usize) -> std::sync::mpsc::Receiver<ProviderReply> {
            let key = self.key(path);
            let text = std::fs::read_to_string(self.wt.join(path)).unwrap();
            self.host.file_loaded(key.clone(), Arc::from(text.as_str()), false);
            let (tx, rx) = std::sync::mpsc::channel();
            let file = serde_json::json!({ "host": key.host, "worktree": key.worktree, "path": key.path, "abs": key.abs() });
            let ctx = serde_json::json!({ "viewer": { "path": key.path, "file": file, "line": line, "col": 1 } });
            assert!(self.host.provide(kind, "py", ctx, move |r| {
                let _ = tx.send(r);
            }));
            rx
        }

        /// What the fake server received, in order.
        fn received(&self) -> Vec<serde_json::Value> {
            std::fs::read_to_string(&self.log).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
        }

        fn methods(&self) -> Vec<String> {
            self.received().iter().filter_map(|m| m["method"].as_str().map(String::from)).collect()
        }

        fn count_method(&self, method: &str) -> usize {
            self.methods().iter().filter(|m| *m == method).count()
        }

        fn plugin_log(&self) -> String {
            std::fs::read_to_string(PluginHost::log_path(&self.name)).unwrap_or_default()
        }

        /// Wait up to `secs` for `f`.
        fn wait_for(&self, secs: u64, f: &dyn Fn(&FakeLsp) -> bool) {
            let start = Instant::now();
            while !f(self) && start.elapsed() < Duration::from_secs(secs) {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(f(self), "timed out; plugin log:\n{}\nfake got: {:?}", self.plugin_log(), self.methods());
        }
    }

    /// A second gd replaces the first: the server is told to cancel it, and
    /// the first asker gets "can't tell".
    #[test]
    fn lsp_cancels_superseded_requests() {
        let Some(f) = FakeLsp::start("", "FAKE_DELAY_MS=3000", &[("root.marker", ""), ("a.py", "x = 1\ny = x\n")]) else { return };
        let first = f.ask("definition", "a.py", 1);
        f.wait_for(30, &|f| f.methods().iter().any(|m| m == "textDocument/definition"));
        let second = f.ask("definition", "a.py", 2);
        assert_eq!(first.recv_timeout(Duration::from_secs(10)).unwrap(), None);
        let got = second.recv_timeout(Duration::from_secs(20)).unwrap().expect("an answer");
        assert_eq!(got[0].line, 3);
        let msgs = f.received();
        let first_id = msgs.iter().find(|m| m["method"] == "textDocument/definition").unwrap()["id"].clone();
        assert!(msgs.iter().any(|m| m["method"] == "$/cancelRequest" && m["params"]["id"] == first_id), "{msgs:?}");
    }

    /// A request nobody waits for any more is cancelled by the sweep.
    #[test]
    fn lsp_cancels_requests_after_timeout() {
        let Some(f) = FakeLsp::start("request_timeout = 1,", "FAKE_DELAY_MS=60000", &[("root.marker", ""), ("a.py", "x = 1\n")]) else { return };
        let answer = f.ask("definition", "a.py", 1);
        assert_eq!(answer.recv_timeout(Duration::from_secs(25)).unwrap(), None);
        f.wait_for(5, &|f| f.methods().iter().any(|m| m == "$/cancelRequest"));
    }

    /// Unloading cancels what the server works on and tells it to exit
    /// before the process is killed.
    #[test]
    fn lsp_stop_event_cancels_and_exits() {
        let Some(f) = FakeLsp::start("", "FAKE_DELAY_MS=60000", &[("root.marker", ""), ("a.py", "x = 1\n")]) else { return };
        let answer = f.ask("definition", "a.py", 1);
        f.wait_for(30, &|f| f.methods().iter().any(|m| m == "textDocument/definition"));
        f.host.unload(&f.name);
        assert_eq!(answer.recv_timeout(Duration::from_secs(10)).unwrap(), None);
        f.wait_for(10, &|f| f.methods().ends_with(&["$/cancelRequest".to_string(), "exit".to_string()]));
    }

    /// A server over its memory cap is stopped, and the next query starts a new one.
    #[test]
    fn lsp_restarts_server_over_rss_cap() {
        let Some(f) = FakeLsp::start("max_rss_mb = 16,", "FAKE_ALLOC_MB=64", &[("root.marker", ""), ("a.py", "x = 1\n")]) else { return };
        assert!(f.ask("definition", "a.py", 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        f.wait_for(30, &|f| f.plugin_log().contains("(memory:"));
        assert!(f.ask("definition", "a.py", 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        assert_eq!(f.methods().iter().filter(|m| *m == "initialize").count(), 2);
    }

    /// An idle server is stopped, and its exit is logged with its code.
    #[test]
    fn lsp_stops_idle_servers_and_logs_the_exit() {
        let Some(f) = FakeLsp::start("idle_minutes = 0.05,", "", &[("root.marker", ""), ("a.py", "x = 1\n")]) else { return };
        assert!(f.ask("definition", "a.py", 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        f.wait_for(30, &|f| f.plugin_log().contains("(idle)"));
        f.wait_for(10, &|f| f.plugin_log().contains("fake exited (code 0)"));
    }

    /// A restart (a venv became ready, uv.lock changed) waits for the gd / gr
    /// being answered instead of cancelling it.
    #[test]
    fn lsp_restart_waits_for_pending_requests() {
        let Some(f) = FakeLsp::start("", "FAKE_DELAY_MS=3000", &[("root.marker", ""), ("a.py", "x = 1\n")]) else { return };
        let answer = f.ask("definition", "a.py", 1);
        f.wait_for(30, &|f| f.count_method("textDocument/definition") == 1);
        f.host.invoke(&format!("{}.restart", f.name), serde_json::json!({ "root": f.wt.display().to_string() }), false).unwrap();
        assert!(answer.recv_timeout(Duration::from_secs(10)).unwrap().is_some(), "answered, not cancelled");
        f.wait_for(20, &|f| f.count_method("initialize") == 2);
        assert!(!f.methods().iter().any(|m| m == "$/cancelRequest"));
    }

    /// One server too many on a host stops the least recently used.
    #[test]
    fn lsp_caps_servers_per_host() {
        let roots = ["one", "two", "three", "four"];
        let files: Vec<(String, &str)> = roots.iter().flat_map(|r| [(format!("{r}/root.marker"), ""), (format!("{r}/a.py"), "x = 1\n")]).collect();
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), *t)).collect();
        let Some(f) = FakeLsp::start("", "", &files) else { return };
        for r in roots {
            assert!(f.ask("definition", &format!("{r}/a.py"), 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        }
        f.wait_for(10, &|f| f.plugin_log().contains("more than 3 servers"));
    }

    impl FakeLsp {
        /// Make the worktree a git repo with everything committed.
        fn git_init(&self) {
            let ok = std::process::Command::new("sh")
                .arg("-c")
                .arg("git init -q && git add -A && git -c user.email=t@t -c user.name=t commit -qm init")
                .current_dir(&self.wt)
                .status()
                .unwrap()
                .success();
            assert!(ok);
        }

        fn count(&self, method: &str) -> usize {
            self.methods().iter().filter(|m| *m == method).count()
        }
    }

    /// Replays (after a reload) never start a server or open documents: the
    /// files may have changed on disk since the viewer read them.
    #[test]
    fn lsp_keeps_replays_stale() {
        let Some(f) = FakeLsp::start("", "", &[("root.marker", ""), ("a.py", "x = 1\n")]) else { return };
        assert!(f.ask("definition", "a.py", 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        f.host.reload(Some(&f.name)).unwrap();
        wait(&|| f.host.has_provider("definition", "py") && f.plugin_log().matches("] loaded").count() == 2);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(f.count("initialize"), 1, "a replay started a server: {:?}", f.methods());
    }

    #[test]
    fn open_files_keeps_the_newest() {
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = PluginHost::empty(&engine);
        let key = |i: usize| FileKey { host: "local".into(), worktree: "/w".into(), path: format!("f{i}.py") };
        for i in 0..MAX_OPEN_FILES + 6 {
            host.file_loaded(key(i), Arc::from("x = 1\n"), false);
        }
        let open = lock(&host.open_files);
        assert_eq!(open.len(), MAX_OPEN_FILES);
        assert!(!open.contains_key(&key(0)) && open.contains_key(&key(MAX_OPEN_FILES + 5)));
        assert!(open.values().all(|(ev, _)| !ev.replay));
    }

    /// More than 32 documents open: the oldest is closed.
    #[test]
    fn lsp_closes_docs_beyond_cap() {
        let files: Vec<(String, String)> = (0..34).map(|i| (format!("m{i:02}.py"), "x = 1\n".to_string())).collect();
        let mut all: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        all.push(("root.marker", ""));
        let Some(f) = FakeLsp::start("", "", &all) else { return };
        for (p, t) in &files {
            f.host.file_loaded(f.key(p), Arc::from(t.as_str()), false);
        }
        f.wait_for(30, &|f| f.count("textDocument/didOpen") == 34);
        f.wait_for(10, &|f| f.count("textDocument/didClose") == 2);
        let closed = f.received().into_iter().find(|m| m["method"] == "textDocument/didClose").unwrap();
        assert!(closed["params"]["textDocument"]["uri"].as_str().unwrap().ends_with("/m00.py"), "{closed}");
    }

    /// A file edited on disk outside the viewer reaches the server as a watched-file change.
    #[test]
    fn lsp_sends_watched_file_changes() {
        let Some(f) = FakeLsp::start("", "", &[("root.marker", ""), ("a.py", "x = 1\n"), ("b.py", "y = 2\n")]) else { return };
        f.git_init();
        assert!(f.ask("definition", "a.py", 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        f.wait_for(20, &|f| f.plugin_log().contains("watching"));
        std::fs::write(f.wt.join("b.py"), "y = 3\nz = 4\n").unwrap();
        f.wait_for(20, &|f| {
            f.received().iter().any(|m| m["method"] == "workspace/didChangeWatchedFiles" && m["params"]["changes"][0]["uri"].as_str().is_some_and(|u| u.ends_with("/b.py")))
        });
    }

    /// uv.lock changing means a new environment: the server restarts.
    #[test]
    fn lsp_restarts_on_lock_change() {
        let Some(f) = FakeLsp::start("", "", &[("root.marker", ""), ("a.py", "x = 1\n"), ("uv.lock", "v1\n")]) else { return };
        f.git_init();
        assert!(f.ask("definition", "a.py", 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        f.wait_for(20, &|f| f.plugin_log().contains("watching"));
        std::fs::write(f.wt.join("uv.lock"), "v2\n").unwrap();
        f.wait_for(20, &|f| f.count("initialize") == 2);
    }

    /// A worktree that isn't a git repo is not polled.
    #[test]
    fn lsp_skips_polling_outside_git() {
        let Some(f) = FakeLsp::start("", "", &[("root.marker", ""), ("a.py", "x = 1\n")]) else { return };
        assert!(f.ask("definition", "a.py", 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        std::thread::sleep(Duration::from_secs(12));
        assert!(!f.plugin_log().contains("watching"), "{}", f.plugin_log());
    }

    /// Marker tiers: a pyproject.toml with [tool.ty] up the tree beats the
    /// nearer one without it (ty's own project rule).
    #[test]
    fn lsp_root_tiers_pick_ty_project() {
        let spec = r#"root_markers = { { { file = "pyproject.toml", contains = "[tool.ty" } }, { "pyproject.toml" } },"#;
        let files = [("pyproject.toml", "[project]\nname = \"r\"\n\n[tool.ty.src]\nexclude = []\n"), ("sub/pyproject.toml", "[project]\nname = \"s\"\n"), ("sub/a.py", "x = 1\n")];
        let Some(f) = FakeLsp::start(spec, "", &files) else { return };
        assert!(f.ask("definition", "sub/a.py", 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        let init = f.received().into_iter().find(|m| m["method"] == "initialize").unwrap();
        assert!(init["params"]["rootUri"].as_str().unwrap().ends_with("/wt"), "{}", init["params"]["rootUri"]);
    }

    /// `prepare` gives a root its initializationOptions and configuration answers.
    #[test]
    fn lsp_prepare_settings_answer_configuration() {
        let spec = r#"prepare = function(ctx, done) done { settings = { fake = { root = ctx.root } }, init_options = { from = "prepare" } } end,"#;
        let Some(f) = FakeLsp::start(spec, "FAKE_CONFIG=fake", &[("root.marker", ""), ("a.py", "x = 1\n")]) else { return };
        assert!(f.ask("definition", "a.py", 1).recv_timeout(Duration::from_secs(30)).unwrap().is_some());
        let msgs = f.received();
        let init = msgs.iter().find(|m| m["method"] == "initialize").unwrap();
        assert_eq!(init["params"]["initializationOptions"]["from"], "prepare");
        f.wait_for(10, &|f| f.received().iter().any(|m| m["result"][0]["root"].as_str().is_some_and(|r| r.ends_with("/wt"))));
    }

    /// The python plugin, with `kitchen` and `kitchen.lsp` stubbed: `kitchen.run`
    /// answers each script with `RESULT(spec)`; runs, restarts and notices are recorded.
    fn python_plugin(result: &str) -> mlua::Lua {
        let lua = mlua::Lua::new();
        lua.load(
            r#"
RUNS, NOTICES, RESTARTS = {}, {}, {}
kitchen = {
  config = { server = "ty", build_venv = true },
  log = function() end,
  notify = function(msg) table.insert(NOTICES, msg) end,
  run = function(spec, cb) table.insert(RUNS, spec); cb(RESULT(spec)) end,
}
package.preload["kitchen.lsp"] = function()
  return {
    define = function(spec) SPEC = spec; return "server" end,
    restart = function(s, host, root) table.insert(RESTARTS, { s, host, root }) end,
  }
end
"#,
        )
        .exec()
        .unwrap();
        lua.load(result).exec().unwrap();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/python/init.lua");
        lua.load(std::fs::read_to_string(path).unwrap()).exec().unwrap();
        lua
    }

    const AGI_FACTS: &str = r#"
FACTS = "src ./src\nsrc pplx/python/apps/aster/src\nextra pplx/rust/libs/plugin-runtime/python\nlock abcdef123456\nrepo agi\nvenv /home/dev/agi/.venv\nhome /home/dev\n"
function RESULT(spec)
  if spec.sh:find("git ls%-files") then return { code = 0, stdout = FACTS, stderr = "" } end
  return { code = BUILD_CODE or 0, stdout = "", stderr = "boom" }
end
"#;

    /// ty is told about every import root (absolute, root first) and the
    /// nearest venv; a venv build starts in the root and restarts ty when done.
    #[test]
    fn python_plugin_prepare_builds_ty_settings() {
        let lua = python_plugin(AGI_FACTS);
        lua.load(
            r#"
local got
SPEC.prepare({ host = "box", root = "/home/dev/agi", worktree = "/home/dev/agi" }, function(r) got = r end)
local env = got.settings.ty.configuration.environment
local roots = table.concat(env.root, ",")
assert(roots == "/home/dev/agi,/home/dev/agi/src,/home/dev/agi/pplx/python/apps/aster/src,/home/dev/agi/pplx/rust/libs/plugin-runtime/python", roots)
assert(env.python == "/home/dev/agi/.venv", tostring(env.python))
assert(got.init_options.configuration.environment.python == env.python)
assert(SPEC.root_markers[1][2].contains == "[tool.ty")
local builds = 0
for _, r in ipairs(RUNS) do
  if r.sh:find("uv sync") then
    builds = builds + 1
    assert(r.cwd == "/home/dev/agi" and r.host == "box")
    assert(r.sh:find("ty%-venvs/agi%-abcdef123456", 1, false), r.sh)
  end
end
assert(builds == 1, builds)
assert(#RESTARTS == 1 and RESTARTS[1][2] == "box" and RESTARTS[1][3] == "/home/dev/agi")
-- Asked again (the restart): the same build isn't started twice.
SPEC.prepare({ host = "box", root = "/home/dev/agi", worktree = "/home/dev/agi" }, function() end)
local again = 0
for _, r in ipairs(RUNS) do if r.sh:find("uv sync") then again = again + 1 end end
assert(again == 1, again)
"#,
        )
        .exec()
        .unwrap();
    }

    /// A built venv is used as is; a build that another process runs (exit 3)
    /// stays quiet; a failed one says so once.
    #[test]
    fn python_plugin_venv_build_lifecycle() {
        let lua = python_plugin(&format!("{AGI_FACTS}\nFACTS = FACTS .. \"built /home/dev/.cache/kitchen/ty-venvs/agi-abcdef123456\\n\""));
        lua.load(
            r#"
local got
SPEC.prepare({ host = "box", root = "/r", worktree = "/r" }, function(r) got = r end)
assert(got.settings.ty.configuration.environment.python == "/home/dev/.cache/kitchen/ty-venvs/agi-abcdef123456")
for _, r in ipairs(RUNS) do assert(not r.sh:find("uv sync"), "no build when one is ready") end
"#,
        )
        .exec()
        .unwrap();
        let lua = python_plugin(&format!("{AGI_FACTS}\nBUILD_CODE = 3"));
        lua.load(r#"SPEC.prepare({ host = "box", root = "/r", worktree = "/r" }, function() end); assert(#NOTICES == 0 and #RESTARTS == 0)"#).exec().unwrap();
        let lua = python_plugin(&format!("{AGI_FACTS}\nBUILD_CODE = 1"));
        lua.load(
            r#"
SPEC.prepare({ host = "box", root = "/r", worktree = "/r" }, function() end)
SPEC.prepare({ host = "box", root = "/r", worktree = "/r" }, function() end)
assert(#NOTICES == 1 and NOTICES[1]:find("couldn't build"), NOTICES[1])
assert(#RESTARTS == 0)
"#,
        )
        .exec()
        .unwrap();
    }

    /// The bundled python plugin: ty (via uvx) answers gd / gr across files,
    /// including through a method call and into an installed package.
    #[test]
    fn python_lsp() {
        if std::process::Command::new("uvx").arg("--version").output().is_err() {
            eprintln!("uvx not installed; skipping");
            return;
        }
        let repo_plugins = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![repo_plugins]);
        wait(&|| host.has_provider("references", "py"));
        let wt = std::env::temp_dir().join(format!("kt-pylsp-{}", kitchen_core::util::new_id()));
        std::fs::create_dir_all(wt.join("proj/pkg")).unwrap();
        std::fs::write(wt.join("proj/pyproject.toml"), "[project]\nname = \"pkg\"\nversion = \"0\"\n").unwrap();
        std::fs::write(wt.join("proj/pkg/__init__.py"), "").unwrap();
        let a = "class Store:\n    def load(self, key: str) -> str:\n        return key\n\n\ndef make() -> Store:\n    return Store()\n";
        let b = "from pkg.a import make\nimport json\n\n\ndef run() -> str:\n\ts = make()\n\tjson.dumps(1)\n\treturn s.load(\"é\") + s.load(\"x\")\n";
        std::fs::write(wt.join("proj/pkg/a.py"), a).unwrap();
        std::fs::write(wt.join("proj/pkg/b.py"), b).unwrap();
        let wts = wt.display().to_string();
        let key = FileKey { host: "local".into(), worktree: wts.clone(), path: "proj/pkg/b.py".into() };
        host.file_loaded(key.clone(), Arc::from(b), false);

        // `s.load` after a tab and a non-ASCII string: raw columns, a method, another file.
        let defs = ask(&host, "definition", &key, 8, 26).expect("an answer");
        assert_eq!(defs, vec![Location { path: "proj/pkg/a.py".into(), line: 2, col: 9, text: None }], "{defs:?}");
        let defs = ask(&host, "definition", &key, 6, 6).expect("an answer");
        assert_eq!((defs[0].path.as_str(), defs[0].line), ("proj/pkg/a.py", 6));
        // Into the standard library: an absolute path outside the worktree.
        let defs = ask(&host, "definition", &key, 7, 8).expect("an answer");
        assert!(defs[0].path.starts_with('/') && defs[0].path.contains("json"), "{defs:?}");
        let refs = ask(&host, "references", &key, 8, 12).expect("an answer");
        let mut got: Vec<(String, usize, usize)> = refs.iter().map(|l| (l.path.clone(), l.line, l.col)).collect();
        got.sort();
        assert_eq!(got, vec![("proj/pkg/a.py".into(), 2, 9), ("proj/pkg/b.py".into(), 8, 11), ("proj/pkg/b.py".into(), 8, 25)], "{refs:?}");
        // Nothing to find: None, so the viewer falls back to its text search.
        assert_eq!(ask(&host, "definition", &key, 3, 1), None);
        let _ = std::fs::remove_dir_all(&wt);
    }

    /// ty finds a sub-project's src/ package from code elsewhere in the repo:
    /// the plugin's import roots (agi: root code importing aster.*).
    #[test]
    fn python_lsp_finds_subproject_src() {
        if std::process::Command::new("uvx").arg("--version").output().is_err() {
            eprintln!("uvx not installed; skipping");
            return;
        }
        let repo_plugins = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![repo_plugins]);
        wait(&|| host.has_provider("references", "py"));
        let wt = std::env::temp_dir().join(format!("kt-pysub-{}", kitchen_core::util::new_id()));
        let files = [
            ("pyproject.toml", "[project]\nname = \"r\"\nversion = \"0\"\n\n[tool.ty.src]\nexclude = []\n"),
            ("svc/pyproject.toml", "[project]\nname = \"svc\"\nversion = \"0\"\n"),
            ("svc/src/svcpkg/__init__.py", "VALUE = 1\n"),
            ("app/main.py", "from svcpkg import VALUE\n\nprint(VALUE)\n"),
        ];
        for (p, t) in files {
            std::fs::create_dir_all(wt.join(p).parent().unwrap()).unwrap();
            std::fs::write(wt.join(p), t).unwrap();
        }
        assert!(std::process::Command::new("sh").arg("-c").arg("git init -q && git add -A").current_dir(&wt).status().unwrap().success());
        let key = FileKey { host: "local".into(), worktree: wt.display().to_string(), path: "app/main.py".into() };
        host.file_loaded(key.clone(), Arc::from(files[3].1), false);
        let defs = ask(&host, "definition", &key, 3, 7).expect("an answer");
        assert_eq!((defs[0].path.as_str(), defs[0].line), ("svc/src/svcpkg/__init__.py", 1), "{defs:?}");
        let _ = std::fs::remove_dir_all(&wt);
    }

    /// gd / gr through ty over ssh on a real devbox (KT_VIEWER_HOST / KT_VIEWER_WT,
    /// a checkout of agi): aster's rollout runner. Starts a venv build in the
    /// devbox's ~/.cache/kitchen/ty-venvs when none is ready.
    #[test]
    #[ignore]
    fn devbox_python_lsp() {
        let (h, wt) = (std::env::var("KT_VIEWER_HOST").unwrap(), std::env::var("KT_VIEWER_WT").unwrap());
        let repo_plugins = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let engine = Engine::new(egui::Context::default(), kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![repo_plugins]);
        wait(&|| host.has_provider("references", "py"));
        let key = FileKey { host: h.clone(), worktree: wt, path: "pplx/python/apps/aster/src/aster/worker/rollout_runner.py".into() };
        let text = kitchen_core::host::Host::parse(&h).read_file(&key.abs()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let find = |pat: &str| lines.iter().position(|l| l.contains(pat)).map(|i| (i + 1, lines[i].find(pat).unwrap() + 1)).unwrap();
        host.file_loaded(key.clone(), Arc::from(text.as_str()), false);
        let start = Instant::now();
        let (l, c) = find("_dataset_loader.load_task(");
        let defs = ask(&host, "definition", &key, l, c + "_dataset_loader.".len());
        eprintln!("load_task -> {defs:?} in {:?}", start.elapsed());
        assert!(defs.unwrap()[0].path.ends_with("dataset_loader.py"));
        let (l, c) = find("builder_for(");
        let start = Instant::now();
        let refs = ask(&host, "references", &key, l, c).unwrap();
        eprintln!("{} references to builder_for in {:?}", refs.len(), start.elapsed());
        assert!(refs.len() > 5, "{refs:?}");
        let (l, c) = find("from kubernetes import client");
        let defs = ask(&host, "definition", &key, l, c + "from kubernetes import ".len()).unwrap();
        eprintln!("kubernetes client -> {defs:?}");
        assert!(defs[0].path.contains("site-packages/kubernetes"), "{defs:?}");
    }

    /// A plugin end to end: commands, keymaps, diagnostics from a file
    /// event (via a job), reload replay, and budget/crash isolation.
    #[test]
    fn plugin_lifecycle() {
        let root = std::env::temp_dir().join(format!("kt-plugins-{}", kitchen_core::util::new_id()));
        let dir = root.join("demo");
        std::fs::create_dir_all(dir.join("lua/demo")).unwrap();
        std::fs::write(dir.join("plugin.toml"), "name = \"demo\"\nfiletypes = [\"py\"]\n[config]\nword = \"TODO\"\n").unwrap();
        std::fs::write(dir.join("lua/demo/util.lua"), "return { upper = function(s) return s:upper() end }\n").unwrap();
        std::fs::write(
            dir.join("init.lua"),
            r#"
local util = require("demo.util")
kitchen.command("hello", function(ctx) kitchen.notify(util.upper("hi " .. (ctx.who or "?"))) end, { desc = "say hi" })
kitchen.keymap("cmd+shift+y", "demo.hello", { when = "viewer" })
kitchen.keymap("viewer", "<leader>h", "demo.hello")
local ok, err = pcall(kitchen.keymap, "cmd+w", "demo.hello")
assert(not ok and tostring(err):find("built%-in"), "built-in chords are refused: " .. tostring(err))
kitchen.command("spin", function() while true do end end)
kitchen.on("file_opened", function(ev)
  local text = ev.text()
  local items = {}
  local n = 0
  for line in (text .. "\n"):gmatch("(.-)\n") do
    n = n + 1
    local c = line:find(kitchen.config.word, 1, true)
    if c then table.insert(items, { line = n, col = c, end_col = c + 4, severity = "warning", message = "todo here" }) end
  end
  kitchen.run({ cmd = { "echo", "ran" } }, function(res)
    assert(res.stdout == "ran\n", res.stdout)
    kitchen.diagnostics.set(ev.file, items, { version = ev.version })
  end)
end)
"#,
        )
        .unwrap();
        let ctx = egui::Context::default();
        let engine = Engine::new(ctx, kitchen_core::db::Db::open_in_memory().unwrap()).unwrap();
        let host = host_with(&engine, vec![root.clone()]);
        wait(&|| host.registry().viewer_maps.len() == 1);
        let reg = host.registry();
        assert_eq!(reg.commands.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["demo.hello", "demo.spin"]);
        assert_eq!(reg.chords.len(), 1);
        assert_eq!(reg.viewer_maps[0].keys, "h");

        let key = FileKey { host: "local".into(), worktree: "/w".into(), path: "a.py".into() };
        host.file_loaded(key.clone(), Arc::from("x = 1\n# TODO: fix\n"), false);
        host.file_loaded(FileKey { path: "b.rs".into(), ..key.clone() }, Arc::from("// TODO"), false);
        wait(&|| host.decor.get(&key).is_some());
        let d = host.decor.get(&key).unwrap();
        let v = content_hash("x = 1\n# TODO: fix\n");
        let diags = d.diagnostics(&v);
        assert_eq!(diags.len(), 1);
        assert_eq!((diags[0].1.line, diags[0].1.col), (2, 3));
        assert!(host.decor.get(&FileKey { path: "b.rs".into(), ..key.clone() }).is_none(), "filetypes filter");

        // A runaway command hits the instruction budget; the plugin survives.
        host.invoke("demo.spin", serde_json::json!({}), false).unwrap();
        host.invoke("demo.hello", serde_json::json!({"who": "w"}), false).unwrap();
        wait(&|| engine.state().toasts.iter().any(|t| t.text.contains("HI W")));
        assert!(engine.state().toasts.iter().any(|t| t.text.contains("budget")));
        assert!(host.invoke("demo.hello", serde_json::json!({}), true).is_err(), "not remote-callable");

        // Reload: registrations and decorations are rebuilt from scratch.
        host.reload(Some("demo")).unwrap();
        wait(&|| host.decor.get(&key).is_some() && host.registry().commands.len() == 2);
        assert_eq!(host.list()[0].status, Status::Running);
        let _ = std::fs::remove_dir_all(&root);
    }
}
