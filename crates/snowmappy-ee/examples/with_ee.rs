//! Development tool: runs a command (the reference, to compare its downloads with ours) under
//! the account signed in to SnowMapPy. The command gets a fresh access token and the project in
//! its environment (SNOWMAPPY_EE_TOKEN, SNOWMAPPY_EE_PROJECT); its output goes to LOG with both
//! taken out. Nothing is written anywhere else.
//! `cargo run --example with_ee -- LOG COMMAND ARGS...`
use std::process::Command;

use snowmappy_ee::auth::{self, Tokens};

fn main() -> snowmappy_core::Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (log, cmd) = args.split_first().ok_or("with_ee LOG COMMAND ARGS...")?;
    let (program, rest) = cmd.split_first().ok_or("with_ee LOG COMMAND ARGS...")?;
    let (project, token) = (auth::project()?, auth::Account::default().token()?);
    let out = Command::new(program).args(rest).env("SNOWMAPPY_EE_TOKEN", &token).env("SNOWMAPPY_EE_PROJECT", &project).output()?;
    let text = format!("{}\n--- stderr\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    std::fs::write(log, text.replace(&token, "<token>").replace(&project, "<project>"))?;
    println!("exit {:?}", out.status.code());
    Ok(())
}
