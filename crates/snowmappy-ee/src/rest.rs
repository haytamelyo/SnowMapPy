//! Calls to the Earth Engine REST API: `value:compute` and `image:computePixels`, with
//! retries and a ceiling on requests in flight that adapts to the project's quota.
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use snowmappy_core::Res;

use crate::auth::Tokens;
use crate::web;

/// The project's default quota is 40 requests in flight (Earth Engine quotas, read 2026-12-08);
/// staying under it leaves room for the person's other work.
const MAX_IN_FLIGHT: usize = 24;
const START_IN_FLIGHT: usize = 12;
/// Retries of one request, waiting 0.5 s, 1 s, 2 s ... plus a random part (as xee does).
const RETRIES: u32 = 7;

/// Whether an address is a port of this computer: http://127.0.0.1:8080/v1, and not
/// http://127.0.0.1:80@example.org/v1, which is another computer's.
fn here(url: &str) -> bool {
    url.strip_prefix("http://127.0.0.1:").and_then(|rest| rest.split('/').next()).is_some_and(|port| port.parse::<u16>().is_ok())
}

pub struct Client {
    base: String,
    project: String,
    tokens: Box<dyn Tokens>,
    gate: Mutex<(usize, usize, usize)>, // in flight, ceiling, successes since the last change
    freed: Condvar,
}

impl Client {
    /// `base` is the API root; only Google's, or a local test server, is accepted.
    pub fn new(project: &str, tokens: Box<dyn Tokens>) -> Res<Client> {
        let base = match std::env::var("SNOWMAPPY_EE_URL") {
            // a test server on this computer; tokens are never sent anywhere else
            Ok(url) if here(&url) => url,
            Ok(_) => return Err("SNOWMAPPY_EE_URL may only point to a test server on 127.0.0.1".into()),
            Err(_) => "https://earthengine-highvolume.googleapis.com/v1".into(),
        };
        Client::at(&base, project, tokens)
    }

    /// A client of the API at `base`: Google's, or a test server on 127.0.0.1.
    pub fn at(base: &str, project: &str, tokens: Box<dyn Tokens>) -> Res<Client> {
        if !(base.starts_with("https://earthengine") || here(base)) {
            return Err("Earth Engine requests go to Google or to a test server on 127.0.0.1 only".into());
        }
        Ok(Client { base: base.to_owned(), project: project.to_owned(), tokens, gate: Mutex::new((0, START_IN_FLIGHT, 0)), freed: Condvar::new() })
    }

    /// The same text with the project id taken out, and the project number Google's messages
    /// sometimes give ("project 123456789012", "?project=123456789012", "projects/123456789012",
    /// "consumer 'project_number:123456789012'"): every error goes through here before it is
    /// shown, logged or written to a job folder.
    pub fn redact(&self, text: &str) -> String {
        let text = if self.project.is_empty() { text.to_owned() } else { text.replace(&self.project, "<project>") };
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(i) = rest.find(|c: char| c.is_ascii_digit()) {
            let n = rest[i..].find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len() - i);
            let mut from = i.saturating_sub(20);
            while !rest.is_char_boundary(from) {
                from -= 1;
            }
            let before = rest[from..i].to_ascii_lowercase();
            let before = before.trim_end_matches([' ', '=', ':', '/', '\'', '"', '#']);
            let named = ["project", "projects", "project_number", "project number"].iter().any(|p| before.ends_with(p));
            out.push_str(&rest[..i]);
            out.push_str(if named && n >= 6 { "<project>" } else { &rest[i..i + n] });
            rest = &rest[i + n..];
        }
        out.push_str(rest);
        out
    }

    pub fn value(&self, expression: Value) -> Res<Value> {
        let answer = self.post("value:compute", &json!({"expression": expression}))?;
        Ok(serde_json::from_slice::<Value>(&answer)?["result"].take())
    }

    /// `format`: "NPY", or "GEO_TIFF", which Earth Engine compresses.
    pub fn pixels(&self, expression: Value, grid: Value, bands: Option<&[&str]>, format: &str) -> Res<Vec<u8>> {
        let mut body = json!({"expression": expression, "fileFormat": format, "grid": grid});
        if let Some(b) = bands {
            body["bandIds"] = json!(b);
        }
        self.post("image:computePixels", &body)
    }

    fn post(&self, method: &str, body: &Value) -> Res<Vec<u8>> {
        let url = format!("{}/projects/{}/{method}", self.base, self.project);
        let body = body.to_string();
        let mut refused = false;
        for attempt in 0..=RETRIES {
            let sent = loop {
                self.enter();
                let token = match self.tokens.token() {
                    Ok(t) => t,
                    Err(e) => {
                        self.leave(false);
                        return Err(e);
                    }
                };
                let sent = web::post(&url)
                    .timeout(Duration::from_secs(300))
                    .set("Authorization", &format!("Bearer {token}"))
                    // the project that is checked and charged: without it, the one the sign-in's
                    // client belongs to, whatever the address says
                    .set("X-Goog-User-Project", &self.project)
                    .set("Content-Type", "application/json")
                    .send_string(&body);
                if refused || !matches!(sent, Err(ureq::Error::Status(401, _))) {
                    break sent;
                }
                self.leave(false);
                refused = true; // an access token past its time: at once with a new one, and only one
                self.tokens.expire();
            };
            let (retry, message) = match sent {
                Ok(r) => {
                    let mut bytes = Vec::new();
                    let read = r.into_reader().read_to_end(&mut bytes);
                    self.leave(false);
                    match read {
                        Ok(_) => return Ok(bytes),
                        Err(e) => (true, format!("cannot reach Earth Engine (its answer was cut off: {e}): check the internet connection, then resume the run")),
                    }
                }
                Err(ureq::Error::Status(code, r)) => {
                    self.leave(code == 429);
                    let text = r.into_string().unwrap_or_default();
                    let said = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["error"]["message"].as_str().map(str::to_owned)).unwrap_or(text);
                    let busy = matches!(code, 429 | 500 | 502 | 503 | 504);
                    (busy, explain(code, &self.redact(&said))) // before explain() shortens it
                }
                Err(e) => {
                    self.leave(false);
                    (true, format!("cannot reach Earth Engine ({}): check the internet connection, then resume the run", e.kind()))
                }
            };
            if !retry || attempt == RETRIES {
                return Err(self.redact(&message).into());
            }
            let base = 500u64 << attempt;
            let mut r = [0u8; 8];
            let _ = getrandom::fill(&mut r);
            std::thread::sleep(Duration::from_millis(base + u64::from_le_bytes(r) % base));
        }
        unreachable!()
    }

    fn enter(&self) {
        let mut g = self.gate.lock().unwrap();
        while g.0 >= g.1 {
            g = self.freed.wait(g).unwrap();
        }
        g.0 += 1;
    }

    /// One request less in flight. Too many requests halves the ceiling; every ceiling's worth
    /// of answers in a row raises it by one, up to the maximum.
    fn leave(&self, too_many: bool) {
        let mut g = self.gate.lock().unwrap();
        g.0 -= 1;
        if too_many {
            g.1 = (g.1 / 2).max(2);
            g.2 = 0;
        } else {
            g.2 += 1;
            if g.2 >= g.1 && g.1 < MAX_IN_FLIGHT {
                g.1 += 1;
                g.2 = 0;
            }
        }
        self.freed.notify_all();
    }
}

