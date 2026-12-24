//! User-tunable settings: the defaults below, under `~/.kitchen/settings.toml`
//! (read at startup; the ⌘⇧P harness command rewrites `default_harness`;
//! see docs/harnesses.md).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Prefix for branches created by new tabs.
    pub branch_prefix: String,
    /// Pre-create two worktrees, tune Git and compact small partial-clone packs.
    pub large_repo_optimizations: bool,
    /// Harness new tabs start (`harnesses/<name>`; the planning prompt is
    /// appended), unless `--harness` says otherwise.
    pub default_harness: String,
    /// Optional harness skill to prepend to --task. Empty uses the built-in prompt.
    pub planning_skill: String,
    /// Per-harness settings (`[harnesses.<name>]`).
    pub harnesses: HashMap<String, HarnessSettings>,
    /// Local dotfiles checkout; skills are symlinked from here.
    pub dotfiles_local: String,
    pub dotfiles_remote_url: String,
    /// Where devboxes keep the dotfiles checkout.
    pub dotfiles_remote_dir: String,
    /// Allow Slack thread reads on the Mac and devboxes with open workspaces.
    pub slack_read_enabled: bool,
    /// Enable self-DMs only when Claude Code's Slack member ID matches this pin.
    pub slack_self_user_id: Option<String>,
    /// Model used for outline summaries (`claude -p --model <this>`); empty keeps outlines local.
    pub summary_model: String,
    pub font_size: f32,
    /// Folders the viewer opens at when a tab has no changes (first that exists).
    pub viewer_default_dirs: Vec<String>,
    /// Viewer / plan gutters count lines from the cursor (vim `relativenumber`).
    pub relative_line_numbers: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessSettings {
    /// ⌘⇧A model when the tab has no agent session (default: the harness's own).
    pub ask_model: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            branch_prefix: String::new(),
            large_repo_optimizations: false,
            default_harness: "auto".into(),
            planning_skill: String::new(),
            harnesses: HashMap::new(),
            dotfiles_local: String::new(),
            dotfiles_remote_url: String::new(),
            dotfiles_remote_dir: "~/.dotfiles".into(),
            slack_read_enabled: false,
            slack_self_user_id: None,
            summary_model: String::new(),
            font_size: 13.0,
            viewer_default_dirs: Vec::new(),
            relative_line_numbers: true,
        }
    }
}

impl Settings {
    /// `state_dir()/settings.toml`.
    pub fn path() -> PathBuf {
        kitchen_proto::state_dir().join("settings.toml")
    }

    /// Reads `path` over the defaults. Returns the settings and the warnings to show.
    pub fn load(path: &Path) -> (Settings, Vec<String>) {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Settings::default(), Vec::new()),
            Err(e) => return (Settings::default(), vec![format!("{}: {e}", path.display())]),
        };
        let mut settings = match toml::from_str::<Settings>(&text) {
            Ok(s) => s,
            Err(e) => return (Settings::default(), vec![format!("{}: {e}", path.display())]),
        };
        if let Ok(path) = kitchen_core::host::Host::Local.expand_home(&settings.dotfiles_local) {
            settings.dotfiles_local = path;
        }
        let mut warnings = Vec::new();
        if settings.default_harness != "auto" && let Err(e) = kitchen_harness::get_or_err(&settings.default_harness) {
            warnings.push(format!("{}: default_harness: {e}; using auto", path.display()));
            settings.default_harness = Settings::default().default_harness;
        }
        (settings, warnings)
    }

    /// Set `default_harness` in the settings file at `path`, keeping its other
    /// keys and comments; creates the file if there is none.
    pub fn write_default_harness(path: &Path, name: &str) -> anyhow::Result<()> {
        use anyhow::Context;
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("{} is not valid TOML", path.display()))?;
        doc["default_harness"] = toml_edit::value(name);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, doc.to_string())?;
        std::fs::rename(&tmp, path).with_context(|| format!("write {}", path.display()))
    }

    /// Who answers ⌘⇧A questions.
    pub fn ask(&self) -> kitchen_core::ask::AskSettings {
        let models = kitchen_harness::all()
            .iter()
            .map(|h| {
                let set = self.harnesses.get(h.name).and_then(|s| s.ask_model.clone());
                (h.name.to_string(), set.unwrap_or_else(|| h.manifest.ask_model.clone()))
            })
            .collect();
        kitchen_core::ask::AskSettings { default_harness: self.default_harness.clone(), models }
    }

    pub fn bootstrap_options(&self) -> kitchen_core::bootstrap::Options {
        kitchen_core::bootstrap::Options {
            dotfiles_local: self.dotfiles_local.clone(),
            dotfiles_remote_url: self.dotfiles_remote_url.clone(),
            dotfiles_remote_dir: self.dotfiles_remote_dir.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: Option<&str>) -> (Settings, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        if let Some(t) = text {
            std::fs::write(&path, t).unwrap();
        }
        Settings::load(&path)
    }

    #[test]
    fn no_file_keeps_the_defaults() {
        let (s, w) = load(None);
        assert!(w.is_empty());
        assert_eq!((s.default_harness.as_str(), s.font_size), ("auto", 13.0));
        assert!(s.dotfiles_local.is_empty() && s.dotfiles_remote_url.is_empty() && !s.large_repo_optimizations);
        assert!(s.branch_prefix.is_empty() && s.planning_skill.is_empty() && s.summary_model.is_empty() && s.viewer_default_dirs.is_empty());
        assert_eq!(s.ask().models["claude"], "sonnet");
    }

    #[test]
    fn the_file_overrides_the_defaults() {
        let (s, w) = load(Some("font_size = 15.0\nbranch_prefix = \"wy/\"\n\n[harnesses.claude]\nask_model = \"opus\"\n"));
        assert!(w.is_empty(), "{w:?}");
        assert_eq!((s.font_size, s.branch_prefix.as_str(), s.default_harness.as_str()), (15.0, "wy/", "auto"));
        assert_eq!(s.ask().models["claude"], "opus");
    }

    #[test]
    fn a_bad_file_warns_and_keeps_the_defaults() {
        let (s, w) = load(Some("font_size = \"big\"\n"));
        assert_eq!(s.font_size, 13.0);
        assert!(w[0].contains("font_size"), "{w:?}");
        let (_, w) = load(Some("no_such_key = 1\n"));
        assert!(w[0].contains("no_such_key"), "{w:?}");
    }

    #[test]
    fn writing_the_default_harness_keeps_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        Settings::write_default_harness(&path, "opencode").unwrap();
        assert_eq!(Settings::load(&path).0.default_harness, "opencode", "a missing file is created");
        std::fs::write(&path, "# mine\nfont_size = 15.0 # big\ndefault_harness = \"opencode\"\n\n[harnesses.claude]\nask_model = \"opus\"\n").unwrap();
        Settings::write_default_harness(&path, "claude").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine\nfont_size = 15.0 # big\n") && text.contains("ask_model = \"opus\""), "{text}");
        let (s, w) = Settings::load(&path);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!((s.default_harness.as_str(), s.font_size), ("claude", 15.0));
    }

    #[test]
    fn an_unknown_default_harness_falls_back_to_auto() {
        let (s, w) = load(Some("default_harness = \"nope\"\n"));
        assert_eq!(s.default_harness, "auto");
        assert!(w[0].contains("no harness nope"), "{w:?}");
    }
}
