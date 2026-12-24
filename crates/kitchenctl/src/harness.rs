//! `kitchenctl harness …`: run a harness's scripts on this host. Runs
//! without the app, so a tab's agent starts even while the app is away.
//! The contract between kitchenctl and the scripts: docs/harnesses.md.

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::cli::HarnessCmd;

/// Mark only this pane, so plan feedback never targets a shell after an agent exits.
fn mark_pane(state: &str) {
    if let Some(pane) = std::env::var_os("TMUX_PANE") {
        let _ = Command::new("tmux").args(["set-option", "-p", "-t"]).arg(pane)
            .args(["@kitchen_agent", state]).stderr(Stdio::null()).status();
    }
}

/// Run the harness in the foreground and report startup failures to the tab.
pub fn run(cmd: &HarnessCmd) -> Result<ExitCode> {
    let name = match cmd {
        HarnessCmd::Start { harness, .. } | HarnessCmd::Ask { harness, .. } => harness,
        HarnessCmd::List | HarnessCmd::Use { .. } => bail!("`harness list` and `harness use` go to the app"),
    };
    let h = kitchen_harness::get_or_err(name)?;
    let dir = h.materialize(&kitchen_proto::state_dir().join("harnesses"))?;
    match cmd {
        HarnessCmd::Start { resume, continue_newest, prompt_file, .. } => {
            for var in [kitchen_proto::ENV_TAB, kitchen_proto::ENV_PLAN_FILE] {
                ensure!(std::env::var_os(var).is_some_and(|v| !v.is_empty()), "not in a kitchen tab ({var} is not set)");
            }
            let mut c = script(&dir, "start.sh")?;
            set_or_remove(&mut c, "KITCHEN_RESUME", resume.as_deref());
            set_or_remove(&mut c, "KITCHEN_CONTINUE", continue_newest.then_some("1"));
            set_or_remove(&mut c, "KITCHEN_PROMPT_FILE", prompt_file.as_deref());
            mark_pane("running");
            let result = c.status();
            mark_pane("exited");
            let status = result.context("start.sh")?;
            if !status.success() {
                let mut body = format!("{} exited ({status})", h.manifest.label);
                if let Some(path) = prompt_file.as_ref().map(Path::new).filter(|p| p.exists()) {
                    body.push_str(&format!(". Prompt saved at {}", path.display()));
                }
                eprintln!("{body}");
                let _ = crate::client::call(&kitchen_proto::default_socket_path(), "notify", serde_json::json!({"title":"Agent stopped", "body":body}));
            }
            Ok(ExitCode::from(status.code().and_then(|n| u8::try_from(n).ok()).unwrap_or(1)))
        }
        HarnessCmd::List | HarnessCmd::Use { .. } => unreachable!("handled above"),
        HarnessCmd::Ask { thread, worktree, session, model, follow_up, close, .. } => {
            if !*close && !h.can_ask() {
                bail!("{} doesn't answer questions", h.manifest.label);
            }
            let asks = kitchen_proto::state_dir().join("asks").join(h.name);
            let req = Ask { thread, worktree: worktree.as_deref(), session: session.as_deref(), model, follow_up: *follow_up };
            let code = if *close {
                close_thread(&dir, &asks, thread)?
            } else {
                let mut question = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut question)?;
                ask(&dir, &asks, &req, &question, &std::env::current_dir()?)?
            };
            Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
        }
    }
}

/// One ⌘⇧A request.
struct Ask<'a> {
    thread: &'a str,
    worktree: Option<&'a str>,
    session: Option<&'a str>,
    model: &'a str,
    follow_up: bool,
}

