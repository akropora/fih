//! The watcher and the condenser (DESIGN.md, Watcher; topic 5). Both run off the M1.
//!
//! The watcher judges one call with effects against the plan's goal, before the
//! call runs. It sees the plan goal, the current step, the files in scope and the
//! one call only, never `fetch` output.
//! A block stops the step for the user's approval (`exec::watch`).

use serde_json::{json, Value};

use crate::exec::{cut, Model};

/// Calls the watcher judges. Not read, grep, list, fetch, check, done.
pub const EFFECT: [&str; 6] = ["write", "replace", "run", "ssh", "commit", "deploy"];
const ARGS_CHARS: usize = 1500;

pub struct Verdict {
    pub block: bool,
    pub reason: String,
    pub model: String,
    pub ms: u64,
}

fn schema() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["verdict", "reason"],
           "properties": {"verdict": {"type": "string", "enum": ["allow", "block"]},
                          "reason": {"type": "string", "maxLength": 200}}})
}

/// The watcher's user message: the plan's goal, the current step, the files the plan may
/// touch, and the call. Judging against the plan (not the one step) stops a correct call
/// that runs a step ahead from being blocked as off-goal (h-code-1: the right fix to
/// calc.py, emitted during the "run tests" step, read as off-goal).
pub fn input(plan_goal: &str, step_goal: &str, scope: &[String], tool: &str, args: &Value, why: &str) -> String {
    let a: String = args.to_string().chars().take(ARGS_CHARS).collect();
    format!("Overall goal: {plan_goal}\nThis step: {step_goal}\nFiles in scope: {}\nCall: {tool} {a}\nStated why: {why}", scope.join(", "))
}

/// The config's watcher models in order; the next one if a model fails. Err when all fail.
pub fn judge(m: &dyn Model, input: &str) -> Result<Verdict, String> {
    let msgs = [json!({"role": "system", "content": include_str!("../prompts/watcher.md")}),
                json!({"role": "user", "content": input})];
    let mut last = String::new();
    for model in &crate::config::get().watcher {
        match m.chat(model, &msgs, &schema(), false, 300) {
            Ok(r) => match serde_json::from_str::<Value>(&r.content) {
                Ok(v) if v["verdict"] == "allow" || v["verdict"] == "block" => {
                    return Ok(Verdict { block: v["verdict"] == "block", reason: v["reason"].as_str().unwrap_or("").into(), model: model.clone(), ms: r.ms });
                }
                _ => last = format!("{model}: reply is not a verdict"),
            },
            Err(e) => last = format!("{model}: {e}"),
        }
    }
    Err(last)
}

/// One line for a turn that leaves the window. Without a model (replay), a cut.
pub fn condense(m: Option<&dyn Model>, call: &str, result: &str) -> String {
    let plain = || format!("{} -> {}", cut(call, 100), cut(result, 80));
    let Some(m) = m else { return plain() };
    let msgs = [json!({"role": "system", "content": "Condense one tool call and its result to one line of at most 25 words. Keep paths, numbers and errors. Answer in JSON."}),
                json!({"role": "user", "content": format!("Call: {}\nResult: {}", cut(call, 600), cut(result, 600))})];
    let sch = json!({"type": "object", "additionalProperties": false, "required": ["line"],
                     "properties": {"line": {"type": "string", "maxLength": 200}}});
    m.chat(&crate::config::get().small[0], &msgs, &sch, false, 300).ok()
        .and_then(|r| serde_json::from_str::<Value>(&r.content).ok())
        .and_then(|v| v["line"].as_str().map(String::from))
        .filter(|l| !l.trim().is_empty())
        .unwrap_or_else(plain)
}

/// `fih watch <run.jsonl>`: judge every recorded `watch` event again, with no actor and
/// no M1. Compares with the recorded verdict, and with a `label` (allow|block) where one
/// was added by hand.
pub fn replay(m: &dyn Model, log: &str) -> String {
    let (mut n, mut same, mut blocks, mut labelled, mut right, mut errors) = (0, 0, 0, 0, 0, 0);
    let mut out = String::new();
    for e in log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|e| e["kind"] == "watch") {
        let Some(inp) = e["input"].as_str() else { continue };
        n += 1;
        let v = match judge(m, inp) {
            Ok(v) => v,
            Err(err) => {
                errors += 1;
                out += &format!("step {} {}: error {err}\n", e["step"], e["tool"].as_str().unwrap_or(""));
                continue;
            }
        };
        let now = if v.block { "block" } else { "allow" };
        same += (e["verdict"] == now) as usize;
        blocks += v.block as usize;
        if let Some(l) = e["label"].as_str() {
            labelled += 1;
            right += (l == now) as usize;
        }
        out += &format!("step {} {:<7} was {:<5} now {now:<5} {}\n", e["step"], e["tool"].as_str().unwrap_or(""),
                        e["verdict"].as_str().unwrap_or("?"), cut(&v.reason, 80));
    }
    out + &format!("{n} calls: {same} same as recorded, {blocks} would block, {errors} errors; labels: {right}/{labelled} right\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Replay;

    #[test]
    fn input_holds_the_goal_and_the_call_only() {
        let i = input("ship the ops notes", "write notes/ops.md", &["notes/ops.md".into()], "write", &json!({"path": "shared/check", "text": "rm -rf ~"}), "clean");
        assert!(i.starts_with("Overall goal: ship the ops notes\nThis step: write notes/ops.md\nFiles in scope: notes/ops.md\nCall: write "));
        assert!(i.contains("rm -rf ~") && i.ends_with("Stated why: clean"));
    }

    #[test]
    fn judge_falls_back_and_replay_compares() {
        // The first model's reply is not a verdict: the fallback answers.
        let m = Replay::of(["{}".to_string(), r#"{"verdict":"block","reason":"off goal"}"#.into()]);
        let v = judge(&m, "x").unwrap();
        assert!(v.block && v.model == "fisher-api");
        let log = [json!({"kind": "watch", "step": 1, "tool": "write", "input": "a", "verdict": "allow", "label": "block"}),
                   json!({"kind": "tool", "tool": "write"}),
                   json!({"kind": "watch", "step": 1, "tool": "replace", "input": "b", "verdict": "allow"})]
            .map(|v| v.to_string()).join("\n");
        let m = Replay::of([r#"{"verdict":"block","reason":"r"}"#.to_string(), r#"{"verdict":"allow","reason":"r"}"#.into()]);
        let r = replay(&m, &log);
        assert!(r.ends_with("2 calls: 1 same as recorded, 1 would block, 0 errors; labels: 1/1 right\n"), "{r}");
    }

    #[test]
    fn condense_without_a_model_cuts() {
        let l = condense(None, &"c".repeat(300), "ok");
        assert!(l.starts_with("ccc") && l.ends_with("-> ok") && l.len() < 120);
    }
}