use std::io::Read as _;

const BUSY: &str = "Earth Engine is busy or this project's quota is used up: wait a few minutes, then resume the run";
const TROUBLE: &str = "Earth Engine is having trouble right now: resume the run in a few minutes";

/// Whether an error may pass by itself, so that trying again later can work: Earth Engine busy
/// or in trouble, or no connection.
pub fn passing(error: &str) -> bool {
    [BUSY, TROUBLE, "cannot reach"].iter().any(|s| error.contains(s))
}

/// Earth Engine's refusals, said so that the person knows what to do next.
fn explain(code: u16, said: &str) -> String {
    let said: String = said.chars().take(300).collect();
    let s = said.to_ascii_lowercase();
    let what = if code == 403 && s.contains("not registered") {
        "this Cloud project is not registered for Earth Engine: register it at https://console.cloud.google.com/earth-engine/configuration (free for non-commercial use), then start again"
    } else if code == 403 && (s.contains("has not been used") || s.contains("disabled")) {
        "the Earth Engine API is off in this Cloud project: turn it on at https://console.cloud.google.com/apis/library/earthengine.googleapis.com, wait a minute, then start again"
    } else if code == 403 {
        "this Google account may not use this Cloud project with Earth Engine: choose one of your own projects"
    } else if code == 429 {
        return format!("{BUSY}. If this comes back, the project has used up its free computing of the month: see its tier at https://console.cloud.google.com/earth-engine/configuration (Earth Engine said {code}: {said})");
    } else if code >= 500 {
        TROUBLE
    } else {
        return format!("Earth Engine refused a request ({code}: {said})");
    };
    format!("{what} (Earth Engine said {code}: {said})")
}

/// Expression graphs (docs: Expression, ValueNode): a value, a call, an argument reference.
pub mod expr {
    use serde_json::{Map, Value, json};

    pub fn c(v: Value) -> Value {
        json!({"constantValue": v})
    }
    pub fn call(name: &str, args: &[(&str, Value)]) -> Value {
        let arguments: Map<String, Value> = args.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        json!({"functionInvocationValue": {"functionName": name, "arguments": arguments}})
    }
    pub fn list(items: Vec<Value>) -> Value {
        json!({"arrayValue": {"values": items}})
    }
    pub fn root(node: Value) -> Value {
        json!({"result": "0", "values": {"0": node}})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A follow run that failed this way is tried again at the next check.
    #[test]
    fn passing_failures() {
        assert!(passing(&explain(429, "quota")) && passing(&explain(503, "unavailable")));
        assert!(passing("cannot reach Earth Engine (timed out): check the internet connection, then resume the run"));
        assert!(!passing(&explain(403, "not registered")) && !passing(&explain(400, "bad")));
    }
}
