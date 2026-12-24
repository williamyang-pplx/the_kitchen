//! Every kitchen tab is a tmux session on the workspace's host. The GUI only
//! attaches to it, so tabs survive app restarts, laptop sleep and dropped
//! ssh links, and agents can drive them headlessly (`send`, `read-screen`).

use std::collections::HashMap;

use anyhow::{Context, Result};
use kitchen_proto::tmux::{TmuxCall, capture_call, send_keys_call, send_text_calls};

use crate::host::Host;
use crate::util::{shell_join, shell_quote};

pub use kitchen_proto::tmux::{SOCKET_NAME, TMUX, session_name};

pub struct Tmux<'a> {
    pub host: &'a Host,
}

/// Options applied to every kitchen-owned session. The kitchen draws its own
/// tab bar, so tmux's status line is hidden.
const SESSION_OPTIONS: &[(&str, &str)] = &[
    ("status", "off"),
    ("mouse", "on"),
    ("escape-time", "0"),
    ("history-limit", "50000"),
    ("set-clipboard", "on"),
    ("allow-passthrough", "on"),
    ("focus-events", "on"),
];

impl<'a> Tmux<'a> {
    pub fn new(host: &'a Host) -> Self {
        Self { host }
    }

    /// Create a detached session in `cwd` with `env` (unless it exists) and
    /// type `command` (if any) into its new shell, so the shell survives the
    /// command exiting.
    ///
    /// Everything runs as one script on the host — one ssh round trip for a
    /// devbox — including waiting for the shell prompt, since keystrokes
    /// typed while a shell is still initializing get discarded. The shell
    /// snippet `setup` (if any) runs first in the same round trip (e.g.
    /// writing a prompt file the command reads).
    pub fn new_session_with_setup(
        &self,
        name: &str,
        cwd: &str,
        env: &[(String, String)],
        command: Option<&str>,
        setup: Option<&str>,
    ) -> Result<()> {
        let mut script = new_session_script(name, cwd, env, command);
        if let Some(setup) = setup {
            script = format!("{setup} || exit 21\n{script}");
        }
        self.host.sh(&script, None)?.into_result("start tmux session").map(|_| ())
    }

    /// Make sure session `name` exists, recreating it in `cwd` when it died
    /// and typing `command` (if any) into the new one. Returns `false` (and
    /// creates nothing) when `cwd` no longer exists. One round trip.
    pub fn ensure_session(&self, name: &str, cwd: &str, env: &[(String, String)], command: Option<&str>) -> Result<bool> {
        let script = format!(
            "if [ ! -d {} ]; then echo KT_GONE; else {}; fi",
            shell_quote(cwd),
            new_session_script(name, cwd, env, command)
        );
        Ok(!self.host.sh_ok(&script, None)?.contains("KT_GONE"))
    }

    /// Kill session `name` (one round trip). A session that is already gone
    /// is not an error; only failing to run tmux at all is.
    pub fn kill_session(&self, name: &str) -> Result<()> {
        let target = format!("={name}");
        self.host.run(&[TMUX[0], TMUX[1], TMUX[2], "kill-session", "-t", &target], None).map(|_| ())
    }

    /// Run one shared tmux call on the host (one round trip).
    fn run_call(&self, call: &TmuxCall) -> Result<String> {
        if let Some(pause) = call.pause_before {
            std::thread::sleep(pause);
        }
        let mut argv = TMUX.to_vec();
        argv.extend(call.args.iter().map(String::as_str));
        let out = self.host.run_with_stdin(&argv, None, call.stdin.as_deref().map(str::as_bytes))?;
        out.into_result(&format!("[{}] {}", self.host.label(), shell_join(&argv)))
    }

    /// Type literal text into the session; `enter` presses Return afterwards.
    pub fn send_text(&self, name: &str, text: &str, enter: bool) -> Result<()> {
        for call in send_text_calls(name, text, enter) {
            self.run_call(&call)?;
        }
        Ok(())
    }

