//! OpenCode's helpers for harnesses/opencode/, called through kitchenctl on
//! the tab's host.

use anyhow::{Result, bail};
use serde_json::Value;

/// From `opencode run --format json` lines (`{type, timestamp, sessionID,
/// part}`): the thread's session (the first non-empty `sessionID`) and the
/// answer, the text of the `text` lines in order (reasoning and tool lines
/// are left out). An `error` line is an error, with its message.
pub fn answer_from_json(lines: &str) -> Result<(Option<String>, String)> {
    let mut session = None;
    let mut texts = Vec::new();
    for line in lines.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        if session.is_none() {
            session = e["sessionID"].as_str().filter(|s| !s.is_empty()).map(String::from);
        }
        match e["type"].as_str() {
            Some("text") => {
                if let Some(t) = e["part"]["text"].as_str() {
                    texts.push(t.trim().to_string());
                }
            }
            Some("error") => {
                let err = &e["error"];
                let msg = err["data"]["message"].as_str().or(err["message"].as_str()).or(err.as_str()).map_or_else(|| err.to_string(), String::from);
                bail!("{msg}");
            }
            _ => {}
        }
    }
    let answer = texts.into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n");
    if answer.is_empty() {
        bail!("OpenCode gave no answer");
    }
    Ok((session, answer))
}

/// The session of the agent in `worktree`, from `opencode session list
/// --format json` (`[{id, directory, updated}]`, newest first): `reported` if
/// it is there, else the newest whose directory is the worktree (the list is
/// per project, and a repo's worktrees share one). Sessions in `skip` (the
/// kitchen's ⌘⇧A threads, which are listed too) never count.
pub fn session_for(list_json: &str, worktree: &str, reported: Option<&str>, skip: &[String]) -> Option<String> {
    let list: Vec<Value> = serde_json::from_str(list_json).ok()?;
    let canon = |p: &str| std::fs::canonicalize(p).map_or_else(|_| p.trim_end_matches('/').to_string(), |c| c.to_string_lossy().into_owned());
    let here = canon(worktree);
    let mut mine: Vec<(&str, i64)> = list
        .iter()
        .filter(|s| s["directory"].as_str().is_some_and(|d| canon(d) == here))
        .filter_map(|s| Some((s["id"].as_str()?, s["updated"].as_i64().unwrap_or(0))))
        .filter(|(id, _)| !skip.iter().any(|s| s == id))
        .collect();
    if let Some(r) = reported.filter(|r| mine.iter().any(|(id, _)| id == r)) {
        return Some(r.to_string());
    }
    mine.sort_by_key(|&(_, updated)| std::cmp::Reverse(updated));
    mine.first().map(|(id, _)| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_answer_is_the_text_parts_in_order() {
        let line = |t: &str, part: Value| json!({"type": t, "timestamp": 1, "sessionID": "ses_f", "part": part}).to_string();
        let lines = [
            json!({"type": "step_start", "timestamp": 1, "sessionID": "", "part": {}}).to_string(),
            line("reasoning", json!({"text": "thinking about it"})),
            line("text", json!({"type": "text", "text": "It caches "})),
            line("tool_use", json!({"tool": "read"})),
            line("text", json!({"type": "text", "text": "the targets."})),
            "not json".to_string(),
        ]
        .join("\n");
        assert_eq!(answer_from_json(&lines).unwrap(), (Some("ses_f".into()), "It caches\n\nthe targets.".into()));
    }

    #[test]
    fn an_error_line_is_an_error() {
        let lines = json!({"type": "error", "sessionID": "", "error": {"name": "ProviderAuthError", "data": {"message": "no key for anthropic"}}}).to_string();
        assert_eq!(answer_from_json(&lines).unwrap_err().to_string(), "no key for anthropic");
        assert!(answer_from_json("").is_err(), "no answer is an error");
    }

    #[test]
    fn session_for_keeps_this_worktrees_sessions() {
        let list = json!([
            {"id": "ses_ask", "updated": 40, "directory": "/r-a"},
            {"id": "ses_b", "updated": 30, "directory": "/r-b"},
            {"id": "ses_a2", "updated": 20, "directory": "/r-a/"},
            {"id": "ses_a1", "updated": 10, "directory": "/r-a"},
        ])
        .to_string();
        let skip = vec!["ses_ask".to_string()];
        assert_eq!(session_for(&list, "/r-a", None, &skip).as_deref(), Some("ses_a2"), "the newest of this worktree's, not a thread");
        assert_eq!(session_for(&list, "/r-a", Some("ses_a1"), &skip).as_deref(), Some("ses_a1"), "the reported one wins");
        assert_eq!(session_for(&list, "/r-a", Some("ses_b"), &skip).as_deref(), Some("ses_a2"), "not another worktree's");
        assert_eq!(session_for(&list, "/r-c", None, &skip), None);
        assert_eq!(session_for("not json", "/r-a", None, &skip), None);
    }
}
