//! One request/response over the kitchen socket.

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use kitchen_proto::{Caller, Request, Response};
use serde_json::Value;

/// Why a call failed: the app answered with an error, nothing could be
/// reached (no request was sent), or the connection broke after the request
/// went out (it may have run).
#[derive(Debug)]
pub enum CallError {
    Api(String),
    /// Connecting to the socket failed: nothing was sent, so offline mode may serve it.
    Unreachable(anyhow::Error),
    /// The request was sent but no answer came back: it may have run, so it is never retried.
    Lost(anyhow::Error),
}

pub fn call(socket: &Path, method: &str, params: Value) -> Result<Value, CallError> {
    let stream = UnixStream::connect(socket)
        .with_context(|| {
            format!(
                "cannot reach the kitchen at {} — is the app running? (on a devbox the relay starts \
                 when the app has a workspace on this host)",
                socket.display()
            )
        })
        .map_err(CallError::Unreachable)?;
    let resp = roundtrip(stream, method, params).map_err(CallError::Lost)?;
    if resp.ok { Ok(resp.result) } else { Err(CallError::Api(resp.error.unwrap_or_else(|| "unknown error".into()))) }
}

fn roundtrip(stream: UnixStream, method: &str, params: Value) -> Result<Response> {
    // Tab creation fetches and builds worktrees; allow it time.
    stream.set_read_timeout(Some(Duration::from_secs(600)))?;
    let req = Request { id: 1, method: method.to_string(), params, caller: Caller::from_env() };
    kitchen_proto::write_line(&stream, &req)?;
    let mut reader = BufReader::new(&stream);
    let mut out = String::new();
    reader.read_line(&mut out).context("read response")?;
    if out.trim().is_empty() {
        anyhow::bail!("the kitchen closed the connection without answering");
    }
    serde_json::from_str(&out).context("parse response")
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn no_socket_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let err = call(&dir.path().join("none.sock"), "system.ping", serde_json::json!({})).unwrap_err();
        assert!(matches!(err, CallError::Unreachable(_)), "{err:?}");
    }

    /// A request that went out and got no answer is `Lost`, never `Unreachable`:
    /// offline mode must not run it a second time.
    #[test]
    fn closed_after_request_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("k.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            line
        });
        let err = call(&sock, "tab.send", serde_json::json!({"text": "hi"})).unwrap_err();
        assert!(server.join().unwrap().contains("tab.send"), "the request went out");
        assert!(matches!(err, CallError::Lost(_)), "{err:?}");
    }
}
