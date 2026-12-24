//! `kitchenctl` — the public CLI of the kitchen. See `kitchenctl guide`.

mod cli;
mod client;
mod harness;
mod offline;
mod relay;
mod render;

use std::io::BufReader;
use std::process::ExitCode;

use clap::Parser;
use serde_json::{Value, json};

use cli::{Call, Cli};
use client::CallError;

pub const GUIDE: &str = include_str!("guide.md");

const EXIT_API: u8 = 1;
const EXIT_UNREACHABLE: u8 = 3;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let call = match cli.to_call() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("kitchenctl: {e:#}");
            return ExitCode::from(2);
        }
    };
    match call {
        Call::PluginLogs { name, lines } => {
            let path = kitchen_proto::state_dir().join("logs").join("plugins").join(format!("{name}.log"));
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let all: Vec<&str> = text.lines().collect();
                    for l in &all[all.len().saturating_sub(lines)..] {
                        println!("{l}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("kitchenctl: {}: {e}", path.display());
                    ExitCode::from(1)
                }
            }
        }
        Call::Guide => {
            let mut guide = GUIDE.to_string();
            let path = kitchen_proto::state_dir().join("instructions.md");
            match std::fs::read_to_string(&path) {
                Ok(extra) if !extra.trim().is_empty() => {
                    guide.push_str("\n## Personal instructions\n\n");
                    guide.push_str(&extra);
                }
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => eprintln!("{}: {e}", path.display()),
                _ => {}
            }
            if cli.json {
                println!("{}", json!({"topic": "kitchen", "format": "markdown", "content": guide}));
            } else {
                print!("{guide}");
            }
            ExitCode::SUCCESS
        }
        Call::Relay => {
            let socket = cli.socket.clone().unwrap_or_else(kitchen_proto::default_socket_path);
            let stdin = BufReader::new(std::io::stdin());
            match relay::run(&socket, stdin, std::io::stdout()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("kitchenctl __relay: {e:#}");
                    ExitCode::from(EXIT_UNREACHABLE)
                }
            }
        }
        Call::Harness(cmd) => harness::run(&cmd).unwrap_or_else(|e| {
            eprintln!("kitchenctl: {e:#}");
            ExitCode::from(1)
        }),
        Call::ClaudeSession { worktree, reported } => harness::claude_session(&worktree, reported.as_deref()),
        Call::OpencodeSession { worktree, reported } => harness::opencode_session(&worktree, reported.as_deref()),
        Call::OpencodeAnswer { save_session } => harness::opencode_answer(save_session.as_deref()),
        Call::Skip => ExitCode::SUCCESS,
        Call::Api { method, params } => {
            let socket = cli.socket.clone().unwrap_or_else(kitchen_proto::default_socket_path);
            match client::call(&socket, &method, params.clone()) {
                Ok(v) => print_result(&cli, &method, &v),
                Err(CallError::Api(msg)) => {
                    if cli.json {
                        println!("{}", json!({"ok": false, "error": msg}));
                    }
                    eprintln!("kitchenctl: {msg}");
                    ExitCode::from(EXIT_API)
                }
                // The request went out and may have run: never retried offline.
                Err(CallError::Lost(e)) => {
                    eprintln!("kitchenctl: {e:#}");
                    ExitCode::from(EXIT_UNREACHABLE)
                }
                Err(CallError::Unreachable(e)) => {
                    let mirror = kitchen_proto::tabs_mirror_path(&socket);
                    match offline::serve(&method, &params, &kitchen_proto::Caller::from_env(), &mirror, &mut offline::run_tmux) {
                        None => {
                            eprintln!("kitchenctl: {e:#}");
                            ExitCode::from(EXIT_UNREACHABLE)
                        }
                        Some(Ok(v)) => {
                            eprintln!("kitchenctl: the kitchen app isn't reachable; ran this on this host's tmux");
                            print_result(&cli, &method, &v)
                        }
                        Some(Err(msg)) => {
                            eprintln!("kitchenctl: {e:#}");
                            eprintln!("kitchenctl: offline mode: {msg}");
                            ExitCode::from(EXIT_UNREACHABLE)
                        }
                    }
                }
            }
        }
    }
}

/// Print a successful result as JSON or as text; exit 0.
fn print_result(cli: &Cli, method: &str, v: &Value) -> ExitCode {
    if cli.json {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    } else {
        print!("{}", render::render(method, v));
    }
    ExitCode::SUCCESS
}
