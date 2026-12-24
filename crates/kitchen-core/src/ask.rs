//! ⌘⇧A in the viewer and the plan reviewer: a question about some lines of
//! a file or of the plan, answered next to them, and its follow-ups. A
//! thread is answered read-only by a harness (docs/harnesses.md) on the
//! tab's host, through `kitchenctl harness ask`: the tab's own harness, whose
//! first answer forks the tab agent's session so it has the agent's context,
//! model and tools; or, without an agent tab, the default harness, fresh in
//! the checkout viewed. Follow-ups continue the thread.

use std::collections::HashMap;

use anyhow::{Result, bail};
use rand::Rng;

use crate::bootstrap::kitchenctl_sh;
use crate::db::TabRow;
use crate::host::Host;
use crate::util::shell_quote;

/// Most file context sent with a question, in bytes.
const MAX_CONTEXT: usize = 60_000;

/// Who answers questions, from the app's settings.
#[derive(Debug, Clone)]
pub struct AskSettings {
    /// Answers in tabs without an agent (or whose harness can't ask).
    pub default_harness: String,
    /// The model of a fresh thread, per harness name.
    pub models: HashMap<String, String>,
}

impl AskSettings {
    /// The harness that answers in `tab`, and whether it is the tab's own
    /// (then it forks the tab agent's session).
    fn harness_for(&self, tab: Option<&TabRow>) -> (String, bool) {
        match tab.and_then(|t| t.harness.as_deref()).filter(|h| kitchen_harness::get(h).is_some_and(|h| h.can_ask())) {
            Some(h) => (h.to_string(), true),
            None => (self.default_harness.clone(), false),
        }
    }

    /// Who the UI says answers in `tab`: `agent` ("the agent") when the
    /// tab's own harness forks its session, else the model.
    pub fn answerer(&self, tab: Option<&TabRow>, agent: &str) -> String {
        match self.harness_for(tab) {
            (_, true) => agent.to_string(),
            (h, false) => self.models.get(&h).filter(|m| !m.is_empty()).cloned().unwrap_or(h),
        }
    }
}

/// Where and by whom a question is answered.
#[derive(Debug, Clone)]
pub struct Asker {
    pub host: Host,
    /// The checkout viewed: where a fresh thread runs.
    pub cwd: String,
    pub harness: String,
    /// The tab's worktree, when the tab's own harness answers: kitchenctl
    /// forks the agent's session there, if it finds one.
    pub worktree: Option<String>,
    /// The session the tab last reported (a hint for finding it).
    pub session: Option<String>,
    /// The model of a fresh thread.
    pub model: String,
    /// The thread's own id: its first question creates it.
    pub thread: String,
}

