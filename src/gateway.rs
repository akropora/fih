//! The gateway client, from homelab `shared/mini-harness`. Every model call goes here.
//! The key is never put in an error or a log line.

use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// The gateway's own upstream wait: a cold model on the Intel Mac takes minutes, so
/// the default is generous. A caller that wants to fail fast on a hung call (the CTF
/// harvest, where coral answers in seconds) sets FIH_HTTP_TIMEOUT to a low value.
const RETRY_WAIT: Duration = Duration::from_secs(5);

fn http_timeout() -> Duration {
    Duration::from_secs(
        std::env::var("FIH_HTTP_TIMEOUT").ok().and_then(|s| s.parse().ok()).unwrap_or(900),
    )
}

pub struct Gateway {
    url: String,
    key: String,
    /// Set by a 401: the key is wrong, so every later call fails at once.
    auth_dead: AtomicBool,
}

#[derive(Debug)]
pub struct Reply {
    pub content: String,
    pub reasoning: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub ms: u64,
    /// The reply hit max_tokens (finish_reason "length"): the JSON is cut off mid-string.
    pub truncated: bool,
}

enum GwError {
    Fatal(String),
    /// A 5xx, a timeout or a dead connection: one retry is allowed.
    Retry(String),
}

impl Gateway {
    /// The endpoint and key from the config (config.rs).
    pub fn from_env() -> Result<Gateway, String> {
        let c = crate::config::get();
        Gateway::new(&c.url, &c.key)
    }

    /// An empty key sends no Authorization header (a local server).
    pub fn new(url: &str, key: &str) -> Result<Gateway, String> {
        Ok(Gateway { url: url.trim_end_matches('/').into(), key: key.into(), auth_dead: AtomicBool::new(false) })
    }

    /// One chat call, retried once on a 5xx or a transport error.
    /// `schema` binds the reply to a JSON schema (DESIGN.md topic 9).
    /// `think: false` turns a reasoning model's chain of thought off; `true` asks for a low effort.
    pub fn chat(&self, model: &str, msgs: &[Value], schema: Option<&Value>, max_tokens: u32, think: bool) -> Result<Reply, String> {
        let mut body = json!({"model": model, "messages": msgs, "stream": false, "max_tokens": max_tokens});
        body["reasoning_effort"] = if think { "low" } else { "none" }.into();
        if let Some(s) = schema {
            body["response_format"] = json!({"type": "json_schema",
                "json_schema": {"name": "plan", "strict": true, "schema": s}});
        }
        let res = match self.once(&body) {
            Err(GwError::Retry(_)) => {
                thread::sleep(RETRY_WAIT);
                self.once(&body)
            }
            other => other,
        };
        res.map_err(|(GwError::Fatal(m) | GwError::Retry(m))| m)
    }

