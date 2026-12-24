//! Google sign-in for Earth Engine, as an installed app (RFC 8252): the person signs in on
//! Google's page in their own browser; the program gets a code back on a one-time local address,
//! proven with PKCE, and exchanges it for tokens.
//!
//! What is kept, and where: the refresh token and the chosen Cloud project, in the system's
//! credential store (Windows Credential Manager, macOS Keychain, the kernel keyring on Linux,
//! which is emptied at a restart), never in a file. Access tokens live in memory for their
//! hour. The scope is `earthengine.readonly` (plus `openid email` to show who is signed in):
//! enough to read pixels, not to write or delete anything in the person's Earth Engine assets.
//!
//! A program that already has a sign-in lends it instead (`lend`): the Python package does so
//! with the one `earthengine authenticate` makes. Nothing of it is kept here.
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use snowmappy_core::Res;

const SERVICE: &str = "SnowMapPy Earth Engine";
const EARTH_ENGINE: &str = "https://www.googleapis.com/auth/earthengine.readonly";
const AUTH: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const REVOKE: &str = "https://oauth2.googleapis.com/revoke";
const NO_PROJECT: &str = "no Cloud project is chosen for the Earth Engine downloads";

/// The OAuth client of this build. For an installed app the "secret" is not secret (Google's
/// own words); it is still taken from the build's environment rather than the source.
pub(crate) fn client() -> Res<(String, String)> {
    let get = |name: &str, built: Option<&'static str>| std::env::var(name).ok().or(built.map(str::to_owned)).filter(|v| !v.is_empty());
    match (get("SNOWMAPPY_OAUTH_CLIENT_ID", option_env!("SNOWMAPPY_OAUTH_CLIENT_ID")), get("SNOWMAPPY_OAUTH_CLIENT_SECRET", option_env!("SNOWMAPPY_OAUTH_CLIENT_SECRET"))) {
        (Some(id), Some(secret)) => Ok((id, secret)),
        _ => Err("this build of SnowMapPy has no Google sign-in, so it cannot download from Earth Engine (SNOWMAPPY_OAUTH_CLIENT_ID or SNOWMAPPY_OAUTH_CLIENT_SECRET is missing or empty): runs can read inputs saved on disk instead".into()),
    }
}

/// The sign-in of the program around this one.
pub trait Lender: Send + Sync {
    /// The sign-in as it is now: its Cloud project, if one is chosen, and its tokens. None when
    /// no one is signed in. Sends no request.
    fn sign_in(&self) -> Res<Option<(Option<String>, Box<dyn Tokens>)>>;
}

static LENDER: OnceLock<Box<dyn Lender>> = OnceLock::new();

/// Use this sign-in for the life of the process, in place of the one kept here.
pub fn lend(lender: Box<dyn Lender>) {
    let _ = LENDER.set(lender);
}

/// Whether the sign-in is another program's.
pub fn lent() -> bool {
    LENDER.get().is_some()
}

/// Whether someone can be signed in here at all.
pub fn configured() -> bool {
    lent() || client().is_ok()
}

/// The project and the tokens the requests of this process go out with.
pub(crate) fn account() -> Res<(String, Box<dyn Tokens>)> {
    let Some(lender) = LENDER.get() else {
        client()?; // a build without the sign-in says so before anything else
        return Ok((project()?, Box::new(Account::default())));
    };
    let (project, tokens) = lender.sign_in()?.ok_or("not signed in to Earth Engine")?;
    Ok((project.ok_or(NO_PROJECT)?, tokens))
}

fn entry(name: &str) -> Res<keyring::Entry> {
    Ok(keyring::Entry::new(SERVICE, name)?)
}

fn stored(name: &str) -> Res<Option<String>> {
    match entry(name)?.get_password() {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("cannot read the system's credential store: {e}").into()),
    }
}

