//! harnesses/claude's files, run with `sh` against fake `claude` and
//! `kitchenctl` binaries that log their arguments.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn harness_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harnesses/claude")
}

/// A `bin/` with fake `claude` and `kitchenctl` that append their arguments
/// to `log`, each followed by `\x1e`, then `--\x1e`; `kitchenctl` exits with
/// `$FAKE_EXIT`.
fn fake_bin(root: &Path) -> (PathBuf, PathBuf) {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = root.join("log");
    for (name, extra) in [("claude", ""), ("kitchenctl", "exit ${FAKE_EXIT:-0}\n")] {
        let body = format!("#!/bin/sh\nfor a in \"$@\"; do printf '%s\\036' \"$a\"; done >> '{log}'\nprintf -- '--\\036' >> '{log}'\n{extra}", log = log.display());
        std::fs::write(bin.join(name), body).unwrap();
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (bin, log)
}

fn path_with(bin: &Path) -> String {
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())
}

#[test]
fn claude_settings_has_the_seven_hook_events() {
    let settings: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(harness_dir().join("settings.json")).unwrap()).unwrap();
    let hooks = settings["hooks"].as_object().unwrap();
    let mut events: Vec<&str> = hooks.keys().map(String::as_str).collect();
    events.sort();
    assert_eq!(events, ["Notification", "PostToolUse", "PreToolUse", "SessionEnd", "SessionStart", "Stop", "UserPromptSubmit"]);
    assert_eq!(hooks["PreToolUse"][0]["matcher"], "AskUserQuestion|ExitPlanMode");
    assert_eq!(hooks["Notification"][0]["matcher"], "permission_prompt|elicitation_dialog|elicitation_url_dialog");
    assert_eq!(hooks["SessionStart"][0]["matcher"], "", "every session: startup, resume, clear, compact");
    // Both read the hook's stdin: an entry each.
    assert_eq!(hooks["Stop"][0]["hooks"].as_array().unwrap().len(), 2);
    assert_eq!(settings["plansDirectory"], "@PLANS_DIR@");
}

#[test]
fn start_sh_passes_resume_continue_and_the_prompt() {
    let root = tempfile::tempdir().unwrap();
    let (bin, log) = fake_bin(root.path());
    let tab_dir = root.path().join("wt/.kitchen/tabs/ab12");
    let run = |env: &[(&str, &str)]| -> Vec<String> {
        let _ = std::fs::remove_file(&log);
        let mut c = Command::new(harness_dir().join("start.sh"));
        c.env("PATH", path_with(&bin))
            .env("KITCHEN_HARNESS_DIR", harness_dir())
            .env("KITCHEN_TAB_ID", "ab12")
            .env("KITCHEN_PLAN_FILE", tab_dir.join("plan.md"))
            .env_remove("KITCHEN_RESUME")
            .env_remove("KITCHEN_CONTINUE")
            .env_remove("KITCHEN_PROMPT_FILE");
        for (k, v) in env {
            c.env(k, v);
        }
        assert!(c.status().unwrap().success());
        std::fs::read_to_string(&log).unwrap().split('\x1e').filter(|a| !a.is_empty()).map(String::from).collect()
    };
    let fresh = run(&[]);
    assert_eq!(fresh[0], "--settings");
    let settings: serde_json::Value = serde_json::from_str(&fresh[1]).unwrap();
    assert_eq!(settings["plansDirectory"], ".kitchen/tabs/ab12/plans");
    assert_eq!(&fresh[2..], ["--"]);
    assert_eq!(&run(&[("KITCHEN_RESUME", "0b7e-41")])[2..], ["--resume", "0b7e-41", "--"]);
    assert_eq!(&run(&[("KITCHEN_CONTINUE", "1")])[2..], ["--continue", "--"]);
    let prompt = root.path().join("prompt.md");
    std::fs::write(&prompt, "it's\nmultiline").unwrap();
    assert_eq!(&run(&[("KITCHEN_PROMPT_FILE", prompt.to_str().unwrap())])[2..], ["it's\nmultiline", "--"]);
    assert!(!prompt.exists(), "start.sh removes the prompt file");
}