/// What is asked in a thread.
pub enum Prompt<'a> {
    File(Question<'a>),
    Plan(PlanQuestion<'a>),
    /// A follow-up: the thread already has the lines and the context.
    FollowUp(&'a str),
}

impl Asker {
    /// The asker for a question in tab `tab` (on `host`), viewing `cwd`.
    pub fn for_tab(host: Host, tab: Option<&TabRow>, cwd: &str, settings: &AskSettings) -> Asker {
        let (harness, own) = settings.harness_for(tab);
        let tab = tab.filter(|_| own);
        Asker {
            host,
            cwd: cwd.to_string(),
            model: settings.models.get(&harness).cloned().unwrap_or_default(),
            harness,
            worktree: tab.map(|t| t.worktree.clone()),
            session: tab.and_then(|t| t.agent_session.clone()),
            thread: new_session_id(),
        }
    }

    /// `kitchenctl harness ask …` as a shell command on the asker's host.
    fn script(&self, follow_up: bool, close: bool) -> String {
        let mut words = vec![kitchenctl_sh(&self.host), "harness ask".into(), shell_quote(&self.harness), "--thread".into(), shell_quote(&self.thread)];
        if close {
            words.push("--close".into());
        } else if follow_up {
            words.push("--follow-up".into());
        } else {
            if let Some(w) = &self.worktree {
                words.extend(["--worktree".into(), shell_quote(w)]);
                if let Some(s) = &self.session {
                    words.extend(["--session".into(), shell_quote(s)]);
                }
            }
            words.extend(["--model".into(), shell_quote(&self.model)]);
        }
        words.join(" ")
    }
}

/// A random (v4) UUID: the thread id kitchenctl and the harness share
/// (Claude Code's `--session-id` takes one).
fn new_session_id() -> String {
    let mut b: [u8; 16] = rand::rng().random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

/// What the question is about.
pub struct Question<'a> {
    /// The checkout `path` is in (a PR's is not the agent's worktree).
    pub root: &'a str,
    pub path: &'a str,
    /// The asked lines' 1-based numbers (`first == last` for one line).
    pub first: usize,
    pub last: usize,
    /// The lines are removed ones, from the diff base.
    pub base: bool,
    /// The asked lines as shown.
    pub quote: &'a str,
    /// The current file (it is cut down to the lines around the question if large).
    pub source: &'a str,
    pub text: &'a str,
}

pub fn build_prompt(q: &Question) -> String {
    let side = if q.base { " (removed by this change; the numbers are the old file's)" } else { "" };
    question_prompt(
        &format!("A developer reading `{}` (in `{}`) in a code viewer asks a question about {}{side}", q.path, q.root, lines(q.first, q.last)),
        q.quote,
        q.text,
        "You may read other files of the repository if the answer needs them; do not change anything.",
        &format!("File `{}`", q.path),
        q.source,
        q.first,
    )
}

/// A question about lines of the tab's plan.
pub struct PlanQuestion<'a> {
    pub path: &'a str,
    pub first: usize,
    pub last: usize,
    pub quote: &'a str,
    /// The whole plan (cut down around the question if large).
    pub plan: &'a str,
    pub text: &'a str,
}

pub fn build_plan_prompt(q: &PlanQuestion) -> String {
    question_prompt(
        &format!("A developer is reviewing an implementation plan an agent wrote, `{}`, and asks a question about {}", q.path, lines(q.first, q.last)),
        q.quote,
        q.text,
        "If you wrote the plan, say why it says what it says. You may read files of the repository if the answer needs them; do not change anything.",
        &format!("Plan `{}`", q.path),
        q.plan,
        q.first,
    )
}

/// `line 3` or `lines 3–5`.
fn lines(first: usize, last: usize) -> String {
    if last > first { format!("lines {first}–{last}") } else { format!("line {first}") }
}

/// A question's first message: `intro` (who asks about which lines), the
/// asked lines, the question, how to answer (`may_read`: what it may look
/// at), and `doc`'s lines around line `first`, headed `heading`.
fn question_prompt(intro: &str, quote: &str, text: &str, may_read: &str, heading: &str, doc: &str, first: usize) -> String {
    let (from, ctx) = excerpt(doc, first.max(1), MAX_CONTEXT);
    let to = from + ctx.lines().count().saturating_sub(1);
    format!(
        "{intro}:\n\
         ```\n{quote}\n```\n\n\
         Question: {text}\n\n\
         Answer in plain text (no Markdown headings or bold), briefly: a few sentences, \
         or a short code snippet if that answers it best. {may_read}\n\n\
         {heading}, lines {from}–{to}:\n```\n{ctx}\n```\n"
    )
}

/// The lines of `source` around 1-based `line`, at most `max` bytes, and
/// the number of the first.
fn excerpt(source: &str, line: usize, max: usize) -> (usize, String) {
    if source.len() <= max {
        return (1, source.to_string());
    }
    let lines: Vec<&str> = source.lines().collect();
    let at = (line - 1).min(lines.len().saturating_sub(1));
    let (mut a, mut b, mut size) = (at, at, lines.get(at).map_or(0, |l| l.len() + 1));
    loop {
        let mut grew = false;
        for take_before in [true, false] {
            let next = if take_before { a.checked_sub(1) } else { Some(b + 1).filter(|&i| i < lines.len()) };
            if let Some(i) = next.filter(|&i| size + lines[i].len() + 1 <= max) {
                size += lines[i].len() + 1;
                if take_before { a = i } else { b = i }
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    (a + 1, lines.get(a..=b).unwrap_or_default().join("\n"))
}

/// Ask in `asker`'s thread. Blocking.
pub fn ask(asker: &Asker, prompt: &Prompt) -> Result<String> {
    let (text, follow_up) = match prompt {
        Prompt::File(q) => (build_prompt(q), false),
        Prompt::Plan(q) => (build_plan_prompt(q), false),
        Prompt::FollowUp(t) => (t.to_string(), true),
    };
    let script = asker.script(follow_up, false);
    let out = asker.host.run_with_stdin(&["sh", "-c", &script], Some(&asker.cwd), Some(text.as_bytes()))?;
    if !out.ok() && out.stderr.contains("unrecognized subcommand") {
        bail!("kitchenctl on {} is too old for ⌘⇧A: build it with scripts/build-cli-linux.sh", asker.host.label());
    }
    Ok(out.into_result(&format!("{} ask", asker.harness))?.trim().to_string())
}

/// Forget the thread (its transcript, its files). Blocking.
pub fn close(asker: &Asker) {
    let _ = asker.host.run_with_stdin(&["sh", "-c", &asker.script(false, true)], None, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_quotes_the_lines_and_the_file() {
        let src = "fn a() {}\nfn b() {}\n";
        let q = Question { root: "/w", path: "x.rs", first: 2, last: 2, base: false, quote: "fn b() {}", source: src, text: "what is b?" };
        let p = build_prompt(&q);
        assert!(p.contains("reading `x.rs` (in `/w`)"), "{p}");
        assert!(p.contains("about line 2:\n```\nfn b() {}\n```"), "{p}");
        assert!(p.contains("Question: what is b?"));
        assert!(p.contains("File `x.rs`, lines 1–2:"));
        let q = Question { first: 1, last: 2, base: true, ..q };
        assert!(build_prompt(&q).contains("lines 1–2 (removed by this change"));
    }

    #[test]
    fn plan_prompt_carries_the_plan() {
        let plan = "# Plan\n## F1 cache\n";
        let q = PlanQuestion { path: "/w/.kitchen/plan.md", first: 2, last: 2, quote: "## F1 cache", plan, text: "why?" };
        let p = build_plan_prompt(&q);
        assert!(p.contains("about line 2:\n```\n## F1 cache\n```"), "{p}");
        assert!(p.contains("Plan `/w/.kitchen/plan.md`, lines 1–2:"));
    }

    fn settings() -> AskSettings {
        AskSettings { default_harness: "claude".into(), models: HashMap::from([("claude".to_string(), "sonnet".to_string())]) }
    }

    #[test]
    fn an_agent_tab_forks_its_session_and_a_tabless_ask_starts_fresh() {
        let tab = TabRow { id: "t".into(), workspace_id: "w".into(), title: "t".into(), worktree: "/w t".into(), branch: None, tmux_session: "t".into(), position: 0, harness: Some("claude".into()), local_base: None, agent_session: Some("0b7e-41".into()) };
        let a = Asker::for_tab(Host::Local, Some(&tab), "/pr", &settings());
        assert_eq!((a.harness.as_str(), a.cwd.as_str(), a.worktree.as_deref(), a.session.as_deref()), ("claude", "/pr", Some("/w t"), Some("0b7e-41")));
        let first = a.script(false, false);
        assert!(first.ends_with(&format!("harness ask claude --thread {} --worktree '/w t' --session 0b7e-41 --model sonnet", a.thread)), "{first}");
        assert!(a.script(true, false).ends_with("--follow-up"));
        assert!(a.script(false, true).ends_with("--close"));
        assert_eq!(settings().answerer(Some(&tab), "the agent"), "the agent");

        // No agent in the tab, or no tab: the default harness, fresh, with its model.
        let shell = TabRow { harness: None, ..tab };
        for t in [Some(&shell), None] {
            let a = Asker::for_tab(Host::Local, t, "/pr", &settings());
            assert_eq!((a.worktree.as_deref(), a.session.as_deref(), a.model.as_str()), (None, None, "sonnet"));
            assert!(!a.script(false, false).contains("--worktree"));
            assert_eq!(settings().answerer(t, "the agent"), "sonnet");
        }
    }

    #[test]
    fn session_ids_are_v4_uuids() {
        let id = new_session_id();
        let parts: Vec<usize> = id.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12], "{id}");
        assert!(id.as_bytes()[14] == b'4' && b"89ab".contains(&id.as_bytes()[19]), "{id}");
        assert_ne!(id, new_session_id());
    }

    #[test]
    fn large_files_are_cut_around_the_line() {
        let src: String = (1..=100).map(|i| format!("line{i:03}\n")).collect();
        // 8 bytes a line: 5 lines fit in 40 bytes.
        assert_eq!(excerpt(&src, 50, 40), (48, "line048\nline049\nline050\nline051\nline052".into()));
        assert_eq!(excerpt(&src, 1, 24), (1, "line001\nline002\nline003".into()));
        assert_eq!(excerpt(&src, 100, 24), (98, "line098\nline099\nline100".into()));
        assert_eq!(excerpt("short", 1, 40), (1, "short".into()));
    }
}
