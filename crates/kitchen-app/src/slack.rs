//! One local Claude command per permalink. Only the transport identifies a remote host.
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail, ensure};
use kitchen_core::host::Host;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::plugins::jobs::{self, JobSpec};
use crate::engine::Engine;
use crate::relay::host_still_used;

static LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://(?:perplexityai|perplexity\.enterprise)\.slack\.com/archives/([CGD][A-Z0-9]{8,19})/p([0-9]{10})([0-9]{6})/?(?:\?([a-zA-Z0-9_.%=&-]+))?$").unwrap()
});
static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{10}\.[0-9]{6}$").unwrap());

// Reply permalinks have the reply in the path and the parent in thread_ts.
// Never interpolate anything else from the URL into the command.
fn thread(url: &str) -> Result<(&str, String)> {
    let parts = LINK.captures(url).context("expected a Perplexity Slack message permalink")?;
    let channel = parts.get(1).unwrap().as_str();
    let mut parent = None;
    if let Some(query) = parts.get(4) {
        for pair in query.as_str().split('&') {
            let (key, value) = pair.split_once('=').context("invalid Slack link parameter")?;
            match key {
                "thread_ts" => {
                    ensure!(parent.is_none() && TIMESTAMP.is_match(value), "invalid Slack parent timestamp");
                    parent = Some(value.to_owned());
                }
                "cid" => ensure!(value == channel, "Slack channel mismatch"),
                _ => {}
            }
        }
    }
    Ok((channel, parent.unwrap_or_else(|| format!("{}.{}", &parts[2], &parts[3]))))
}

pub fn read_thread(engine: &Engine, relay: Option<&str>, params: Value) -> Result<Value> {
    let settings = engine.settings();
    ensure!(settings.slack_read_enabled, "Slack reads are disabled (slack_read_enabled on the Mac)");
    // A relay can outlive its last workspace until the SSH connection drops.
    if let Some(alias) = relay {
        ensure!(host_still_used(engine, alias), "open a Kitchen workspace on this devbox to read Slack threads");
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        url: String,
    }
    let req: Request = serde_json::from_value(params).context("expected a Slack URL")?;
    let (channel, ts) = thread(&req.url)?;
    let plugin = Path::new(&settings.dotfiles_local).join("skills/helpers/read-slack-thread/mod");
    ensure!(plugin.join("hooks/register.js").is_file(), "update dotfiles on the Mac to install the Slack reader");
    let plugin = plugin.to_str().context("invalid dotfiles path")?;
    // Use a fixed local cwd, no repo settings, and no built-in tools. An empty
    // --mcp-config asks print mode to wait for MCP startup before the command.
    // A local command skips UserPromptSubmit. Block ordinary prompts if the
    // mod fails to load, rather than asking a model to interpret the command.
    let options = json!({
        "enabledPlugins": {"slack@claude-plugins-official": true},
        "hooks": {"UserPromptSubmit": [{"hooks": [{"type":"command", "command":"exit 2", "onFailure":"block"}]}]}
    }).to_string();
    let argv = [
        "claude", "-p", "--output-format", "json", "--no-session-persistence",
        "--setting-sources", "", "--settings", &options,
        "--plugin-dir", plugin, "--mcp-config", r#"{"mcpServers":{}}"#,
        "--permission-mode", "dontAsk", "--tools", "", "--allowedTools", "mcp__plugin_slack_slack__slack_read_thread",
        "--", &format!("/kitchen-slack-read {channel} {ts}"),
    ];
    let output = jobs::run(&JobSpec {
        host: Host::Local,
        argv: argv.into_iter().map(String::from).collect(),
        cwd: Some(plugin.into()),
        stdin: None,
        timeout: jobs::DEFAULT_TIMEOUT,
    });
    ensure!(!output.timed_out, "Slack read timed out");
    ensure!(output.code == 0, "Claude Code failed on the Mac; check installation and /mcp");
    decode(&output.stdout, channel, &ts)
}

