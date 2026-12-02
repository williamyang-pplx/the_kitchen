//! The kitchen's tmux server and the commands that drive a tab, as data.
//! The app runs them on the tab's host through `kitchen_core::tmux::Tmux`
//! (over ssh for a devbox); `kitchenctl` runs them on its own host when the
//! app is not reachable. One copy, so both drive a tab the same way.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SESSION_PREFIX: &str = "kt_";

/// The kitchen runs its own tmux server (`tmux -L kitchen`) on every host,
/// isolated from any personal tmux server and its state.
pub const SOCKET_NAME: &str = "kitchen";

/// `tmux -L kitchen` as argv, for building commands.
pub const TMUX: [&str; 3] = ["tmux", "-L", SOCKET_NAME];

/// How long a TUI gets to take in a paste before Return is pressed.
const PASTE_SETTLE: Duration = Duration::from_millis(150);

pub fn session_name(workspace_id: &str, tab_id: &str) -> String {
    format!("{SESSION_PREFIX}{workspace_id}_{tab_id}")
}

/// One `tmux -L kitchen <args>` run: `stdin` is fed to it, and the runner
/// waits `pause_before` first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxCall {
    pub args: Vec<String>,
    pub stdin: Option<String>,
    pub pause_before: Option<Duration>,
}

impl TmuxCall {
    fn new(args: &[&str]) -> Self {
        Self { args: args.iter().map(|a| a.to_string()).collect(), stdin: None, pause_before: None }
    }
}

/// Type literal `text` into `session`; `enter` presses Return afterwards.
/// Multi-line text goes through a fresh paste buffer (one bracketed paste,
/// not N submitted lines), loaded and pasted in one tmux run
/// (`load-buffer -b B - ; paste-buffer -p -d -b B -t S`). Typed text is never
/// chained with `;`: tmux would read a trailing `;` in it as a separator.
pub fn send_text_calls(session: &str, text: &str, enter: bool) -> Vec<TmuxCall> {
    let multi_line = text.contains('\n');
    let mut calls = Vec::new();
    if multi_line {
        let buffer = paste_buffer_name();
        let mut paste = TmuxCall::new(&["load-buffer", "-b", &buffer, "-", ";", "paste-buffer", "-p", "-d", "-b", &buffer, "-t", session]);
        paste.stdin = Some(text.to_string());
        calls.push(paste);
    } else if !text.is_empty() {
        calls.push(TmuxCall::new(&["send-keys", "-t", session, "-l", text]));
    }
    if enter {
        let mut press = TmuxCall::new(&["send-keys", "-t", session, "Enter"]);
        press.pause_before = multi_line.then_some(PASTE_SETTLE);
        calls.push(press);
    }
    calls
}

/// Send tmux key names (`Enter`, `C-c`, `Escape`, `Up`, …).
pub fn send_keys_call(session: &str, keys: &[&str]) -> TmuxCall {
    let mut args = vec!["send-keys", "-t", session];
    args.extend_from_slice(keys);
    TmuxCall::new(&args)
}

/// The visible screen, and `scrollback` lines of history, as text.
pub fn capture_call(session: &str, scrollback: Option<u32>) -> TmuxCall {
    let mut call = TmuxCall::new(&["capture-pane", "-p", "-J", "-t", session]);
    if let Some(n) = scrollback {
        call.args.push("-S".into());
        call.args.push(format!("-{n}"));
    }
    call
}

/// A paste buffer name no other kitchen process is using right now.
fn paste_buffer_name() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("kt-{}-{nanos}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(call: &TmuxCall) -> Vec<&str> {
        call.args.iter().map(String::as_str).collect()
    }

    #[test]
    fn single_line_send_is_literal_keys() {
        let calls = send_text_calls("s", "ls", true);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(args(&calls[0]), ["send-keys", "-t", "s", "-l", "ls"]);
        assert_eq!(args(&calls[1]), ["send-keys", "-t", "s", "Enter"]);
        assert!(calls.iter().all(|c| c.pause_before.is_none() && c.stdin.is_none()));
    }

    #[test]
    fn multi_line_send_is_one_paste() {
        let calls = send_text_calls("s", "a\nb", true);
        assert_eq!(calls.len(), 2, "{calls:?}");
        let paste = args(&calls[0]);
        assert_eq!(paste[..2], ["load-buffer", "-b"]);
        let buffer = paste[2];
        assert!(buffer.starts_with("kt-"), "{buffer}");
        assert_eq!(paste[3..], ["-", ";", "paste-buffer", "-p", "-d", "-b", buffer, "-t", "s"]);
        assert_eq!(calls[0].stdin.as_deref(), Some("a\nb"));
        assert_eq!(args(&calls[1]), ["send-keys", "-t", "s", "Enter"]);
        assert_eq!(calls[1].pause_before, Some(PASTE_SETTLE));
    }

    #[test]
    fn empty_send_with_enter_only_presses_enter() {
        let calls = send_text_calls("s", "", true);
        assert_eq!(calls.len(), 1);
        assert_eq!(args(&calls[0]), ["send-keys", "-t", "s", "Enter"]);
        assert!(send_text_calls("s", "", false).is_empty());
    }

    #[test]
    fn capture_with_scrollback_adds_start_line() {
        assert_eq!(args(&capture_call("s", None)), ["capture-pane", "-p", "-J", "-t", "s"]);
        assert_eq!(args(&capture_call("s", Some(200))), ["capture-pane", "-p", "-J", "-t", "s", "-S", "-200"]);
        assert_eq!(args(&send_keys_call("s", &["C-c", "Up"])), ["send-keys", "-t", "s", "C-c", "Up"]);
    }

    #[test]
    fn session_name_format() {
        assert_eq!(session_name("w", "t"), "kt_w_t");
    }
}
