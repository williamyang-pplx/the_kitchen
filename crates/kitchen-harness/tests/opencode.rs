//! harnesses/opencode's scripts, run with `sh` against fake `opencode` and
//! `kitchenctl` binaries that log their arguments.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn harness_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harnesses/opencode")
}

/// A `bin/` with fake `opencode` and `kitchenctl`: each appends its
/// arguments to `log`, each followed by `\x1e`, then `--\x1e`. `opencode`
/// also logs `OPENCODE_CLI_CONFIG_CONTENT` and `OPENCODE_CONFIG_CONTENT`, and
/// prints an answer; `kitchenctl`
/// runs `$FAKE_KITCHENCTL` (shell) for its output.
fn fake_bin(root: &Path) -> (PathBuf, PathBuf) {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = root.join("log");
    let logger = format!("for a in \"$@\"; do printf '%s\\036' \"$a\"; done >> '{log}'\nprintf -- '--\\036' >> '{log}'\n", log = log.display());
    let scripts = [
        ("opencode", format!("#!/bin/sh\nprintf 'cli=%s\\036' \"$OPENCODE_CLI_CONFIG_CONTENT\" >> '{}'\nprintf 'config=%s\\036' \"$OPENCODE_CONFIG_CONTENT\" >> '{}'\n{logger}echo '{{\"type\":\"text\",\"sessionID\":\"ses_fork\",\"part\":{{\"text\":\"answer\"}}}}'\n", log.display(), log.display())),
        // The answer helper runs concurrently with opencode in a pipeline.
        ("kitchenctl", format!("#!/bin/sh\nif [ \"$1\" != __opencode-answer ]; then\n{logger}fi\neval \"$FAKE_KITCHENCTL\"\n")),
    ];
    for (name, body) in scripts {
        std::fs::write(bin.join(name), body).unwrap();
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (bin, log)
}

fn path_with(bin: &Path) -> String {
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())
}

fn calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log).unwrap_or_default().split('\x1e').filter(|a| !a.is_empty()).map(String::from).collect()
}

