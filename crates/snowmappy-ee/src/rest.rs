//! Calls to the Earth Engine REST API: `value:compute` and `image:computePixels`, with
//! retries and a ceiling on requests in flight that adapts to the project's quota.
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use snowmappy_core::Res;

use crate::auth::Tokens;

/// The project's default quota is 40 requests in flight (Earth Engine quotas, read 2026-12-08);
/// staying under it leaves room for the person's other work.
const MAX_IN_FLIGHT: usize = 24;
const START_IN_FLIGHT: usize = 12;
/// Retries of one request, waiting 0.5 s, 1 s, 2 s ... plus a random part (as xee does).
const RETRIES: u32 = 7;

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
            Ok(url) if url.starts_with("http://127.0.0.1:") => url,
            Ok(_) => return Err("SNOWMAPPY_EE_URL may only point to a test server on 127.0.0.1".into()),
            Err(_) => "https://earthengine-highvolume.googleapis.com/v1".into(),
        };
        Client::at(&base, project, tokens)
    }

    /// A client of the API at `base`: Google's, or a test server on 127.0.0.1.
    pub fn at(base: &str, project: &str, tokens: Box<dyn Tokens>) -> Res<Client> {
        if !(base.starts_with("https://earthengine") || base.starts_with("http://127.0.0.1:")) {
            return Err("Earth Engine requests go to Google or to a test server on 127.0.0.1 only".into());
        }
        Ok(Client { base: base.to_owned(), project: project.to_owned(), tokens, gate: Mutex::new((0, START_IN_FLIGHT, 0)), freed: Condvar::new() })
    }

    /// The same text with the project id taken out: every error goes through here before it
    /// is shown, logged or written to a job folder.
    pub fn redact(&self, text: &str) -> String {
        if self.project.is_empty() { text.to_owned() } else { text.replace(&self.project, "<project>") }
    }

    pub fn value(&self, expression: Value) -> Res<Value> {
        let answer = self.post("value:compute", &json!({"expression": expression}))?;
        Ok(serde_json::from_slice::<Value>(&answer)?["result"].take())
    }

    pub fn pixels(&self, expression: Value, grid: Value, bands: Option<&[&str]>) -> Res<Vec<u8>> {
        let mut body = json!({"expression": expression, "fileFormat": "NUMPY_NDARRAY", "grid": grid});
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
            self.enter();
            let token = match self.tokens.token() {
                Ok(t) => t,
                Err(e) => {
                    self.leave(false);
                    return Err(e);
                }
            };
            let sent = ureq::post(&url)
                .timeout(Duration::from_secs(300))
                .set("Authorization", &format!("Bearer {token}"))
                .set("Content-Type", "application/json")
                .send_string(&body);
            let (retry, message) = match sent {
                Ok(r) => {
                    let mut bytes = Vec::new();
                    let read = r.into_reader().read_to_end(&mut bytes);
                    self.leave(false);
                    match read {
                        Ok(_) => return Ok(bytes),
                        Err(e) => (true, format!("the answer was cut off ({e})")),
                    }
                }
                Err(ureq::Error::Status(code, r)) => {
                    self.leave(code == 429);
                    let text = r.into_string().unwrap_or_default();
                    let said = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["error"]["message"].as_str().map(str::to_owned)).unwrap_or(text);
                    if code == 401 && !refused {
                        refused = true; // an access token past its time: one more try with a new one
                        self.tokens.expire();
                        continue;
                    }
                    let busy = matches!(code, 429 | 500 | 502 | 503 | 504);
                    (busy, format!("Earth Engine answered {code}: {said}"))
                }
                Err(e) => {
                    self.leave(false);
                    (true, format!("no answer from Earth Engine ({})", e.kind()))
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