#[test]
fn the_hooks_survive_a_tab_dir_with_spaces_and_quotes() {
    let root = tempfile::tempdir().unwrap();
    let (bin, log) = fake_bin(root.path());
    let tab_dir = root.path().join("it's here/.kitchen/tabs/a");
    let marker = tab_dir.join("report-working");
    let settings: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(harness_dir().join("settings.json")).unwrap()).unwrap();
    let hook = |event: &str, i: usize, exit: &str| {
        let cmd = settings["hooks"][event][0]["hooks"][i]["command"].as_str().unwrap();
        let ok = Command::new("sh").arg("-c").arg(cmd).env("PATH", path_with(&bin)).env("KITCHEN_TAB_DIR", &tab_dir).env("FAKE_EXIT", exit).status().unwrap().success();
        assert!(ok, "{event} hook failed");
    };
    hook("PreToolUse", 0, "0");
    assert!(marker.exists(), "an ask marks the tab");
    hook("PostToolUse", 0, "1");
    assert!(marker.exists(), "the marker stays until a report goes through");
    hook("PostToolUse", 0, "0");
    assert!(!marker.exists());
    hook("Stop", 0, "0");
    assert!(marker.exists());
    hook("UserPromptSubmit", 0, "0");
    assert!(!marker.exists());
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("agent\x1estate\x1eneeds-you\x1e") && calls.contains("__agent-stopped\x1e"), "{calls}");
}

#[test]
fn ask_sh_forks_then_resumes_then_closes() {
    let home = tempfile::tempdir().unwrap();
    let (bin, log) = fake_bin(home.path());
    // The fake claude also leaves a transcript where Claude Code would: in the project it ran in.
    let project = home.path().join(".claude/projects/-w-repo");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        bin.join("claude"),
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\036' \"$a\"; done >> '{}'\nprintf -- '--\\036' >> '{}'\ntouch '{}/t-1.jsonl'\ncat >/dev/null\necho answer\n",
            log.display(),
            log.display(),
            project.display()
        ),
    )
    .unwrap();
    let run = |env: &[(&str, &str)], arg: Option<&str>| -> (bool, String) {
        let _ = std::fs::remove_file(&log);
        let mut c = Command::new(harness_dir().join("ask.sh"));
        c.args(arg).env("PATH", path_with(&bin)).env("HOME", home.path()).env("KITCHEN_ASK_THREAD", "t-1");
        for v in ["KITCHEN_ASK_FORK", "KITCHEN_ASK_FOLLOW_UP", "KITCHEN_ASK_MODEL"] {
            c.env_remove(v);
        }
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        (out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "answer" || arg.is_some(), std::fs::read_to_string(&log).unwrap_or_default().replace('\x1e', " "))
    };
    let (ok, argv) = run(&[("KITCHEN_ASK_FORK", "0b7e-41"), ("KITCHEN_ASK_MODEL", "claude-opus-5-5")], None);
    assert!(ok);
    assert!(argv.contains("-p --output-format text --disallowedTools Edit Write NotebookEdit"), "{argv}");
    assert!(argv.ends_with("--resume 0b7e-41 --fork-session --session-id t-1 --model claude-opus-5-5 -- "), "{argv}");
    let asks = home.path().join(".claude/projects/-kitchen-asks");
    assert!(asks.join("t-1.jsonl").exists() && !project.join("t-1.jsonl").exists(), "the thread moves out of the worktree's project");

    let (_, argv) = run(&[("KITCHEN_ASK_FOLLOW_UP", "1"), ("KITCHEN_ASK_MODEL", "claude-opus-5-5")], None);
    assert!(argv.ends_with("--resume t-1 --model claude-opus-5-5 -- "), "{argv}");
    let (_, argv) = run(&[], None);
    assert!(argv.ends_with("--session-id t-1 -- "), "{argv}");

    run(&[], Some("--close"));
    assert!(!asks.join("t-1.jsonl").exists());
}