    /// A GET to the gateway, returning parsed JSON, on a short timeout (the stats routes:
    /// a read, not a model call). One try; the key never reaches an error string.
    pub fn get_json(&self, path: &str) -> Result<Value, String> {
        let mut req = ureq::get(&format!("{}{path}", self.url)).timeout(Duration::from_secs(15));
        if !self.key.is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", self.key));
        }
        match req.call() {
            Ok(resp) => {
                let t = resp.into_string().map_err(|e| format!("gateway reply unreadable: {e}"))?;
                serde_json::from_str(&t).map_err(|e| format!("gateway reply was not JSON: {e}"))
            }
            Err(ureq::Error::Status(code, _)) => Err(format!("gateway answered {code}")),
            Err(ureq::Error::Transport(t)) => Err(format!("gateway unreachable: {t}")),
        }
    }

    fn once(&self, body: &Value) -> Result<Reply, GwError> {
        if self.auth_dead.load(Ordering::SeqCst) {
            return Err(GwError::Fatal("gateway rejected the key earlier; not calling it".into()));
        }
        let started = Instant::now();
        let mut req = ureq::post(&format!("{}/v1/chat/completions", self.url)).timeout(http_timeout());
        if !self.key.is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", self.key));
        }
        let sent = req.set("Content-Type", "application/json").send_string(&body.to_string());
        let text = match sent {
            Ok(resp) => resp.into_string().map_err(|e| GwError::Retry(format!("gateway reply unreadable: {e}")))?,
            Err(ureq::Error::Status(401, _)) => {
                self.auth_dead.store(true, Ordering::SeqCst);
                return Err(GwError::Fatal("gateway answered 401: the key is wrong; all calls stop".into()));
            }
            // 429: the key's `inflight` cap; wait and try once more.
            Err(ureq::Error::Status(code, _)) if code >= 500 || code == 429 => return Err(GwError::Retry(format!("gateway answered {code}"))),
            // 403: the key does not unlock this model. Name it and point at the shop.
            Err(ureq::Error::Status(403, _)) => {
                let m = body["model"].as_str().unwrap_or("that model");
                return Err(GwError::Fatal(format!(
                    "your key does not unlock `{m}`. Get a key with more models at https://try.akropora.xyz")));
            }
            Err(ureq::Error::Status(code, _)) => return Err(GwError::Fatal(format!("gateway answered {code}"))),
            Err(ureq::Error::Transport(t)) => return Err(GwError::Retry(format!("gateway unreachable: {t}"))),
        };
        let v: Value = serde_json::from_str(&text).map_err(|_| GwError::Retry("gateway reply was not JSON".into()))?;
        let msg = &v["choices"][0]["message"];
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let reasoning = msg["reasoning"].as_str().or(msg["reasoning_content"].as_str()).unwrap_or("").to_string();
        if content.is_empty() && reasoning.is_empty() {
            return Err(GwError::Retry("gateway reply had no content".into()));
        }
        Ok(Reply {
            content,
            reasoning,
            tokens_in: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            tokens_out: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
            ms: started.elapsed().as_millis() as u64,
            truncated: v["choices"][0]["finish_reason"] == "length",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_stub as stub;

    #[test]
    fn reads_content_reasoning_and_usage() {
        let url = stub(vec![(200, "application/json", r#"{"choices":[{"message":{"content":"{}","reasoning":"hm"}}],"usage":{"prompt_tokens":12,"completion_tokens":3}}"#.into())]);
        let r = Gateway::new(&url, "k").unwrap().chat("coral", &[], Some(&json!({})), 100, true).unwrap();
        assert_eq!((r.content.as_str(), r.reasoning.as_str(), r.tokens_in, r.tokens_out), ("{}", "hm", 12, 3));
        assert!(!r.truncated);
    }

    #[test]
    fn finish_reason_length_flags_a_truncated_reply() {
        let url = stub(vec![(200, "application/json", r#"{"choices":[{"message":{"content":"{\"tool\":\"write"},"finish_reason":"length"}],"usage":{}}"#.into())]);
        let r = Gateway::new(&url, "k").unwrap().chat("coral", &[], None, 10, false).unwrap();
        assert!(r.truncated);
    }

    #[test]
    fn a_401_stops_every_later_call_and_never_shows_the_key() {
        let url = stub(vec![(401, "text/plain", "no".into())]);
        let g = Gateway::new(&url, "secret-key").unwrap();
        let e = g.chat("coral", &[], None, 100, false).unwrap_err();
        assert!(e.contains("401") && !e.contains("secret-key"));
        assert!(g.chat("coral", &[], None, 100, false).unwrap_err().contains("earlier"));
    }

    #[test]
    fn a_403_names_the_model_and_the_shop_not_the_bare_code() {
        let url = stub(vec![(403, "application/json", r#"{"error":"this key may not use model magnesium"}"#.into())]);
        let e = Gateway::new(&url, "k").unwrap().chat("magnesium", &[], None, 100, false).unwrap_err();
        assert!(e.contains("`magnesium`") && e.contains("try.akropora.xyz"), "{e}");
    }
}
