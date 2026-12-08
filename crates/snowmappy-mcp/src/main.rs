//! The MCP server as a program of its own, installed next to the desktop app (see `lib.rs`).
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match std::env::current_exe().map_err(Into::into).and_then(|me| snowmappy_mcp::run(&args, vec![me.into()])) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // stdout belongs to the protocol: problems go to stderr
            eprintln!("snowmappy-mcp: {e}");
            ExitCode::FAILURE
        }
    }
}
