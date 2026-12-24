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
    /// Extensions it answers for.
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
    JobDone { callback: u64, result: jobs::JobResult },
    /// The answer to a `kitchen.pick`: the chosen item (0-based), None on Esc.
    Picked { callback: u64, choice: Option<usize> },
    /// Answer a viewer query; the plugin replies via [`PluginHost::reply`].
    Provide { kind: String, request: u64, ctx: serde_json::Value },
    /// An [`EMITTED`] event for its `kitchen.on` handlers.
    Event { name: String, value: serde_json::Value },
    ProcOut { proc: u64, stream: procs::Stream, data: Vec<u8> },
    ProcExit { proc: u64, code: i32 },
    /// Run timer `name` (a `kitchen.every` fn); report back with [`PluginHost::timer_done`].
    Timer { name: String, run: u64 },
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
            self.send_file(Some(name), &replay);
        }
    }

    /// Hand `f` to the running plugins (all, or just `only`) that want its filetype.
    fn send_file(&self, only: Option<&str>, f: &Arc<FileEvent>) {
        for s in lock(&self.slots).iter().filter(|s| only.is_none_or(|n| s.name == n)) {
            if let (Some(tx), Some(m)) = (&s.tx, &s.manifest)
                && m.wants(&f.filetype)
            {
                let _ = tx.send(ToPlugin::File(f.clone()));
            }
        }
    }

    /// The channel of `plugin`'s running load (only if it is load `generation`, when given).
    fn tx_of(&self, plugin: &str, generation: Option<u64>) -> Option<Sender<ToPlugin>> {
        lock(&self.slots).iter().find(|s| s.name == plugin && generation.is_none_or(|g| s.generation == g)).and_then(|s| s.tx.clone())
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
        self.send_file(None, &ev);
    }

    /// Run a plugin command. `remote`: the request came from a devbox.
    pub fn invoke(&self, command: &str, ctx: serde_json::Value, remote: bool) -> Result<()> {
        let reg = self.registry();
        let entry = reg.commands.iter().find(|c| c.name == command).ok_or_else(|| anyhow!("no plugin command {command:?}"))?;
        if remote && !entry.remote {
            bail!("{command} can't be run from a devbox (the plugin didn't mark it remote = true)");
        }
        let tx = self.tx_of(&entry.plugin, None).ok_or_else(|| anyhow!("plugin {} is not running", entry.plugin))?;
        tx.send(ToPlugin::Invoke { command: command.to_string(), ctx }).map_err(|_| anyhow!("plugin {} stopped", entry.plugin))
    }

    /// Is there a `kind` provider for files of `filetype`?
    pub fn has_provider(&self, kind: &str, filetype: &str) -> bool {
        self.provider_for(kind, filetype).is_some()
    }

    fn provider_for(&self, kind: &str, filetype: &str) -> Option<ProviderEntry> {
        self.registry().providers.iter().find(|p| p.kind == kind && p.filetypes.iter().any(|f| f == filetype)).cloned()
    }

    /// Ask the `kind` provider for `filetype`. Returns false (and never
    /// calls `reply`) when there is none; otherwise `reply` is called
    /// exactly once — with `None` if the plugin fails, reloads or declines.
    pub fn provide(&self, kind: &str, filetype: &str, ctx: serde_json::Value, reply: impl FnOnce(ProviderReply) + Send + 'static) -> bool {
        let Some(p) = self.provider_for(kind, filetype) else { return false };
        let Some(tx) = self.tx_of(&p.plugin, None) else { return false };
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
        self.tx_of(&pick.plugin, Some(pick.generation)).is_some_and(|tx| tx.send(ToPlugin::Picked { callback: pick.callback, choice }).is_ok())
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

    pub fn listens(&self, event: &str) -> bool {
        self.registry().listeners.iter().any(|(e, _)| e == event)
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
        let sent = self.tx_of(&fire.plugin, Some(fire.generation)).is_some_and(|tx| tx.send(ToPlugin::Timer { name: fire.name.clone(), run: fire.run }).is_ok());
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
mod tests;
