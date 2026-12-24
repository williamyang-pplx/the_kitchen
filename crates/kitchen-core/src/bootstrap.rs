//! Host setup when a workspace opens. Tool discovery and remote CLI installation
//! work without provisioning. A configured checkout also refreshes personal tools.
//!
//! Skills are always symlinks into the dotfiles checkout, one per skill,
//! mirroring the dotfiles `install.sh` layout (`skills/<category>/<skill>`).
//! Existing non-symlink entries are never touched — they are reported.

use anyhow::{Context, Result};

use crate::host::Host;
use crate::util::shell_quote;

#[derive(Debug, Clone)]
pub struct Options {
    pub dotfiles_local: String,
    pub dotfiles_remote_url: String,
    pub dotfiles_remote_dir: String,
}

#[derive(Debug, Clone, Default)]
pub struct Tools {
    pub harnesses: Vec<String>,
    pub tmux: bool,
    pub git: bool,
}

fn provision(host: &Host, opts: &Options, warnings: &mut Vec<String>) -> Result<()> {
    let dir = match host {
        Host::Local if opts.dotfiles_local.trim().is_empty() => return Ok(()),
        Host::Local => opts.dotfiles_local.clone(),
        Host::Ssh(_) if opts.dotfiles_remote_url.trim().is_empty() => return Ok(()),
        Host::Ssh(_) => {
            let dir = host.expand_home(&opts.dotfiles_remote_dir)?;
            anyhow::ensure!(!dir.trim().is_empty(), "missing dotfiles_remote_dir");
            sync_dotfiles(host, &dir, &opts.dotfiles_remote_url, warnings)?;
            dir
        }
    };
    anyhow::ensure!(host.is_dir(&dir), "no dotfiles checkout at {dir}");
    let instructions = format!("{dir}/kitchen/instructions.md");
    if host.exists(&instructions) {
        let dest = if host.is_local() {
            shell_quote(&kitchen_proto::state_dir().join("instructions.md").display().to_string())
        } else {
            "\"$HOME/.kitchen/instructions.md\"".to_string()
        };
        host.sh_ok(&format!("if [ ! -e {dest} ] && [ ! -L {dest} ]; then ln -s {} {dest}; fi", shell_quote(&instructions)), None)?;
    }
    link_skills(host, &dir, warnings)?;
    if host.exists(&format!("{dir}/bazelrc")) {
        import_bazelrc(host, &dir, warnings)?;
    }
    Ok(())
}

/// Provisioning is optional; a failed checkout must not disable the relay.
pub fn bootstrap_host(host: &Host, opts: &Options) -> Result<(Tools, Vec<String>)> {
    let mut warnings = Vec::new();
    if host.is_local() {
        use std::os::unix::fs::PermissionsExt;
        let dir = kitchen_proto::state_dir();
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    } else {
        host.sh_ok("mkdir -p \"$HOME/.kitchen\" && chmod 700 \"$HOME/.kitchen\"", None)?;
    }
    if let Err(e) = provision(host, opts, &mut warnings) {
        warnings.push(format!("optional dotfiles setup: {e}"));
    }
    let tools = probe_tools(host)?;
    if !tools.git || !tools.tmux {
        warnings.push(format!("Install {} on {} to open tabs", if tools.git { "tmux" } else { "Git" }, host.label()));
    }
    if host.is_local() {
        // An isolated test kitchen (KITCHEN_STATE_DIR) must not repoint the real install.
        if std::env::var_os("KITCHEN_STATE_DIR").is_none() {
            if let Err(e) = link_local_cli(&mut warnings) {
                warnings.push(format!("kitchenctl not linked: {e:#}"));
            }
        }
    } else {
        install_cli(host).context("install remote kitchenctl; retry with workspace bootstrap")?;
    }
    Ok((tools, warnings))
}

/// Point `~/.local/bin/kitchenctl` at the kitchenctl built next to the app.
/// Never replaces a real file, only a missing entry or an existing symlink.
fn link_local_cli(warnings: &mut Vec<String>) -> Result<()> {
    let Some(cli) = local_cli() else {
        return Ok(()); // not built alongside the app (e.g. a bare `cargo run`)
    };
    let home = std::env::var("HOME").context("HOME unset")?;
    let dest = std::path::Path::new(&home).join(".local/bin/kitchenctl");
    match std::fs::symlink_metadata(&dest) {
        Ok(m) if m.file_type().is_symlink() => {
            if std::fs::read_link(&dest)? == cli {
                return Ok(());
            }
            std::fs::remove_file(&dest)?;
        }
        Ok(_) => {
            warnings.push(format!("{} is not a symlink; left alone", dest.display()));
            return Ok(());
        }
        Err(_) => std::fs::create_dir_all(dest.parent().expect("has parent"))?,
    }
    std::os::unix::fs::symlink(&cli, &dest)?;
    Ok(())
}