/// Answer `question` with the harness in `dir`: on a first question, look
/// for the session to fork (session.sh in the tab's worktree); then run
/// ask.sh. The thread's model and directory are kept in `asks` so its
/// follow-ups run the same way. Returns ask.sh's exit code.
fn ask(dir: &Path, asks: &Path, req: &Ask, question: &str, cwd: &Path) -> Result<i32> {
    ensure!(!req.thread.is_empty() && !req.thread.contains('/'), "bad thread id {:?}", req.thread);
    std::fs::create_dir_all(asks).with_context(|| format!("create {}", asks.display()))?;
    let (model_file, cwd_file) = (asks.join(format!("{}.model", req.thread)), asks.join(format!("{}.cwd", req.thread)));
    let mut c = script(dir, "ask.sh")?;
    c.env("KITCHEN_ASK_THREAD", req.thread).env("KITCHEN_ASKS_DIR", asks).env_remove("KITCHEN_ASK_FORK");
    let (text, model, run_in) = if req.follow_up {
        c.env("KITCHEN_ASK_FOLLOW_UP", "1");
        let model = std::fs::read_to_string(&model_file).unwrap_or_default();
        let run_in = std::fs::read_to_string(&cwd_file).map(PathBuf::from).unwrap_or_else(|_| cwd.to_path_buf());
        (question.to_string(), model, run_in)
    } else {
        c.env_remove("KITCHEN_ASK_FOLLOW_UP");
        let (text, model, run_in) = match req.worktree.and_then(|w| find_session(dir, w, req.session).map(|s| (w, s))) {
            Some((w, (id, model))) => {
                c.env("KITCHEN_ASK_FORK", id);
                (format!("{}{question}", kitchen_harness::SIDE_QUESTION), model, PathBuf::from(w))
            }
            None => (question.to_string(), req.model.to_string(), cwd.to_path_buf()),
        };
        std::fs::write(&model_file, &model)?;
        std::fs::write(&cwd_file, run_in.as_os_str().as_encoded_bytes())?;
        (text, model, run_in)
    };
    set_or_remove(&mut c, "KITCHEN_ASK_MODEL", Some(model.as_str()).filter(|m| !m.is_empty()));
    let mut child = c.current_dir(&run_in).stdin(Stdio::piped()).spawn().context("ask.sh")?;
    child.stdin.take().expect("piped").write_all(text.as_bytes())?;
    Ok(child.wait()?.code().unwrap_or(1))
}

/// Forget a thread: its kitchenctl files and, through ask.sh, the harness's.
fn close_thread(dir: &Path, asks: &Path, thread: &str) -> Result<i32> {
    ensure!(!thread.is_empty() && !thread.contains('/'), "bad thread id {thread:?}");
    for ext in ["model", "cwd"] {
        let _ = std::fs::remove_file(asks.join(format!("{thread}.{ext}")));
    }
    let status = script(dir, "ask.sh")?.arg("--close").env("KITCHEN_ASK_THREAD", thread).env("KITCHEN_ASKS_DIR", asks).status().context("ask.sh")?;
    Ok(status.code().unwrap_or(1))
}

/// session.sh's answer for `worktree`: (session id, model; may be empty).
fn find_session(dir: &Path, worktree: &str, reported: Option<&str>) -> Option<(String, String)> {
    let mut c = script(dir, "session.sh").ok()?;
    c.current_dir(worktree).env("KITCHEN_WORKTREE", worktree).stderr(Stdio::null());
    set_or_remove(&mut c, "KITCHEN_SESSION", reported);
    let out = c.output().ok().filter(|o| o.status.success())?;
    let line = String::from_utf8_lossy(&out.stdout).lines().next()?.to_string();
    let (id, model) = line.split_once('\t').unwrap_or((&line, ""));
    let id = id.trim();
    (!id.is_empty()).then(|| (id.to_string(), model.trim().to_string()))
}

/// `dir/<name>`, run with `KITCHEN_HARNESS_DIR` and this kitchenctl first on
/// PATH, so `kitchenctl` in the scripts, hooks and plugins is this binary.
fn script(dir: &Path, name: &str) -> Result<Command> {
    let path = dir.join(name);
    ensure!(path.is_file(), "{} has no {name}", dir.display());
    let mut c = Command::new(path);
    c.env("KITCHEN_HARNESS_DIR", dir);
    if let Some(bin) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        let mut path = OsString::from(bin);
        if let Some(old) = std::env::var_os("PATH") {
            path.push(":");
            path.push(old);
        }
        if let Some(home) = std::env::var_os("HOME") {
            path.push(":");
            path.push(PathBuf::from(home).join(".local/bin"));
        }
        c.env("PATH", path);
    }
    Ok(c)
}

fn set_or_remove(c: &mut Command, var: &str, value: Option<&str>) {
    match value {
        Some(v) => c.env(var, v),
        None => c.env_remove(var),
    };
}

/// `kitchenctl __claude-session <worktree> [reported]`: "<id>\t<model>" of
/// the Claude Code session there, or nothing.
pub fn claude_session(worktree: &str, reported: Option<&str>) -> ExitCode {
    let Some(home) = std::env::var_os("HOME") else { return ExitCode::from(1) };
    let projects = Path::new(&home).join(".claude/projects");
    if let Some(s) = kitchen_harness::claude::find_session(&projects, worktree, reported) {
        println!("{}\t{}", s.id, s.model.unwrap_or_default());
    }
    ExitCode::SUCCESS
}

