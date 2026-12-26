//! The offline readers of what the rig's proxy and the door's capture recorded. Their output can hold credential material: read it, then delete the capture; never paste either anywhere.

pub mod content;
pub mod contract;
pub mod http;
pub mod record;
pub mod stream;
pub mod websocket;

use std::process::ExitCode;

const HTTP_USAGE: &str =
    "usage: agent-shim-dev decode-http PATH-TO-CAPTURE-FILE [--match TEXT] [--shape | --contract]";
const STREAM_USAGE: &str = "usage: agent-shim-dev decode-stream PATH-TO-CAPTURE-FILE [stream-id]";

fn read(file: &str) -> Result<String, String> {
    std::fs::read_to_string(file).map_err(|error| format!("cannot read {file}: {error}"))
}

fn fail(tool: &str, fault: &str) -> ExitCode {
    eprintln!("{tool}: {fault}");
    ExitCode::from(1)
}

fn usage(text: &str) -> ExitCode {
    eprintln!("{text}");
    ExitCode::from(2)
}

/// Prints the HTTP exchanges of a SNI proxy capture. `--match` keeps the exchanges whose request line (method and target) contains TEXT; `--shape` prints each JSON body as its keys and value types instead of its content; `--contract` instead folds every exchange into one entry per endpoint. Credential headers and credential-named JSON fields print as placeholders, but a body is the live protocol's payload and can hold other secrets.
pub fn decode_http(args: &[String]) -> ExitCode {
    let Some(file) = args.first() else {
        return usage(HTTP_USAGE);
    };
    let needle = match args.iter().position(|arg| arg == "--match") {
        Some(at) => match args.get(at + 1) {
            Some(needle) => Some(needle),
            None => return usage(HTTP_USAGE),
        },
        None => None,
    };
    let shape = args.iter().any(|arg| arg == "--shape");
    let contract = args.iter().any(|arg| arg == "--contract");
    if shape && contract {
        return usage(HTTP_USAGE);
    }
    let run = || -> Result<(), String> {
        let records = record::parse_capture(&read(file)?)?;
        let exchanges: Vec<http::Exchange> = http::decode_exchanges(&records)?
            .into_iter()
            .filter(|exchange| needle.is_none_or(|needle| exchange.matches(needle)))
            .collect();
        if contract {
            println!("{}", contract::render(&contract::summarise(&exchanges)?));
        } else {
            for exchange in &exchanges {
                println!("{}", http::render(exchange, shape)?);
            }
        }
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(fault) => fail("decode-http", &fault),
    }
}

/// Prints the websocket frames a front-door capture's recorded streams carried: every stream, or the one with the given id.
pub fn decode_stream(args: &[String]) -> ExitCode {
    let Some(file) = args.first() else {
        return usage(STREAM_USAGE);
    };
    let only = args
        .get(1)
        .map(|id| agent_shim_core::numbers::js_number(id).unwrap_or(f64::NAN));
    match read(file).and_then(|text| stream::render(&text, only)) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(fault) => fail("decode-stream", &fault),
    }
}
