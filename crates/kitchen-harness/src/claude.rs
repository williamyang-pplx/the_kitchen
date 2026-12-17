//! Claude Code's helpers for harnesses/claude/, called through kitchenctl on
//! the tab's host: the agent's session from its transcripts
//! (`~/.claude/projects/<worktree>/<session>.jsonl`), and the Stop hook.
//!
//! The main agent's turn ends (and Stop fires) each time a background
//! subagent reports back, while others still run. The session transcript
//! records each launch (a tool result with `isAsync` and an `agentId`) and
//! each report (a `<task-notification>` with that `<task-id>`); the agent is
//! done when every launch has reported.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::Value;

/// Most transcript bytes searched for the agent's latest reply.
const MODEL_TAIL: u64 = 4_000_000;

/// Claude Code's folder name for a project: the path with every character
/// that is not a letter or digit replaced by `-`.
pub fn project_dir_name(worktree: &str) -> String {
    worktree.trim_end_matches('/').chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// An agent's Claude Code session.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub id: String,
    /// The model of its latest reply (`None`: no reply found).
    pub model: Option<String>,
}

/// The session of the agent working in `worktree`, under `projects`
/// (`~/.claude/projects`): `reported` (the id its Stop hook last reported)
/// if its transcript is there, else the newest. `None` if there is none.
pub fn find_session(projects: &Path, worktree: &str, reported: Option<&str>) -> Option<Session> {
    // Claude Code names the project after the resolved path (/tmp → /private/tmp).
    let mut dir = projects.join(project_dir_name(worktree));
    if !dir.is_dir()
        && let Ok(real) = std::fs::canonicalize(worktree)
    {
        dir = projects.join(project_dir_name(&real.to_string_lossy()));
    }
    let reported = reported.filter(|r| !r.is_empty() && !r.contains('/')).map(|r| dir.join(format!("{r}.jsonl")));
    let path = match reported.filter(|p| p.is_file()) {
        Some(p) => p,
        None => std::fs::read_dir(&dir)
            .ok()?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
            .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())?,
    };
    let id = path.file_stem()?.to_string_lossy().into_owned();
    Some(Session { id, model: latest_model(&tail(&path, MODEL_TAIL).unwrap_or_default()) })
}

/// The last `max` bytes of `path`, as text.
fn tail(path: &Path, max: u64) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(max)))?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The model of the main agent's latest reply in transcript lines.
fn latest_model(transcript: &str) -> Option<String> {
    transcript
        .lines()
        .filter(|l| l.contains("\"type\":\"assistant\""))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["type"] == "assistant" && e["isSidechain"] != true)
        .filter_map(|e| e["message"]["model"].as_str().map(String::from))
        // `<synthetic>`: Claude Code's own messages (API errors).
        .filter(|m| !m.starts_with('<'))
        .last()
}

/// Background subagents launched in `transcript` (JSONL) that have not
/// reported back yet.
pub fn pending_agents(transcript: &str) -> usize {
    let mut launched = HashSet::new();
    let mut reported = HashSet::new();
    for line in transcript.lines() {
        // Cheap filter: most lines are neither.
        if !line.contains("async_launched") && !line.contains("<task-notification>") {
            continue;
        }
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        let r = &e["toolUseResult"];
        if r["isAsync"] == true
            && let Some(id) = r["agentId"].as_str()
        {
            launched.insert(id.to_string());
        }
        for text in strings(&e) {
            for chunk in text.split("<task-notification>").skip(1) {
                if let Some(id) = between(chunk, "<task-id>", "</task-id>")
                    && between(chunk, "<status>", "</status>") != Some("running")
                {
                    reported.insert(id.to_string());
                }
            }
        }
    }
    launched.difference(&reported).count()
}

/// Whether a Stop hook with this stdin should report the agent idle (and so
/// notify): yes unless the transcript shows background subagents still
/// running. Unreadable input reports (better a spare banner than a missed one).
pub fn should_notify_on_stop(hook_input: &str) -> bool {
    let input: Value = serde_json::from_str(hook_input).unwrap_or_default();
    let Some(path) = input["transcript_path"].as_str() else { return true };
    std::fs::read_to_string(path).map_or(true, |t| pending_agents(&t) == 0)
}

/// The `session_id` of a hook's stdin, if it has one.
pub fn session_id(hook_input: &str) -> Option<String> {
    let input: Value = serde_json::from_str(hook_input).ok()?;
    input["session_id"].as_str().filter(|s| !s.is_empty()).map(String::from)
}