#[test]
fn start_sh_runs_standalone_with_the_plugin() {
    let root = tempfile::tempdir().unwrap();
    let (bin, log) = fake_bin(root.path());
    let wt = root.path().join("wt");
    let tab_dir = wt.join(".kitchen/tabs/ab12");
    std::fs::create_dir_all(&wt).unwrap();
    let run = |env: &[(&str, &str)], kitchenctl: &str| -> Vec<String> {
        let _ = std::fs::remove_file(&log);
        let mut c = Command::new(harness_dir().join("start.sh"));
        c.current_dir(&wt)
            .env("PATH", path_with(&bin))
            .env("FAKE_KITCHENCTL", kitchenctl)
            .env("KITCHEN_HARNESS_DIR", harness_dir())
            .env("KITCHEN_TAB_ID", "ab12")
            .env("KITCHEN_PLAN_FILE", tab_dir.join("plan.md"));
        for v in ["KITCHEN_RESUME", "KITCHEN_CONTINUE", "KITCHEN_PROMPT_FILE"] {
            c.env_remove(v);
        }
        for (k, v) in env {
            c.env(k, v);
        }
        assert!(c.status().unwrap().success());
        calls(&log)
    };
    // `kitchenctl guide` first (into the instructions file), then opencode.
    let fresh = run(&[], "echo the guide");
    let opencode = fresh.iter().position(|a| a.starts_with("config=")).unwrap();
    let config: serde_json::Value = serde_json::from_str(fresh[opencode].strip_prefix("config=").unwrap()).unwrap();
    assert_eq!(config["plugins"][0], harness_dir().join("plugin").to_str().unwrap());
    let guide = config["instructions"][0].as_str().unwrap();
    assert_eq!(std::fs::read_to_string(guide).unwrap(), "the guide\n");
    assert_eq!(&fresh[opencode + 1..], ["--standalone", "--"]);
    let tabs: serde_json::Value = serde_json::from_str(fresh[opencode - 1].strip_prefix("cli=").unwrap()).unwrap();
    assert_eq!(tabs["tabs"]["mode"], "off");
    assert_eq!(tabs["plugins"][0], harness_dir().join("startup").to_str().unwrap());

    let resumed = run(&[("KITCHEN_RESUME", "ses_1")], "");
    assert!(resumed.ends_with(&["--standalone".into(), "--session".into(), "ses_1".into(), "--".into()]), "{resumed:?}");
    // Continue: this worktree's newest session, from kitchenctl (not `opencode --continue`).
    let cont = run(&[("KITCHEN_CONTINUE", "1")], r#"[ "$1" = __opencode-session ] && printf 'ses_here\t\n'"#);
    assert!(cont.ends_with(&["--standalone".into(), "--session".into(), "ses_here".into(), "--".into()]), "{cont:?}");
    let none = run(&[("KITCHEN_CONTINUE", "1")], "");
    assert!(none.ends_with(&["--standalone".into(), "--".into()]), "no session yet: a new one: {none:?}");

    let prompt = root.path().join("prompt.md");
    std::fs::write(&prompt, "Use the skill low-level-plan x\nmore").unwrap();
    let first = run(&[("KITCHEN_PROMPT_FILE", prompt.to_str().unwrap())], "");
    assert!(first.ends_with(&["--standalone".into(), "--".into()]), "{first:?}");
    assert!(first.contains(&fresh[opencode - 1]), "fresh prompts use the startup plugin");
    assert!(none.contains(&fresh[opencode - 1]), "continue without a session is a fresh launch");
    assert!(!resumed.iter().chain(&cont).any(|arg| arg.starts_with("cli=") && arg.contains("/startup")));
    assert!(prompt.exists(), "only the plugin can remove the prompt after submission");
}

#[test]
fn ask_sh_forks_archived_and_follows_up() {
    let root = tempfile::tempdir().unwrap();
    let (bin, log) = fake_bin(root.path());
    let asks = root.path().join("asks");
    std::fs::create_dir_all(&asks).unwrap();
    let run = |env: &[(&str, &str)], arg: Option<&str>| -> (bool, Vec<String>) {
        let _ = std::fs::remove_file(&log);
        let mut c = Command::new(harness_dir().join("ask.sh"));
        c.args(arg)
            .env("PATH", path_with(&bin))
            .env("FAKE_KITCHENCTL", r#"[ "$1" = __opencode-answer ] && cat >/dev/null && printf ses_fork > "$3" && echo answer"#)
            .env("KITCHEN_ASK_THREAD", "t-1")
            .env("KITCHEN_ASKS_DIR", &asks)
            .stdin(std::process::Stdio::null());
        for v in ["KITCHEN_ASK_FORK", "KITCHEN_ASK_FOLLOW_UP", "KITCHEN_ASK_MODEL"] {
            c.env_remove(v);
        }
        for (k, v) in env {
            c.env(k, v);
        }
        (c.status().unwrap().success(), calls(&log))
    };
    let opencode_args = |calls: &[String]| -> Vec<String> {
        let at = calls.iter().position(|a| a.starts_with("config=")).unwrap();
        calls[at + 1..].iter().take_while(|a| *a != "--").cloned().collect()
    };

    let (ok, c) = run(&[("KITCHEN_ASK_FOLLOW_UP", "1")], None);
    assert!(!ok && c.is_empty(), "a follow-up without a first question fails before running opencode");

    let (ok, c) = run(&[("KITCHEN_ASK_FORK", "ses_tab")], None);
    assert!(ok);
    assert_eq!(opencode_args(&c), ["run", "--standalone", "--agent", "plan", "--format", "json", "--session", "ses_tab", "--fork", "--archived"]);
    assert_eq!(std::fs::read_to_string(asks.join("t-1.session")).unwrap(), "ses_fork");

    let (ok, c) = run(&[("KITCHEN_ASK_FOLLOW_UP", "1"), ("KITCHEN_ASK_MODEL", "opencode/big-pickle")], None);
    assert!(ok);
    assert_eq!(opencode_args(&c), ["run", "--standalone", "--agent", "plan", "--format", "json", "--session", "ses_fork", "-m", "opencode/big-pickle"]);

    let (ok, c) = run(&[], Some("--close"));
    assert!(ok);
    assert!(c.contains(&"delete".to_string()) && c.contains(&"ses_fork".to_string()), "{c:?}");
    assert!(!asks.join("t-1.session").exists());
}