/// `git pull` the dotfiles checkout, cloning it first when missing.
pub fn sync_dotfiles(host: &Host, dir: &str, url: &str, warnings: &mut Vec<String>) -> Result<()> {
    let d = shell_quote(dir);
    let script = format!(
        "if [ -d {d}/.git ]; then git -C {d} pull --ff-only --quiet 2>&1 || echo 'WARN dotfiles pull failed (local changes?)'; \
         else git clone --quiet {u} {d} 2>&1; fi",
        u = shell_quote(url)
    );
    let out = host.sh_ok(&script, None).context("sync dotfiles")?;
    collect_warnings(&out, warnings);
    Ok(())
}

/// Symlink `<dotfiles>/skills/*/*` into `~/.claude/skills`, `~/.codex/skills`,
/// and `~/.config/opencode/skills`, and refresh generated OpenCode slash
/// command wrappers when `scripts/sync_opencode_commands.py` is present.
pub fn link_skills(host: &Host, dotfiles: &str, warnings: &mut Vec<String>) -> Result<()> {
    let script = format!(
        r#"set -u
DOT={dot}
for root in "$HOME/.claude/skills" "$HOME/.codex/skills" "$HOME/.config/opencode/skills"; do
  [ -d "$DOT/skills" ] || break
  mkdir -p "$root"
  for src in "$DOT"/skills/*/*/; do
    src="${{src%/}}"
    [ -f "$src/SKILL.md" ] || continue
    dest="$root/$(basename "$src")"
    if [ -L "$dest" ]; then
      [ "$(readlink "$dest")" = "$src" ] || ln -sfn "$src" "$dest"
    elif [ -e "$dest" ]; then
      echo "WARN $dest is not a symlink; left alone"
      continue
    else
      ln -s "$src" "$dest"
    fi
  done
done
if [ -f "$DOT/scripts/sync_opencode_commands.py" ] && command -v python3 >/dev/null 2>&1; then
  python3 "$DOT/scripts/sync_opencode_commands.py" "$DOT" || echo "WARN failed to sync OpenCode commands"
fi
if [ -d "$DOT/opencode/plugins" ]; then
  mkdir -p "$HOME/.config/opencode/plugins"
  for src in "$DOT"/opencode/plugins/*; do
    [ -e "$src" ] || continue
    dest="$HOME/.config/opencode/plugins/$(basename "$src")"
    if [ -L "$dest" ]; then
      [ "$(readlink "$dest")" = "$src" ] || ln -sfn "$src" "$dest"
    elif [ -e "$dest" ]; then
      echo "WARN $dest is not a symlink; left alone"
      continue
    else
      ln -s "$src" "$dest"
    fi
  done
fi
true"#,
        dot = shell_quote(dotfiles)
    );
    let out = host.sh_ok(&script, None).context("link skills")?;
    collect_warnings(&out, warnings);
    Ok(())
}

/// Make `~/.bazelrc` `try-import` the dotfiles `bazelrc` (the shared remote
/// cache), as the dotfiles `install.sh` does, so every repo and worktree on
/// the host gets it. Appends the line once; the rest of the file is left alone.
pub fn import_bazelrc(host: &Host, dotfiles: &str, warnings: &mut Vec<String>) -> Result<()> {
    let line = shell_quote(&format!("try-import {dotfiles}/bazelrc"));
    let script = format!(
        "grep -qxF {line} \"$HOME/.bazelrc\" 2>/dev/null || \
         printf '\\n# Added by the kitchen: shared Bazel settings (remote cache).\\n%s\\n' {line} >> \"$HOME/.bazelrc\" \
         || echo 'WARN could not update ~/.bazelrc'"
    );
    let out = host.sh_ok(&script, None).context("import bazelrc")?;
    collect_warnings(&out, warnings);
    Ok(())
}

/// Discover tools in one host round trip. An absent optional tool isn't an error.
pub fn probe_tools(host: &Host) -> Result<Tools> {
    let agents = kitchen_harness::all();
    let binaries = agents.iter().map(|h| shell_quote(&h.manifest.binary)).collect::<Vec<_>>().join(" ");
    let script = format!("git --version >/dev/null 2>&1 && echo git; tmux -V >/dev/null 2>&1 && echo tmux; \
        for t in {binaries}; do if command -v \"$t\" >/dev/null 2>&1 || [ -x \"$HOME/.local/bin/$t\" ]; then echo \"$t\"; fi; done; true");
    let out = host.sh_ok(&script, None)?;
    let found = |name: &str| out.lines().any(|line| line == name);
    Ok(Tools {
        git: found("git"),
        tmux: found("tmux"),
        harnesses: agents.iter().filter(|h| found(&h.manifest.binary)).map(|h| h.name.to_string()).collect(),
    })
}

fn collect_warnings(out: &str, warnings: &mut Vec<String>) {
    for line in out.lines() {
        if let Some(w) = line.strip_prefix("WARN ") {
            warnings.push(w.to_string());
        }
    }
}

// ------------------------------------------------------------------ kitchenctl

/// The kitchenctl built next to this app, if there is one.
fn local_cli() -> Option<std::path::PathBuf> {
    std::env::current_exe().ok()?.parent().map(|d| d.join("kitchenctl")).filter(|p| p.exists())
}

/// kitchenctl as a shell word for commands run on `host`: on the mac the
/// build next to the app (a test kitchen's own, not the live one), quoted;
/// on a devbox the binary [`install_cli`] put there, for the remote shell to
/// expand.
pub fn kitchenctl_sh(host: &Host) -> String {
    match host {
        Host::Local => local_cli().map_or_else(|| "kitchenctl".to_string(), |p| shell_quote(&p.to_string_lossy())),
        Host::Ssh(_) => "\"$HOME/.kitchen/bin/kitchenctl\"".to_string(),
    }
}

/// Rust target triple for a devbox `uname -m`.
pub fn linux_triple(uname_m: &str) -> Option<&'static str> {
    match uname_m.trim() {
        "x86_64" | "amd64" => Some("x86_64-unknown-linux-musl"),
        "aarch64" | "arm64" => Some("aarch64-unknown-linux-musl"),
        _ => None,
    }
}

/// Where a cross-built `kitchenctl` for `triple` may live on the mac.
pub fn cli_binary_candidates(triple: &str) -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            v.push(dir.join(format!("kitchenctl-{triple}")));
            // A packaged Mac-only app must not pick up an old build from the source tree.
            if dir.ends_with("Contents/MacOS") {
                return v;
            }
        }
    }
    v.push(kitchen_proto::state_dir().join("dist").join(format!("kitchenctl-{triple}")));
    // Development builds: <workspace>/target/<triple>/release/kitchenctl.
    let ws_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    v.push(ws_root.join("target").join(triple).join("release").join("kitchenctl"));
    v
}

/// Copy the matching Linux `kitchenctl` to `~/.kitchen/bin` on a devbox and
/// link it into `~/.local/bin`. Skips the upload when the hash matches.
pub fn install_cli(host: &Host) -> Result<()> {
    let platform = host.run_ok(&["uname", "-sm"], None)?;
    let arch = platform.trim().strip_prefix("Linux ").with_context(|| format!("unsupported SSH host {}; expected Linux", platform.trim()))?;
    let triple = linux_triple(arch).with_context(|| format!("unsupported Linux architecture {arch}"))?;
    let local = cli_binary_candidates(triple)
        .into_iter()
        .find(|p| p.exists())
        .with_context(|| format!("no kitchenctl build for {triple}; reinstall with scripts/install.sh --linux"))?;
    let bytes = std::fs::read(&local)?;
    let hash = blake3::hash(&bytes).to_hex().to_string();
    let remote_hash = host.sh("test -x \"$HOME/.kitchen/bin/kitchenctl\" && \"$HOME/.kitchen/bin/kitchenctl\" --version >/dev/null && cat \"$HOME/.kitchen/bin/kitchenctl.hash\" 2>/dev/null", None)?.stdout;
    if remote_hash.trim() == hash {
        return Ok(());
    }
    let script = format!(
        "set -e; mkdir -p \"$HOME/.kitchen/bin\" \"$HOME/.local/bin\"; \
         cat > \"$HOME/.kitchen/bin/kitchenctl.tmp\"; chmod +x \"$HOME/.kitchen/bin/kitchenctl.tmp\"; \
         mv \"$HOME/.kitchen/bin/kitchenctl.tmp\" \"$HOME/.kitchen/bin/kitchenctl\"; \
         \"$HOME/.kitchen/bin/kitchenctl\" --version >/dev/null; \
         if [ ! -e \"$HOME/.local/bin/kitchenctl\" ] || [ -L \"$HOME/.local/bin/kitchenctl\" ]; then ln -sfn \"$HOME/.kitchen/bin/kitchenctl\" \"$HOME/.local/bin/kitchenctl\"; fi; \
         printf %s {hash} > \"$HOME/.kitchen/bin/kitchenctl.hash\""
    );
    host.run_with_stdin(&["sh", "-c", &script], None, Some(&bytes))?.into_result("upload kitchenctl")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tab command's kitchenctl word survives the shell: a devbox's
    /// `$HOME` expands there, a local path with a space stays one word.
    #[test]
    fn kitchenctl_sh_survives_sh() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".kitchen/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("kitchenctl"), "#!/bin/sh\necho \"ok $1\"\n").unwrap();
        std::fs::set_permissions(bin.join("kitchenctl"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let word = kitchenctl_sh(&Host::Ssh("box".into()));
        let out = std::process::Command::new("sh").arg("-c").arg(format!("{word} harness")).env("HOME", home.path()).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok harness\n", "{word}");
        let spaced = shell_quote("/Applications/The Kitchen.app/kitchenctl");
        assert_eq!(spaced, "'/Applications/The Kitchen.app/kitchenctl'");
    }

    /// Held by tests that point HOME at a temp dir.
    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn links_skills_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dot = root.join("dot");
        std::fs::create_dir_all(dot.join("skills/cat/alpha")).unwrap();
        std::fs::write(dot.join("skills/cat/alpha/SKILL.md"), "x").unwrap();
        std::fs::create_dir_all(dot.join("skills/cat/not-a-skill")).unwrap();
        std::fs::create_dir_all(dot.join("opencode/plugins")).unwrap();
        std::fs::write(dot.join("opencode/plugins/p.ts"), "export default {}").unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude/skills/blocker")).unwrap();
        std::fs::create_dir_all(dot.join("skills/cat/blocker")).unwrap();
        std::fs::write(dot.join("skills/cat/blocker/SKILL.md"), "x").unwrap();

        // Run the script with a fake HOME.
        let script_host = Host::Local;
        let dot_s = dot.display().to_string();
        let run = || {
            let mut warnings = Vec::new();
            let _home = HOME_LOCK.lock().unwrap();
            let old = std::env::var("HOME").unwrap();
            // SAFETY: test-only; HOME_LOCK serializes the tests that set HOME.
            unsafe { std::env::set_var("HOME", &home) };
            let res = link_skills(&script_host, &dot_s, &mut warnings);
            unsafe { std::env::set_var("HOME", old) };
            res.unwrap();
            warnings
        };
        let w1 = run();
        run();
        // alpha into .claude, .codex, and .config/opencode; blocker into .codex and .config/opencode only.
        for (link, src) in [
            (".claude/skills/alpha", "alpha"),
            (".codex/skills/alpha", "alpha"),
            (".config/opencode/skills/alpha", "alpha"),
            (".codex/skills/blocker", "blocker"),
            (".config/opencode/skills/blocker", "blocker"),
        ] {
            assert_eq!(std::fs::read_link(home.join(link)).unwrap(), dot.join("skills/cat").join(src), "{link}");
        }
        assert!(!home.join(".claude/skills/blocker").is_symlink());
        assert!(w1.iter().any(|w| w.contains("blocker")), "{w1:?}");
        assert!(!home.join(".claude/skills/not-a-skill").exists());
        assert!(!home.join(".config/opencode/skills/not-a-skill").exists());
        assert_eq!(
            std::fs::read_link(home.join(".config/opencode/plugins/p.ts")).unwrap(),
            dot.join("opencode/plugins/p.ts")
        );
    }

    #[test]
    fn imports_bazelrc_once_keeping_existing_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        std::fs::write(home.join(".bazelrc"), "startup --max_idle_secs=600").unwrap();
        let _home = HOME_LOCK.lock().unwrap();
        let old = std::env::var("HOME").unwrap();
        // SAFETY: test-only; HOME_LOCK serializes the tests that set HOME.
        unsafe { std::env::set_var("HOME", home) };
        let mut warnings = Vec::new();
        let res = import_bazelrc(&Host::Local, "/dot files", &mut warnings).and_then(|_| import_bazelrc(&Host::Local, "/dot files", &mut warnings));
        unsafe { std::env::set_var("HOME", old) };
        res.unwrap();
        let rc = std::fs::read_to_string(home.join(".bazelrc")).unwrap();
        assert!(rc.starts_with("startup --max_idle_secs=600\n"), "{rc}");
        assert_eq!(rc.matches("try-import /dot files/bazelrc\n").count(), 1, "{rc}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn disabled_provisioning_does_not_contact_the_host() {
        let opts = Options { dotfiles_local: String::new(), dotfiles_remote_url: String::new(), dotfiles_remote_dir: "~/.dotfiles".into() };
        let mut warnings = Vec::new();
        for host in [Host::Local, Host::Ssh("unused.invalid".into())] {
            provision(&host, &opts, &mut warnings).unwrap();
        }
        assert!(warnings.is_empty());
    }

    #[test]
    fn triples() {
        assert_eq!(linux_triple("x86_64\n"), Some("x86_64-unknown-linux-musl"));
        assert_eq!(linux_triple("aarch64"), Some("aarch64-unknown-linux-musl"));
        assert_eq!(linux_triple("sparc"), None);
    }
}