/// Every string in `v`, recursively.
fn strings(v: &Value) -> Vec<&str> {
    match v {
        Value::String(s) => vec![s.as_str()],
        Value::Array(a) => a.iter().flat_map(strings).collect(),
        Value::Object(m) => m.values().flat_map(strings).collect(),
        _ => Vec::new(),
    }
}

fn between<'a>(s: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = s.find(open)? + open.len();
    let len = s[start..].find(close)?;
    Some(s[start..start + len].trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn project_dir_matches_claude_code() {
        assert_eq!(project_dir_name("/Users/w/Documents/the_kitchen"), "-Users-w-Documents-the-kitchen");
        assert_eq!(project_dir_name("/home/w/.wt/a.b/"), "-home-w--wt-a-b");
    }

    #[test]
    fn the_session_has_the_latest_real_model() {
        let reply = |model: &str| json!({"type": "assistant", "message": {"model": model, "content": []}}).to_string();
        let sub = json!({"type": "assistant", "isSidechain": true, "message": {"model": "claude-haiku-5-5"}}).to_string();
        let lines = format!("{{\"partial\n{}\n{}\n{}\n{sub}\n", reply("claude-sonnet-5-5"), reply("claude-opus-5-5"), reply("<synthetic>"));
        assert_eq!(latest_model(&lines).as_deref(), Some("claude-opus-5-5"));
        assert_eq!(latest_model("{\"type\":\"user\"}\n"), None);
    }

    #[test]
    fn finds_the_reported_session_then_the_newest() {
        let projects = tempfile::tempdir().unwrap();
        let dir = projects.path().join(project_dir_name("/w/repo"));
        std::fs::create_dir_all(&dir).unwrap();
        let reply = json!({"type": "assistant", "message": {"model": "claude-opus-5-5"}}).to_string();
        std::fs::write(dir.join("old.jsonl"), format!("{reply}\n")).unwrap();
        std::fs::write(dir.join("new.jsonl"), "{\"type\":\"user\"}\n").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(dir.join("new.jsonl")).unwrap().set_modified(later).unwrap();
        let found = |worktree, reported| find_session(projects.path(), worktree, reported);
        assert_eq!(found("/w/repo", Some("old")), Some(Session { id: "old".into(), model: Some("claude-opus-5-5".into()) }));
        assert_eq!(found("/w/repo", Some("gone")).map(|s| s.id), Some("new".into()));
        assert_eq!(found("/w/repo", None), Some(Session { id: "new".into(), model: None }));
        assert_eq!(found("/w/other", None), None);
    }

    fn launch(id: &str) -> String {
        json!({"type": "user", "toolUseResult": {"isAsync": true, "status": "async_launched", "agentId": id}}).to_string()
    }

    fn report(id: &str, status: &str) -> String {
        let text = format!("<task-notification>\n<task-id>{id}</task-id>\n<status>{status}</status>\n</task-notification>");
        json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": text}]}}).to_string()
    }

    #[test]
    fn counts_launches_without_reports() {
        let t = [launch("a1"), launch("a2"), report("a1", "completed")].join("\n");
        assert_eq!(pending_agents(&t), 1);
        let t = [t, report("a2", "failed")].join("\n");
        assert_eq!(pending_agents(&t), 0);
    }

    #[test]
    fn running_status_is_not_a_report() {
        let t = [launch("a1"), report("a1", "running")].join("\n");
        assert_eq!(pending_agents(&t), 1);
    }

    #[test]
    fn background_bash_does_not_hold_back() {
        // Long-lived background commands (dev servers) never report; only agents count.
        let bash = json!({"type": "user", "toolUseResult": {"backgroundTaskId": "b1"}}).to_string();
        assert_eq!(pending_agents(&bash), 0);
    }

    #[test]
    fn reads_session_id() {
        assert_eq!(session_id(r#"{"session_id": "abc-1", "transcript_path": "/x"}"#).as_deref(), Some("abc-1"));
        assert_eq!(session_id(r#"{"session_id": ""}"#), None);
        assert_eq!(session_id("not json"), None);
    }

    #[test]
    fn notifies_when_transcript_is_missing() {
        assert!(should_notify_on_stop("not json"));
        assert!(should_notify_on_stop(r#"{"transcript_path": "/nonexistent/x.jsonl"}"#));
    }

    #[test]
    fn holds_back_while_agents_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, launch("a1")).unwrap();
        let input = json!({"transcript_path": path}).to_string();
        assert!(!should_notify_on_stop(&input));
        std::fs::write(&path, [launch("a1"), report("a1", "completed")].join("\n")).unwrap();
        assert!(should_notify_on_stop(&input));
    }
}