/// Who is signed in and which project their requests go to. Nothing secret.
pub fn status() -> Res<Value> {
    if let Some(lender) = LENDER.get() {
        let held = lender.sign_in()?;
        return Ok(json!({"configured": true, "signed_in": held.is_some(), "email": null, "project": held.and_then(|(project, _)| project)}));
    }
    let account: Value = stored("account")?.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    let signed_in = stored("refresh")?.is_some();
    Ok(json!({
        "configured": configured(),
        "signed_in": signed_in,
        "email": if signed_in { account["email"].clone() } else { Value::Null },
        "project": if signed_in { account["project"].clone() } else { Value::Null },
    }))
}

/// The Cloud project requests are made under. Kept with the account, never in a run folder.
pub fn set_project(project: &str) -> Res<()> {
    let ok = !project.is_empty() && project.len() <= 63 && project.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !ok {
        return Err("a Cloud project id has lowercase letters, digits and dashes only, like my-snow-project".into());
    }
    let mut account: Value = stored("account")?.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    account["project"] = json!(project);
    Ok(entry("account")?.set_password(&account.to_string())?)
}

pub fn project() -> Res<String> {
    let account: Value = stored("account")?.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    account["project"].as_str().map(str::to_owned).ok_or_else(|| NO_PROJECT.into())
}

/// Sign in: opens Google's page through `open` (the caller passes the system browser), waits for
/// the answer on a one-time local address, and stores the refresh token. `cancel` stops the wait.
pub fn sign_in(open: impl Fn(&str) -> Res<()>, cancel: &AtomicBool) -> Res<Value> {
    let (id, secret) = client()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let redirect = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let random = |n: usize| -> Res<String> {
        let mut b = vec![0u8; n];
        getrandom::fill(&mut b).map_err(|e| e.to_string())?;
        Ok(B64.encode(b))
    };
    let (verifier, state) = (random(48)?, random(24)?);
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    let url = format!(
        "{AUTH}?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={challenge}&code_challenge_method=S256&state={state}&access_type=offline&prompt=consent",
        enc(&id), enc(&redirect), enc(&format!("openid email {EARTH_ENGINE}"))
    );
    open(&url)?;

    let deadline = Instant::now() + Duration::from_secs(600);
    let query = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("sign-in cancelled".into());
        }
        if Instant::now() > deadline {
            return Err("sign-in took more than 10 minutes: try again".into());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let line = request.lines().next().unwrap_or("");
                let Some(q) = line.strip_prefix("GET /?").and_then(|r| r.split(' ').next()) else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    continue; // a favicon or another tab: keep waiting
                };
                let q = q.to_owned();
                let ok = param(&q, "code").is_some() && param(&q, "state").as_deref() == Some(state.as_str());
                let page = if ok { "Signed in. You can close this tab and go back to SnowMapPy." } else { "Sign-in did not complete. Go back to SnowMapPy and try again." };
                let body = format!("<!doctype html><meta charset=utf-8><title>SnowMapPy</title><body style=\"font:16px system-ui;margin:3em\">{page}</body>");
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                break q;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(e.into()),
        }
    };
    if param(&query, "state").as_deref() != Some(state.as_str()) {
        return Err("the answer to the sign-in did not come from this request; nothing was stored".into());
    }
    let code = param(&query, "code").ok_or_else(|| refusal(&param(&query, "error").unwrap_or_default()))?;
    let answer = post_form(TOKEN, &[("code", &code), ("client_id", &id), ("client_secret", &secret), ("redirect_uri", &redirect), ("grant_type", "authorization_code"), ("code_verifier", &verifier)])?;
    let refresh = answer["refresh_token"].as_str().ok_or("Google gave no refresh token")?;
    if !granted(&answer) {
        return Err("SnowMapPy was not given access to Earth Engine, so you are not signed in: try again, and tick the Earth Engine box on Google's page".into());
    }
    let email = answer["id_token"].as_str().and_then(|t| t.split('.').nth(1)).and_then(|p| B64.decode(p.trim_end_matches('=')).ok()).and_then(|j| serde_json::from_slice::<Value>(&j).ok()).map(|c| c["email"].clone()).unwrap_or(Value::Null);
    entry("refresh")?.set_password(refresh)?;
    let mut account: Value = stored("account")?.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    account["email"] = email;
    entry("account")?.set_password(&account.to_string())?;
    status()
}