    /// Send tmux key names (`Enter`, `C-c`, `Escape`, `Up`, ...).
    pub fn send_keys(&self, name: &str, keys: &[&str]) -> Result<()> {
        self.run_call(&send_keys_call(name, keys)).map(|_| ())
    }

    /// Check the foreground pane before submitting plan feedback. Older
    /// sessions predate the marker, so only accept known agents there.
    pub fn agent_running(&self, session: &str) -> Result<bool> {
        let pane = self.host.run_ok(&[TMUX[0], TMUX[1], TMUX[2], "display-message", "-p", "-t", session,
            "#{@kitchen_agent}:#{pane_current_command}"], None)?;
        let (state, cmd) = pane.trim().split_once(':').unwrap_or_default();
        Ok(match state {
            "running" => !matches!(cmd.trim_start_matches('-'), "sh" | "bash" | "zsh" | "fish" | "dash" | "nu" | ""),
            "" => matches!(cmd, "claude" | "opencode" | "node" | "bun"),
            _ => false,
        })
    }

    /// Visible screen (and optionally `scrollback` lines of history) as text.
    pub fn capture(&self, name: &str, scrollback: Option<u32>) -> Result<String> {
        self.run_call(&capture_call(name, scrollback))
    }

    /// The host's clock and every kitchen session's last output, in Unix
    /// seconds, in one round trip. Err when the host can't be reached (ssh
    /// exits 255) or the output doesn't parse; a host with no tmux server
    /// has no sessions (an empty map). Empty output is never read as "no
    /// sessions": that would idle every tab on a dropped link.
    pub fn window_activity(&self) -> Result<(u64, HashMap<String, u64>)> {
        let script = format!("date +%s; tmux -L {SOCKET_NAME} list-windows -a -F '#{{session_name}} #{{window_activity}}' 2>/dev/null; true");
        let out = self.host.sh_ok(&script, None)?;
        parse_window_activity(&out).context("unexpected tmux output")
    }
}

/// `(now, session -> last activity)` from [`Tmux::window_activity`]'s output:
/// the first line is `date +%s`, then `<session> <seconds>` per window. Lines
/// that don't parse are skipped (a session named with spaces isn't ours).
fn parse_window_activity(out: &str) -> Option<(u64, HashMap<String, u64>)> {
    let mut lines = out.lines();
    let now = lines.next()?.trim().parse().ok()?;
    let mut seen = HashMap::new();
    for line in lines {
        let Some((session, secs)) = line.trim().rsplit_once(' ') else { continue };
        let Ok(secs) = secs.parse::<u64>() else { continue };
        let at = seen.entry(session.to_string()).or_insert(secs);
        *at = (*at).max(secs);
    }
    Some((now, seen))
}

