//! Developer tools that are never published: the Remote Control labs and rigs, the capture decoders, the headroom measurement and the claude-hud inventory. Each tool's own module says what it does and what it takes.

mod capture;
mod headroom;
mod http1;
mod hud;
mod js;
mod lab;
mod mock_provider;
mod oauth_server;
mod sni_proxy;
mod verify;

use std::process::ExitCode;

const USAGE: &str = "usage: agent-shim-dev <tool> [arguments]

labs:
  rc-self-host-lab up|check|down --dir <lab-dir> [options]
                                   an isolated self-hosted Remote Control lab
  verify-claude-code verify <version> --dir <work-dir> [--keep] | candidates | newest | record <version>...
                                   a Claude Code release against the Remote Control verbs
  claude-hud-inventory <claude-hud checkout> [--check]
                                   what claude-hud configures, against the held inventory
  headroom-measure [options]       what headroom's transforms are worth on local transcripts

rig servers:
  rc-mock-provider [--port <port>] [--token <credential>] [--target bearer|apiKey]
  rc-mcp-oauth-server [--port <port>] [--log <file>]
  rc-sni-proxy

capture decoders:
  decode-http <capture> [--match <text>] [--shape | --contract]
  decode-stream <capture> [stream-id]";

/// The word after `--<name>`.
fn argument<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let flag = format!("--{name}");
    let at = args.iter().position(|arg| *arg == flag)?;
    args.get(at + 1).map(String::as_str)
}

/// The asynchronous runtime the tools that dial or serve TLS run on.
fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the runtime: {error}"))
}

/// A loopback port with nothing listening on it at the moment of asking.
fn free_port() -> Result<u16, String> {
    http1::listen(0)
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|error| error.to_string())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((tool, rest)) = args.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match tool.as_str() {
        "--help" | "-h" | "help" => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        "rc-self-host-lab" => lab::run(rest),
        "verify-claude-code" => verify::run(rest),
        "claude-hud-inventory" => hud::run(rest),
        "headroom-measure" => headroom::run(rest),
        "rc-mock-provider" => mock_provider::run(rest),
        "rc-mcp-oauth-server" => oauth_server::run(rest),
        "rc-sni-proxy" => sni_proxy::run(rest),
        "decode-http" => capture::decode_http(rest),
        "decode-stream" => capture::decode_stream(rest),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
