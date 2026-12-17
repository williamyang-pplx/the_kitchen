//! Tab agents ("harnesses"). Each is a folder `harnesses/<name>/` in the repo,
//! embedded at build time: `harness.toml` (the [`Manifest`]), `start.sh`,
//! optionally `session.sh` and `ask.sh`, and any files they use. The app
//! reads the manifests; kitchenctl writes the folder to the tab's host and
//! runs the scripts (`kitchenctl harness …`). See docs/harnesses.md.

pub mod claude;
pub mod opencode;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

include!(concat!(env!("OUT_DIR"), "/harnesses.rs"));

/// Put before the first ⌘⇧A question asked in a fork of the tab agent's session.
pub const SIDE_QUESTION: &str = "[A side question from William, asked in a fork of this session from \
    the kitchen's viewer. Only your replies reach him, shown under the lines he asks about; \
    your session will not see them. He may ask follow-ups here. Answer the question, then stop: \
    do not go on with your task, and do not change any files.]\n\n";

/// A harness's `harness.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Its name for people: "Claude Code".
    pub label: String,
    /// The program it needs on a host (bootstrap warns when it is missing).
    pub binary: String,
    /// What a message starts with to run a skill: "/" for `/low-level-plan`.
    pub skill_prefix: String,
    /// ⌘⇧A model when the tab has no agent session.
    pub ask_model: String,
    /// A pane quiet for a while means the agent stopped (its TUI redraws while it works).
    #[serde(default)]
    pub quiet_idle: bool,
}

/// One embedded harness; [`all`] keeps them for the life of the process.
pub struct Harness {
    pub name: &'static str,
    pub manifest: Manifest,
    files: &'static [(&'static str, &'static [u8])],
}

impl Harness {
    /// Whether it answers ⌘⇧A questions (it ships session.sh and ask.sh).
    pub fn can_ask(&self) -> bool {
        ["session.sh", "ask.sh"].iter().all(|f| self.files.iter().any(|(p, _)| p == f))
    }

    /// The first words of a message that runs `skill`: "/low-level-plan ".
    pub fn invoke_skill(&self, skill: &str) -> String {
        format!("{}{skill} ", self.manifest.skill_prefix)
    }

    /// Write the folder to `root/<name>/`, scripts executable, and return it.
    /// Every file goes to a temp name, then is renamed over the old one, so a
    /// script still running from an older copy never reads a torn file.
    pub fn materialize(&self, root: &Path) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let dir = root.join(self.name);
        for (rel, bytes) in self.files {
            let path = dir.join(rel);
            let parent = path.parent().expect("a file in a folder");
            std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
            let tmp = parent.join(format!(".{}.tmp-{}", path.file_name().unwrap().to_string_lossy(), std::process::id()));
            std::fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
            if rel.ends_with(".sh") {
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
            }
            std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))?;
        }
        Ok(dir)
    }
}

/// Every embedded harness, by name. Manifests are parsed once; a bad one
/// panics (it is a build-time file, and the tests parse them all).
pub fn all() -> &'static [Harness] {
    static ALL: OnceLock<Vec<Harness>> = OnceLock::new();
    ALL.get_or_init(|| {
        EMBEDDED
            .iter()
            .map(|&(name, files)| {
                let toml = files.iter().find(|(p, _)| *p == "harness.toml").expect("build.rs checks").1;
                let manifest = toml::from_str(std::str::from_utf8(toml).expect("utf-8"))
                    .unwrap_or_else(|e| panic!("harnesses/{name}/harness.toml: {e}"));
                Harness { name, manifest, files }
            })
            .collect()
    })
}

pub fn get(name: &str) -> Option<&'static Harness> {
    all().iter().find(|h| h.name == name)
}

/// [`get`], or an error that lists the harnesses there are.
pub fn get_or_err(name: &str) -> Result<&'static Harness> {
    get(name).ok_or_else(|| {
        let names: Vec<&str> = all().iter().map(|h| h.name).collect();
        anyhow!("no harness {name} (there are: {})", names.join(", "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_harness_has_a_manifest_and_a_start_script() {
        assert!(get("claude").is_some());
        for h in all() {
            assert!(h.files.iter().any(|(p, _)| *p == "start.sh"), "{} has no start.sh", h.name);
            assert!(!h.manifest.label.is_empty() && !h.manifest.binary.is_empty(), "{}", h.name);
        }
        assert!(get("claude").unwrap().can_ask());
        assert_eq!(get("claude").unwrap().invoke_skill("low-level-plan"), "/low-level-plan ");
        assert!(get_or_err("nope").err().unwrap().to_string().contains("there are: claude, opencode"));
        assert!(get("opencode").unwrap().can_ask() && get("opencode").unwrap().manifest.ask_model.is_empty());
    }

    #[test]
    fn materialize_overwrites_and_marks_scripts_executable() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let h = get("claude").unwrap();
        let dir = h.materialize(root.path()).unwrap();
        std::fs::write(dir.join("start.sh"), "changed").unwrap();
        assert_eq!(h.materialize(root.path()).unwrap(), dir);
        assert_eq!(std::fs::read(dir.join("start.sh")).unwrap(), h.files.iter().find(|(p, _)| *p == "start.sh").unwrap().1);
        assert_eq!(std::fs::metadata(dir.join("start.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.contains(".tmp-")).collect();
        assert!(left.is_empty(), "{left:?}");
    }
}