/// Shell script behind [`Tmux::new_session_with_setup`].
fn new_session_script(name: &str, cwd: &str, env: &[(String, String)], command: Option<&str>) -> String {
    let t = format!("tmux -L {SOCKET_NAME}");
    let s = shell_quote(name);
    let mut create: Vec<String> =
        ["new-session", "-d", "-s", name, "-c", cwd, "-x", "200", "-y", "50"].iter().map(|x| x.to_string()).collect();
    for (k, v) in env {
        create.push("-e".into());
        create.push(format!("{k}={v}"));
    }
    let options = SESSION_OPTIONS
        .iter()
        .map(|(opt, val)| format!("set-option -t {s} {opt} {val}"))
        .collect::<Vec<_>>()
        .join(" \\; ");
    let mut start = format!("{t} {create} && {t} {options} >/dev/null", create = shell_join(&create));
    if let Some(cmd) = command.filter(|c| !c.trim().is_empty()) {
        // Wait (on the host, 50ms polls) until the pane is non-blank and has
        // been unchanged for 300ms, capped at 8s; then type the command.
        start.push_str(&format!(
            " && {{ last=; stable=0; i=0; while [ $i -lt 160 ]; do \
               cur=$({t} capture-pane -p -t {s}); \
               if [ \"$cur\" = \"$last\" ] && [ -n \"$(printf %s \"$cur\" | tr -d '[:space:]')\" ]; then \
                 stable=$((stable+1)); [ $stable -ge 6 ] && break; else stable=0; fi; \
               last=$cur; i=$((i+1)); sleep 0.05; done; \
             {t} send-keys -t {s} -l {cmd} && {t} send-keys -t {s} Enter; }}",
            cmd = shell_quote(cmd)
        ));
    }
    format!("if ! {t} has-session -t ={s} 2>/dev/null; then {start}; fi")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_window_activity() {
        let (now, seen) = parse_window_activity("1700000100\nkt_w_a 1700000090\nkt_w_b 1700000010\nkt_w_a 1700000095\njunk\nkt_w_c soon\n").unwrap();
        assert_eq!(now, 1700000100);
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!((seen["kt_w_a"], seen["kt_w_b"]), (1700000095, 1700000010), "a session's newest window");
        assert_eq!(parse_window_activity("1700000100\n").unwrap().1.len(), 0, "no tmux server: no sessions");
        assert_eq!(parse_window_activity(""), None, "a dropped link is not \"no sessions\"");
        assert_eq!(parse_window_activity("ssh: oops\nkt_w_a 1\n"), None);
    }

    #[test]
    fn session_lifecycle() {
        if Host::Local.run(&["tmux", "-V"], None).map(|o| !o.ok()).unwrap_or(true) {
            return; // tmux not installed
        }
        let t = Tmux::new(&Host::Local);
        let exists = |name: &str| {
            let target = format!("={name}");
            Host::Local.run(&[TMUX[0], TMUX[1], TMUX[2], "has-session", "-t", &target], None).unwrap().ok()
        };
        let name = session_name("test", &crate::util::new_id());
        let env = vec![("KITCHEN_TEST_VAR".to_string(), "hello-kitchen".to_string())];
        t.new_session_with_setup(&name, "/tmp", &env, Some("echo \"$KITCHEN_TEST_VAR\""), None).unwrap();
        assert!(exists(&name));
        let shows = |line: &str| {
            let mut screen = String::new();
            for _ in 0..40 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                screen = t.capture(&name, None).unwrap();
                if screen.lines().any(|l| l.trim() == line) {
                    return Ok(());
                }
            }
            Err(screen)
        };
        shows("hello-kitchen").unwrap();

        // A live session is left alone; a dead one comes back running the command.
        assert!(t.ensure_session(&name, "/tmp", &env, Some("echo typed-$((40+2))")).unwrap());
        assert!(shows("typed-42").is_err(), "typed into a live session");
        t.kill_session(&name).unwrap();
        assert!(!exists(&name));
        t.kill_session(&name).unwrap(); // already gone: not an error
        assert!(t.ensure_session(&name, "/tmp", &env, Some("echo typed-$((40+2))")).unwrap());
        shows("typed-42").unwrap();
        assert!(!t.ensure_session(&name, "/nonexistent-kitchen-dir", &env, None).unwrap(), "gone worktree");
        t.kill_session(&name).unwrap();

        // Multi-line text arrives as one paste: both lines, the last one once.
        let pasted = session_name("test", &crate::util::new_id());
        t.new_session_with_setup(&pasted, "/tmp", &[], Some("cat"), None).unwrap();
        t.send_text(&pasted, "first-line\nsecond-line", false).unwrap();
        let mut screen = String::new();
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            screen = t.capture(&pasted, None).unwrap();
            if screen.contains("second-line") {
                break;
            }
        }
        t.kill_session(&pasted).unwrap();
        // (cat's own copy of the first line may land after the echo of the second)
        assert!(screen.contains("first-line"), "{screen}");
        assert_eq!(screen.matches("second-line").count(), 1, "{screen}");
    }
}
