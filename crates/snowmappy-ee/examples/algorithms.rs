//! Development tool: saves Earth Engine's list of functions and their argument types (public API
//! metadata) under the signed-in account, so request bodies can be checked offline against the
//! Python client's. `cargo run --example algorithms -- OUT.json`
use snowmappy_ee::auth::{self, Tokens};

fn main() -> snowmappy_core::Res<()> {
    let out = std::env::args().nth(1).ok_or("give the file to write")?;
    let project = auth::project()?;
    let token = auth::Account::default().token()?;
    let url = format!("https://earthengine.googleapis.com/v1/projects/{project}/algorithms");
    let body = ureq::get(&url).set("Authorization", &format!("Bearer {token}")).call().map_err(|e| e.to_string().replace(&project, "<project>"))?.into_string()?;
    std::fs::write(&out, body.replace(&project, "<project>"))?;
    println!("saved {} bytes", body.len());
    Ok(())
}