/// Whether the person gave access to Earth Engine: Google's page can show a box for it, which may
/// be left empty. An answer that lists no scopes gives all that were asked for.
fn granted(answer: &Value) -> bool {
    answer["scope"].as_str().is_none_or(|given| given.split(' ').any(|scope| scope == EARTH_ENGINE))
}

/// Why Google's page sent the person back without a code, in words.
fn refusal(error: &str) -> String {
    match error {
        "access_denied" => "the sign-in was cancelled on Google's page".into(),
        "admin_policy_enforced" => "the administrator of this Google account does not allow SnowMapPy: ask them, or sign in with another account".into(),
        error => format!("Google refused the sign-in: {error}"),
    }
}

/// Sign out: Google forgets the grant, and this computer forgets the token. The project choice stays.
pub fn sign_out() -> Res<()> {
    if let Some(refresh) = stored("refresh")? {
        let _ = post_form(REVOKE, &[("token", &refresh)]); // offline: still forget it here
        entry("refresh")?.delete_credential()?;
    }
    Ok(())
}

/// Hands out access tokens, refreshing them from the stored refresh token when they are near
/// their end. One per process; the worker of a run has its own.
pub trait Tokens: Send + Sync {
    fn token(&self) -> Res<String>;
    /// The last token was refused: forget it.
    fn expire(&self);
}

/// What a refused refresh says: Google ends a sign-in when it is withdrawn, and after 7 days for
/// a client still in testing. The stored token stays (a new sign-in replaces it).
pub const SIGN_IN_ENDED: &str = "the Earth Engine sign-in has ended: sign in again, then resume the run";

#[derive(Default)]
pub struct Account(Mutex<Option<(String, Instant)>>);

impl Tokens for Account {
    fn token(&self) -> Res<String> {
        let mut held = self.0.lock().unwrap();
        if let Some((token, until)) = held.as_ref()
            && Instant::now() < *until
        {
            return Ok(token.clone());
        }
        let (id, secret) = client()?;
        let refresh = stored("refresh")?.ok_or("not signed in to Earth Engine")?;
        let answer = post_form(TOKEN, &[("refresh_token", &refresh), ("client_id", &id), ("client_secret", &secret), ("grant_type", "refresh_token")])
            .map_err(|e| if e.to_string().contains("invalid_grant") { SIGN_IN_ENDED.into() } else { e })?;
        let token = answer["access_token"].as_str().ok_or("Google gave no access token")?.to_owned();
        let life = answer["expires_in"].as_u64().unwrap_or(3600).saturating_sub(300);
        *held = Some((token.clone(), Instant::now() + Duration::from_secs(life)));
        Ok(token)
    }
    fn expire(&self) {
        *self.0.lock().unwrap() = None;
    }
}

/// A form to Google's sign-in service, tried again over a short loss of connection (1, 2, 4, 8 s).
fn post_form(url: &str, form: &[(&str, &str)]) -> Res<Value> {
    for wait in [1, 2, 4, 8, 0] {
        match ureq::post(url).timeout(Duration::from_secs(60)).send_form(form) {
            Ok(r) => return Ok(r.into_json()?),
            // Google's error says what went wrong (invalid_grant and so on); it holds no secret
            Err(ureq::Error::Status(code, r)) if code < 500 || wait == 0 => {
                return Err(format!("Google refused ({code}: {})", r.into_string().unwrap_or_default().chars().take(300).collect::<String>()).into());
            }
            Err(ureq::Error::Transport(e)) if wait == 0 => {
                return Err(format!("cannot reach Google ({}): check the internet connection", e.kind()).into());
            }
            Err(_) => std::thread::sleep(Duration::from_secs(wait)),
        }
    }
    unreachable!()
}

fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| dec(v)))
}

fn dec(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_without_earth_engine_is_not_kept() {
        let all = "openid https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/earthengine.readonly";
        assert!(granted(&json!({"scope": all})));
        assert!(granted(&json!({})), "no list: all that were asked for");
        assert!(!granted(&json!({"scope": "openid https://www.googleapis.com/auth/userinfo.email"})), "the box was left empty");
        assert!(!granted(&json!({"scope": ""})));
    }
}