/// `kitchenctl __opencode-session <worktree> [reported]`: "<id>\t" of the
/// OpenCode session there (the kitchen's ⌘⇧A threads left out), or nothing.
pub fn opencode_session(worktree: &str, reported: Option<&str>) -> ExitCode {
    let out = Command::new("opencode").args(["session", "list", "--standalone", "-n", "50", "--format", "json"]).current_dir(worktree).stderr(Stdio::null()).output();
    let Ok(out) = out.map_err(|e| eprintln!("kitchenctl: opencode: {e}")) else { return ExitCode::from(1) };
    let threads = kitchen_proto::state_dir().join("asks/opencode");
    let skip: Vec<String> = std::fs::read_dir(&threads)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "session"))
        .filter_map(|p| std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()))
        .collect();
    if let Some(id) = kitchen_harness::opencode::session_for(&String::from_utf8_lossy(&out.stdout), worktree, reported, &skip) {
        println!("{id}\t");
    }
    ExitCode::SUCCESS
}

/// `kitchenctl __opencode-answer [--save-session F]`: the answer in
/// `opencode run --format json` (stdin) on stdout, and its session id in F.
pub fn opencode_answer(save_session: Option<&str>) -> ExitCode {
    let mut lines = String::new();
    if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut lines) {
        eprintln!("kitchenctl: {e}");
        return ExitCode::from(1);
    }
    match kitchen_harness::opencode::answer_from_json(&lines) {
        Ok((session, answer)) => {
            if let (Some(file), Some(id)) = (save_session, session)
                && let Err(e) = std::fs::write(file, id)
            {
                eprintln!("kitchenctl: {file}: {e}");
            }
            println!("{answer}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A harness folder whose session.sh prints `session` and whose ask.sh
    /// logs its environment, cwd and stdin to `log`.
    fn fake_harness(root: &Path, session: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = root.join("h");
        std::fs::create_dir_all(&dir).unwrap();
        let log = root.join("log");
        let write = |name: &str, body: String| {
            std::fs::write(dir.join(name), body).unwrap();
            std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write("session.sh", format!("#!/bin/sh\n[ \"$KITCHEN_WORKTREE\" = \"$PWD\" ] && printf '{session}'\n"));
        write(
            "ask.sh",
            format!(
                "#!/bin/sh\n{{ echo \"fork=$KITCHEN_ASK_FORK model=$KITCHEN_ASK_MODEL follow=$KITCHEN_ASK_FOLLOW_UP cwd=$PWD\"; cat; echo; }} >> '{}'\n",
                log.display()
            ),
        );
        (dir, log)
    }

    #[test]
    fn a_follow_up_keeps_the_threads_model_and_dir() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let (wt, viewed) = (root_path.join("wt"), root_path.join("viewed"));
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&viewed).unwrap();
        let asks = root_path.join("asks");
        let wt_s = wt.to_str().unwrap();

        // The tab's agent has a session: fork it in the worktree, with its model and the side-question note.
        let (dir, log) = fake_harness(&root_path, "s-1\\topus");
        let first = Ask { thread: "t1", worktree: Some(wt_s), session: None, model: "sonnet", follow_up: false };
        assert_eq!(ask(&dir, &asks, &first, "why?", &viewed).unwrap(), 0);
        let follow = Ask { follow_up: true, ..first };
        ask(&dir, &asks, &follow, "and?", &viewed).unwrap();
        let out = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], format!("fork=s-1 model=opus follow= cwd={wt_s}"));
        assert!(lines[1].starts_with("[A side question") && out.contains("why?"), "{out}");
        assert!(out.contains(&format!("fork= model=opus follow=1 cwd={wt_s}\nand?")), "{out}");

        // No session: fresh, with the given model, in the checkout viewed.
        std::fs::remove_file(&log).unwrap();
        let (dir, log) = fake_harness(&root_path, "");
        let first = Ask { thread: "t2", worktree: Some(wt_s), session: None, model: "sonnet", follow_up: false };
        ask(&dir, &asks, &first, "why?", &viewed).unwrap();
        ask(&dir, &asks, &Ask { follow_up: true, ..first }, "and?", &wt).unwrap();
        let out = std::fs::read_to_string(&log).unwrap();
        let viewed_s = viewed.to_str().unwrap();
        assert!(out.starts_with(&format!("fork= model=sonnet follow= cwd={viewed_s}\nwhy?")), "{out}");
        assert!(out.contains(&format!("fork= model=sonnet follow=1 cwd={viewed_s}\nand?")), "{out}");

        // Closing forgets the thread's files.
        std::fs::write(dir.join("ask.sh"), "#!/bin/sh\n[ \"$1\" = --close ]\n").unwrap();
        assert_eq!(close_thread(&dir, &asks, "t2").unwrap(), 0);
        assert!(!asks.join("t2.model").exists() && !asks.join("t2.cwd").exists());
        assert!(close_thread(&dir, &asks, "../x").is_err());
    }
}
