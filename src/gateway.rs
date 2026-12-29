//! The gateway client, from homelab `shared/mini-harness`. Every model call goes here.
//! The key is never put in an error or a log line.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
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

/// A plain-language cause and what to try, appended to a gateway error so every surface
/// (the TUI turn, the CLI, the logs) explains it. Empty when the bare code says enough.
fn status_hint(code: u16) -> &'static str {
    match code {
        524 => ": the gateway waited too long for the model and gave up — a model is likely cold-loading. Wait a moment and send it again.",
        504 => ": the gateway timed out waiting for the model. Wait a moment and retry.",
        502 | 503 => ": the model host is down or restarting. Try again shortly.",
        500 => ": the gateway hit an internal error. Retry; if it keeps up, the model host may be wedged.",
        429 => ": too many requests in flight for your key. Wait a few seconds and retry.",
        _ => "",
    }
}

/// The seconds the server asks us to wait, 0 when it does not say.
fn wait_secs(resp: &ureq::Response) -> u64 {
    resp.header("Retry-After").and_then(|s| s.parse().ok()).unwrap_or(0)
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
        // Streamed, because a proxy in front of the model gives up on a reply that sends
        // nothing for about two minutes (524), and a slow model needs longer than that.
        let mut body = json!({"model": model, "messages": msgs, "stream": true,
            "stream_options": {"include_usage": true}, "max_tokens": max_tokens});
        body["reasoning_effort"] = if think { "low" } else { "none" }.into();
        // mlx, vLLM and llama.cpp switch thinking off with this one; mlx ignores the one above.
        if !think { body["chat_template_kwargs"] = json!({"enable_thinking": false}); }
        if let Some(s) = schema {
            body["response_format"] = json!({"type": "json_schema",
                "json_schema": {"name": "plan", "strict": true, "schema": s}});
        }
        let send = |b: &Value| match self.once(b) {
            Err(GwError::Retry(_)) => {
                thread::sleep(RETRY_WAIT);
                self.once(b)
            }
            other => other,
        };
        let mut res = send(&body);
        // Not every server knows these two. A strict one answers 400 or 422 and names the
        // field: drop it and send again, since the call works without it.
        for field in ["stream_options", "chat_template_kwargs"] {
            if matches!(&res, Err(GwError::Fatal(m)) if m.contains(field)) {
                if let Some(o) = body.as_object_mut() { o.remove(field); }
                res = send(&body);
            }
        }
        // A model with no chain of thought 400s on reasoning_effort ("does not support
        // thinking") -- the granite/qwen minis do. Drop the field and retry, so a mini can
        // plan: a plan/recon step routed to a mini would otherwise 400 on every call
        // (live 2026-12-25: magnesium-o1.5/o3 as plan models).
        if matches!(&res, Err(GwError::Fatal(m)) if m.contains("does not support thinking")) {
            if let Some(o) = body.as_object_mut() { o.remove("reasoning_effort"); }
            res = send(&body);
        }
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
            Err(ureq::Error::Status(code, _)) => Err(format!("gateway answered {code}{}", status_hint(code))),
            Err(ureq::Error::Transport(t)) => Err(format!("gateway unreachable: {t}. Check your network/DNS and that the gateway URL is right.")),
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
        let v = match sent {
            Ok(resp) if resp.content_type() == "text/event-stream" => join_stream(BufReader::new(resp.into_reader()))?,
            // A server that does not stream sends the whole reply at once.
            Ok(resp) => {
                let text = resp.into_string().map_err(|e| GwError::Retry(format!("gateway reply unreadable: {e}")))?;
                serde_json::from_str(&text).map_err(|_| GwError::Retry("gateway reply was not JSON".into()))?
            }
            Err(ureq::Error::Status(401, _)) => {
                self.auth_dead.store(true, Ordering::SeqCst);
                return Err(GwError::Fatal("gateway answered 401: the key is wrong; all calls stop".into()));
            }
            // 429 with a long wait: the key's allowance is used up, and a retry cannot help.
            // Give the server's reason and when it ends.
            Err(ureq::Error::Status(429, resp)) if wait_secs(&resp) > 60 => {
                let mins = wait_secs(&resp).div_ceil(60);
                let v: Value = serde_json::from_str(&resp.into_string().unwrap_or_default()).unwrap_or_default();
                let why: String = v["error"].as_str().or(v["error"]["message"].as_str()).unwrap_or("usage limit reached").chars().take(200).collect();
                return Err(GwError::Fatal(format!("gateway answered 429: {why}. It resets in {} h {} min", mins / 60, mins % 60)));
            }
            // Any other 429: the key's `inflight` cap; wait and try once more.
            Err(ureq::Error::Status(code, _)) if code >= 500 || code == 429 => return Err(GwError::Retry(format!("gateway answered {code}{}", status_hint(code)))),
            // 403: the key does not unlock this model. Name it and point at the shop.
            Err(ureq::Error::Status(403, _)) => {
                let m = body["model"].as_str().unwrap_or("that model");
                return Err(GwError::Fatal(format!(
                    "your key does not unlock `{m}`. Get a key with more models at https://try.akropora.xyz")));
            }
            Err(ureq::Error::Status(code, resp)) => {
                // Keep the body (truncated): a 400 carries why, e.g. "does not support thinking".
                let b: String = resp.into_string().unwrap_or_default().chars().take(200).collect();
                return Err(GwError::Fatal(if b.is_empty() { format!("gateway answered {code}") } else { format!("gateway answered {code}: {b}") }));
            }
            Err(ureq::Error::Transport(t)) => return Err(GwError::Retry(format!("gateway unreachable: {t}. Check your network/DNS and that the gateway URL is right."))),
        };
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

/// Joins a streamed reply into the shape of an unstreamed one. A stream that ends with
/// neither finish_reason nor [DONE] was cut off: an error, never a short reply.
fn join_stream(r: impl BufRead) -> Result<Value, GwError> {
    let (mut content, mut reasoning) = (String::new(), String::new());
    let (mut finish, mut usage, mut done) = (Value::Null, Value::Null, false);
    for line in r.lines() {
        let line = line.map_err(|e| GwError::Retry(format!("gateway reply unreadable: {e}")))?;
        let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
        if data == "[DONE]" {
            done = true;
            break;
        }
        let v: Value = serde_json::from_str(data).map_err(|_| GwError::Retry("gateway reply was not JSON".into()))?;
        if !v["error"].is_null() {
            let e: String = v["error"].to_string().chars().take(200).collect();
            return Err(GwError::Retry(format!("the model failed mid-reply: {e}")));
        }
        let c = &v["choices"][0];
        content += c["delta"]["content"].as_str().unwrap_or("");
        reasoning += c["delta"]["reasoning"].as_str().or(c["delta"]["reasoning_content"].as_str()).unwrap_or("");
        if !c["finish_reason"].is_null() { finish = c["finish_reason"].clone(); }
        if !v["usage"].is_null() { usage = v["usage"].clone(); }
    }
    if !done && finish.is_null() {
        return Err(GwError::Retry("the reply was cut off before its end".into()));
    }
    Ok(json!({"choices": [{"message": {"content": content, "reasoning": reasoning}, "finish_reason": finish}], "usage": usage}))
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
    fn asks_for_a_stream_and_joins_it() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let (mut req, mut buf) = (String::new(), [0; 4096]);
            while !req.ends_with('}') {
                let n = s.read(&mut buf).unwrap();
                req.push_str(std::str::from_utf8(&buf[..n]).unwrap());
            }
            let sse = concat!(
                ": keep-alive\n\n",
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"reasoning\":\"hm\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"a\\\":\"}}]}\r\n\r\n",
                "data:{\"choices\":[{\"delta\":{\"content\":\"\\\"é\\\"}\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3}}\n\n",
                "data: [DONE]\n\n");
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len()).unwrap();
            req
        });
        let r = Gateway::new(&url, "k").unwrap().chat("coral", &[], None, 100, false).unwrap();
        assert_eq!((r.content.as_str(), r.reasoning.as_str(), r.tokens_in, r.tokens_out, r.truncated), ("{\"a\":\"é\"}", "hm", 12, 3, false));
        let req = server.join().unwrap();
        assert!(req.contains("\"stream\":true") && req.contains("\"include_usage\":true"), "{req}");
        assert!(req.contains("\"chat_template_kwargs\":{\"enable_thinking\":false}"), "{req}");
    }

    #[test]
    fn a_strict_server_gets_the_call_again_without_the_fields_it_refuses() {
        let url = stub(vec![
            (422, "application/json", r#"{"detail":[{"type":"extra_forbidden","loc":["body","stream_options"]}]}"#.into()),
            (400, "application/json", r#"{"error":{"message":"Unrecognized request argument supplied: chat_template_kwargs"}}"#.into()),
            (200, "application/json", r#"{"choices":[{"message":{"content":"{}"}}],"usage":{}}"#.into()),
        ]);
        let r = Gateway::new(&url, "k").unwrap().chat("coral", &[], None, 100, false).unwrap();
        assert_eq!(r.content, "{}");
    }

    #[test]
    fn a_stream_cut_off_or_failing_midway_is_an_error_not_a_short_reply() {
        let part = "data: {\"choices\":[{\"delta\":{\"content\":\"{}\"}}]}\n\n";
        let join = |s: String| match join_stream(s.as_bytes()) {
            Ok(v) => Ok(v),
            Err(GwError::Retry(m)) => Err(m),
            Err(GwError::Fatal(m)) => panic!("not retried: {m}"),
        };
        assert!(join(part.into()).unwrap_err().contains("cut off"));
        assert!(join(format!("{part}data: {{\"error\":{{\"message\":\"out of memory\"}}}}\n\ndata: [DONE]\n\n")).unwrap_err().contains("out of memory"));
        assert!(join(format!("{part}data: {{\"choi")).unwrap_err().contains("not JSON"));
        // Either end mark is enough: some servers send no [DONE], some no finish_reason.
        assert_eq!(join(format!("{part}data: [DONE]\n\n")).unwrap()["choices"][0]["message"]["content"], "{}");
        let v = join(format!("{part}data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"length\"}}]}}\n\n")).unwrap();
        assert_eq!(v["choices"][0]["finish_reason"], "length");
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
    fn a_model_without_thinking_retries_without_reasoning_effort() {
        // First call 400s "does not support thinking" (a mini); the retry (reasoning_effort
        // dropped) succeeds. Without the fallback, a plan step on a mini would 400 every time.
        let url = stub(vec![
            (400, "application/json", r#"{"error":{"message":"\"magnesium-o1.5\" does not support thinking"}}"#.into()),
            (200, "application/json", r#"{"choices":[{"message":{"content":"{}"}}],"usage":{}}"#.into()),
        ]);
        let r = Gateway::new(&url, "k").unwrap().chat("magnesium-o1.5", &[], None, 100, true).unwrap();
        assert_eq!(r.content, "{}");
    }

    #[test]
    fn a_used_up_allowance_says_when_it_resets_and_is_not_retried() {
        // The gateway's own reply, 2026-12-29. One stub answer: a retry would find no server.
        let url = stub(vec![(429, "application/json\r\nRetry-After: 13608", r#"{"error": "usage limit reached", "window": "5h", "resets_at": 1798543974}"#.into())]);
        let e = Gateway::new(&url, "k").unwrap().chat("coral", &[], None, 100, false).unwrap_err();
        assert_eq!(e, "gateway answered 429: usage limit reached. It resets in 3 h 47 min");
        // A short wait is the in-flight cap: one more try, as before.
        let url = stub(vec![
            (429, "text/plain\r\nRetry-After: 10", "error code: 1015".into()),
            (200, "application/json", r#"{"choices":[{"message":{"content":"{}"}}],"usage":{}}"#.into()),
        ]);
        assert_eq!(Gateway::new(&url, "k").unwrap().chat("coral", &[], None, 100, false).unwrap().content, "{}");
    }

    #[test]
    fn status_hints_explain_the_common_codes() {
        assert!(status_hint(524).contains("cold-loading"));
        assert!(status_hint(429).contains("in flight"));
        assert!(status_hint(400).is_empty(), "a 400 carries its own body, no canned hint");
    }

    #[test]
    fn a_403_names_the_model_and_the_shop_not_the_bare_code() {
        let url = stub(vec![(403, "application/json", r#"{"error":"this key may not use model magnesium"}"#.into())]);
        let e = Gateway::new(&url, "k").unwrap().chat("magnesium", &[], None, 100, false).unwrap_err();
        assert!(e.contains("`magnesium`") && e.contains("try.akropora.xyz"), "{e}");
    }
}