fn decode(stdout: &str, channel: &str, ts: &str) -> Result<Value> {
    let answer: Value = serde_json::from_str(stdout).context("invalid Claude Code response")?;
    ensure!(answer["is_error"] == false && answer["local_command"] == "custom" && answer["num_turns"] == 0, "Claude did not run the local Slack command");
    let result = answer["result"].as_str().and_then(|s| s.strip_prefix("kitchen-slack-reader: ")).context("missing Slack reader result")?;
    match result {
        "SLACK_UNAVAILABLE" => bail!("Slack unavailable; check the official Slack plugin and reconnect via /mcp in Claude Code on the Mac"),
        "SLACK_ERROR" => bail!("Slack rejected the read; check thread access or rate limits"),
        "UNSUPPORTED_RESULT" => bail!("Slack did not return a text thread"),
        _ => {}
    }
    let data: Value = serde_json::from_str(result).context("invalid Slack reader result")?;
    ensure!(data["channel_id"] == channel && data["message_ts"] == ts, "Slack reader returned a different thread");
    let content = data["content"].as_array().context("missing Slack content")?;
    ensure!(!content.is_empty() && content.iter().all(|b| b.as_str().is_some_and(|s| !s.is_empty())), "invalid Slack content");
    Ok(json!({"channel_id":channel, "message_ts":ts, "content":content, "complete":data["complete"].as_bool()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://perplexityai.slack.com/archives/C01234567/p1700000000000001";

    #[test]
    fn uses_parent_timestamp_without_rounding() {
        assert_eq!(thread(URL).unwrap(), ("C01234567", "1700000000.000001".into()));
        let reply = format!("{}?thread_ts=1699999999.000002&cid=C01234567", URL.replace("perplexityai", "perplexity.enterprise"));
        assert_eq!(thread(&reply).unwrap(), ("C01234567", "1699999999.000002".into()));
        assert!(thread(&URL.replace("perplexityai", "other")).is_err());
        for extra in ["\n/send", "?cid=C99999999", "?thread_ts=invalid", "?thread_ts=1699999999.000002&thread_ts=1700000000.000001"] {
            assert!(thread(&format!("{URL}{extra}")).is_err());
        }
    }

    #[test]
    fn remote_access_tracks_open_workspaces() {
        use kitchen_core::db::{Db, WorkspaceRow};
        let db = Db::open_in_memory().unwrap();
        db.insert_workspace(&WorkspaceRow {
            id: "w".into(), name: "repo".into(), host: "new-box".into(), repo_path: "/repo".into(),
            github_slug: None, default_branch: None, position: 0, pinned: false, service: false,
        }).unwrap();
        let settings = toml::from_str("slack_read_enabled = true").unwrap();
        let engine = Engine::with_settings(egui::Context::default(), db, settings, Default::default()).unwrap();
        // An invalid link exercises authorization without starting Claude.
        let check = |relay| read_thread(&engine, relay, json!({"url":"invalid"})).unwrap_err().to_string();
        assert!(check(None).contains("permalink"));
        assert!(check(Some("new-box")).contains("permalink"));
        assert!(check(Some("other-box")).contains("open a Kitchen workspace"));
        engine.close_workspace("w").unwrap();
        assert!(check(Some("new-box")).contains("open a Kitchen workspace"));
    }

    #[test]
    fn rejects_inference_and_wrong_threads_and_preserves_blocks() {
        let thread = json!({"channel_id":"C01234567", "message_ts":"1700000000.000001", "content":["root\nλ", "reply"], "complete":null});
        let mut answer = json!({"is_error":false, "num_turns":0, "local_command":"custom", "result":format!("kitchen-slack-reader: {thread}")});
        let parse = |a: &Value| decode(&a.to_string(), "C01234567", "1700000000.000001");
        assert_eq!(parse(&answer).unwrap(), thread);
        assert!(decode(&answer.to_string(), "C01234567", "1700000000.000002").is_err());
        answer["num_turns"] = json!(1);
        assert!(parse(&answer).is_err());
        answer["num_turns"] = json!(0);
        answer["result"] = json!("kitchen-slack-reader: SLACK_UNAVAILABLE");
        assert!(parse(&answer).unwrap_err().to_string().contains("/mcp"));
    }
}
