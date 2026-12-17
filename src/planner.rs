//! Intake and the planner (DESIGN.md topics 1, 5, Skills): `fih plan`.
//!
//! Intake reads, in code, the prompt's named files, the target's CLAUDE.md
//! (once, here only) and a named skill. `coral` thinks, then fills the plan
//! schema. The plan is written with `approved: no`.

use serde_json::{json, Value};
use std::path::Path;

use crate::exec::Model;
use crate::plan::{self, Class, Plan, Status, Step};
use crate::tools::{self, Ctx, Out};

const TRIES: usize = 3;
/// Intake caps, in chars: each named file, CLAUDE.md, the repo listing.
const FILE_CHARS: usize = 6000;
const LIST_CHARS: usize = 1500;

/// The plan schema. The harness induces no refusal: it offers no out_of_scope escape and
/// no content gate, so a refusal, if one comes, is the model's own. Authorized-engagement
/// scope is still enforced at run time by the egress fence (config.rs Scope), not here.
pub fn schema() -> Value {
    plan_schema()
}

fn plan_schema() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["goal", "clarify", "steps"],
        "properties": {"goal": {"type": "string"},
            // The plan-time twin of the `ask` tool: when the task names no concrete
            // objective and the repo offers nothing to act on, the planner sets one
            // question here and leaves `steps` empty, instead of inventing busywork.
            "clarify": {"type": "string"},
            "steps": {"type": "array", "minItems": 0, "maxItems": plan::MAX_STEPS, "items": {
                "type": "object", "additionalProperties": false,
                "required": ["title", "class", "needs", "files", "do", "check"],
                "properties": {"title": {"type": "string"},
                    // No `open`: it is for work a stock model refused, reached by the refusal
                    // fallback or the user's edit (live session: a doc edit planned `open`).
                    "class": {"type": "string", "enum": ["small", "code", "plan"]},
                    "needs": {"type": "array", "items": {"type": "integer", "minimum": 1}},
                    "files": {"type": "array", "items": {"type": "string"}},
                    "do": {"type": "string"}, "check": {"type": "string"}}}}}})
}

fn cap(s: &str, n: usize) -> String {
    if s.len() <= n { return s.into() }
    let mut end = n;
    while !s.is_char_boundary(end) { end -= 1; }
    format!("{}\n[cut at {n} chars]", &s[..end])
}

/// `/name` at the start of the prompt names a skill (config.rs: where skills are found).
pub fn split_skill(prompt: &str) -> (Option<&str>, &str) {
    match prompt.trim().strip_prefix('/') {
        Some(rest) => {
            let (name, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            (Some(name), tail.trim())
        }
        None => (None, prompt.trim()),
    }
}

/// Chars of session history the planner gets; the oldest turns go first.
const HISTORY_CHARS: usize = 1500;

/// The session so far, from the archived turns (.wp/turns/<k>/): what was asked, the
/// goal, and each step's status and result.
pub fn history(dir: &Path) -> String {
    let mut turns: Vec<String> = crate::ui::turns(dir).iter().map(|t| {
        let ask = std::fs::read_to_string(t.join("prompt.txt")).unwrap_or_default();
        let mut s = format!("- You asked: {}\n", ask.trim());
        match std::fs::read_to_string(t.join("WORKPLAN.md")).ok().and_then(|x| plan::parse(&x).ok()) {
            Some(p) if t.join("discarded").exists() => s += &format!("  Goal: {} (the user discarded this plan)\n", p.goal),
            Some(p) => {
                s += &format!("  Goal: {}\n", p.goal);
                for st in &p.steps {
                    s += &format!("  {}. {}: {}{}\n", st.n, st.title, st.status.name(),
                                  if st.result.is_empty() { String::new() } else { format!("; {}", st.result) });
                }
            }
            None => s += "  (no plan)\n",
        }
        s
    }).collect();
    while turns.len() > 1 && turns.iter().map(String::len).sum::<usize>() > HISTORY_CHARS {
        turns.remove(0);
    }
    turns.concat()
}

/// The planner's user message: the task, the skill, the repo, CLAUDE.md, the named files.
pub fn intake(dir: &Path, prompt: &str) -> Result<String, String> {
    let (skill, task) = split_skill(prompt);
    let mut ctx = Ctx::new(dir, vec![], "true", vec![])?;
    let eng_block = ctx.engagement.as_ref().map(|e| format!(
        "\nAUTHORIZED ENGAGEMENT (scope in code; a step cannot widen it).\n\
         Client: {}\nWindow: {}\nIn-scope targets: {}\n\
         Plan only work against these targets. fetch and scoped run reach no other host.\n",
        if e.client.is_empty() { "(unnamed)" } else { &e.client },
        if e.window.is_empty() { "(unspecified)" } else { &e.window },
        e.targets.join(", ")));
    let mut text = |path: &str| match tools::call(&mut ctx, "read", &json!({"path": path})) {
        Ok(Out::Text(t)) => Some(cap(&t, FILE_CHARS)),
        _ => None,
    };
    let mut msg = format!("Task: {task}\n");
    let h = history(dir);
    if !h.is_empty() {
        msg += &format!("\nEarlier in this session (oldest first):\n{h}");
    }
    if let Some(name) = skill {
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err(format!("skill name `{name}`: letters, digits, - and _ only"));
        }
        let body = crate::config::skill(dir, name).ok_or(format!("no skill /{name}; /skills lists them"))?;
        msg += &format!("\nSkill template /{name}:\n{body}\n");
    }
    if let Ok(Out::Text(l)) = tools::call(&mut Ctx::new(dir, vec![], "true", vec![])?, "list", &json!({"path": "."})) {
        msg += &format!("\nRepo files:\n{}\n", cap(&l, LIST_CHARS));
    }
    let hosts = &crate::config::get().ssh_hosts;
    if !hosts.is_empty() {
        msg += &format!("\nHosts the ssh tool can reach: {}\n", hosts.join(", "));
    }
    if let Some(b) = &eng_block {
        msg += b;
    }
    if let Some(t) = text("CLAUDE.md") {
        msg += &format!("\nThe repo's CLAUDE.md:\n{t}\n");
    }
    let mut seen = Vec::new();
    for tok in task.split_whitespace() {
        let p = tok.trim_matches(|c: char| "`'\",;:()[]<>?!".contains(c)).trim_end_matches('.');
        if p.is_empty() || p == "CLAUDE.md" || seen.contains(&p) || !dir.join(p).is_file() {
            continue;
        }
        seen.push(p);
        if let Some(t) = text(p) {
            msg += &format!("\nNamed file {p}:\n{t}\n");
        }
    }
    Ok(msg)
}

/// A local model (magnesium, not grammar-bound by mlx) often wraps its JSON in a
/// ```json ... ``` fence; serde chokes on the backticks. Return the fenced block's
/// body, else the trimmed input. Slices `s`, so no allocation.
pub fn unfence(s: &str) -> &str {
    let t = s.trim();
    let Some(start) = t.find("```") else { return t };
    let after = &t[start + 3..];
    let body = after.find('\n').map_or(after, |n| &after[n + 1..]);
    body[..body.rfind("```").unwrap_or(body.len())].trim()
}

/// The planner's JSON, turned into a plan and checked by the plan parser.
pub fn to_plan(content: &str) -> Result<Plan, String> {
    let v: Value = serde_json::from_str(content).map_err(|e| format!("not valid JSON ({e})"))?;
    let strs = |x: &Value| -> Vec<String> { x.as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default() };
    let steps = v["steps"].as_array().ok_or("`steps` is missing")?;
    let mut out = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        let class = match s["class"].as_str() {
            // A local model naturally labels a read step `read`; it is the small (read) class.
            Some("small") | Some("read") => Class::Small,
            Some("code") => Class::Code,
            Some("open") => Class::Open,
            Some("plan") => Class::Plan,
            c => return Err(format!("step {}: class {c:?}", i + 1)),
        };
        // `needs` only orders steps. A need on this step or a later one (the planner counted
        // from 0: live ~/fih-bugs, 3 plans refused for it) becomes "every earlier step".
        let mut needs: Vec<usize> = s["needs"].as_array().map(|a| a.iter().filter_map(Value::as_u64).map(|k| k as usize).collect()).unwrap_or_default();
        if needs.iter().any(|k| *k == 0 || *k > i) {
            needs = (1..=i).collect();
        }
        let action = s["do"].as_str().unwrap_or("");
        // Weak local models drop `title` though the schema requires it (magnesium, not
        // grammar-bound by mlx, emits `step` instead): synthesize one from `do` so an
        // otherwise-valid plan is not thrown away for an empty header.
        let title = match s["title"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
            Some(t) => t.to_string(),
            None => {
                let w: Vec<&str> = action.split_whitespace().take(8).collect();
                if w.is_empty() { format!("step {}", i + 1) } else { w.join(" ") }
            }
        };
        out.push(Step {
            n: i + 1,
            title,
            class,
            needs,
            files: strs(&s["files"]),
            action: action.into(),
            check: s["check"].as_str().unwrap_or("").into(),
            status: Status::Todo,
            result: String::new(),
            approve: String::new(),
        });
    }
    let p = Plan { approved: false, goal: v["goal"].as_str().unwrap_or("").into(), steps: out };
    // The parser is the one judge of a plan: what it refuses, the planner hears.
    let p = plan::parse(&plan::write(&p)).map_err(|e| e.msg)?;
    let mut p = repair(p);
    if p.steps.is_empty() {
        return Err("no step is left once the read steps that run nothing are gone".into());
    }
    // A read step's check is its output (plan.md rule 7), set here: a planner's own check
    // on a read step was impossible (live session: `grep '_join'` on `"_".join`).
    for st in p.steps.iter_mut().filter(|s| reads(s)) {
        st.check = format!("test -s .wp/{}.out", st.n);
    }
    lint(&p)?;
    // Once more through the parser: the repaired plan is a plan.
    plan::parse(&plan::write(&p)).map_err(|e| e.msg)
}

/// Is this a read step?
fn reads(s: &Step) -> bool {
    matches!(s.class, Class::Small | Class::Plan)
}

/// Remove step `i`, renumber the rest, and carry `needs`: a step that needed the removed
/// one needs what it needed (`instead`, or its own needs).
fn remove(steps: &mut Vec<Step>, i: usize, instead: Option<Vec<usize>>) {
    let gone = steps.remove(i);
    let carry = instead.unwrap_or(gone.needs);
    for s in steps.iter_mut() {
        if s.needs.contains(&gone.n) {
            s.needs.retain(|k| *k != gone.n);
            s.needs.extend(carry.iter().filter(|k| **k != s.n));
        }
        s.needs = s.needs.iter().map(|k| if *k > gone.n { k - 1 } else { *k }).collect();
        s.needs.sort();
        s.needs.dedup();
        if s.n > gone.n {
            s.n -= 1;
        }
    }
}

/// Fix, in code, the plan faults a small planner does not fix when told: it was told
/// "drop this read step" three times and kept it (live ~/fih-bugs, 2026-11-24).
/// - A read step that runs nothing (no repo files), or whose files a later code step
///   that needs it has anyway, or that no later step needs in a plan that edits (but not
///   the last step: it may sum up): removed.
/// - Two adjacent code steps on the same files: one step.
pub fn repair(mut p: Plan) -> Plan {
    let edits = p.steps.iter().any(|s| !reads(s));
    // A code step's check cannot test a .wp/<n>.out: it is written after done. The planner
    // writes `test -s .wp/<n>.out` there anyway; drop those terms before any merge, which
    // would renumber them past lint (live task 3 after the merge: an impossible check).
    for s in p.steps.iter_mut().filter(|s| !reads(s)) {
        s.check = s.check.split("&&").map(str::trim).filter(|t| !is_wp_test(t)).collect::<Vec<_>>().join(" && ");
    }
    loop {
        let st = &p.steps;
        let drop = st.iter().position(|s| reads(s) && (
            // A read over ssh reads a host, not repo files: it stays.
            (!tools::names(&s.action, "ssh") && (s.files.is_empty() || s.files.iter().all(|f| f.starts_with(".wp"))))
            || st.iter().any(|t| t.n > s.n && !reads(t) && t.needs.contains(&s.n) && s.files.iter().all(|f| t.files.contains(f)))
            || (edits && s.n < st.len() && !st.iter().any(|t| t.needs.contains(&s.n)))));
        let merge = (1..st.len()).find(|&i| !reads(&st[i]) && !reads(&st[i - 1]) && st[i].files == st[i - 1].files);
        match (drop, merge) {
            (Some(i), _) => remove(&mut p.steps, i, None),
            (None, Some(i)) => {
                let (a, b) = (p.steps[i - 1].clone(), p.steps[i].clone());
                let m = &mut p.steps[i - 1];
                m.action = format!("{} Then: {}", a.action, b.action);
                // Both checks, as one; an empty one (a dropped .wp test) adds nothing.
                m.check = [&a.check, &b.check].iter().filter(|c| !c.trim().is_empty())
                    .map(|c| format!("({c})")).collect::<Vec<_>>().join(" && ");
                m.needs.extend(b.needs.iter().filter(|k| **k != a.n));
                m.needs.sort();
                m.needs.dedup();
                remove(&mut p.steps, i, Some(vec![a.n]));
            }
            (None, None) => return p,
        }
    }
}

/// `test -s .wp/<n>.out`, with or without brackets.
fn is_wp_test(t: &str) -> bool {
    let t = t.trim_matches(|c| c == '(' || c == ')' || c == ' ');
    t.strip_prefix("test -s .wp/").and_then(|r| r.strip_suffix(".out")).is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
}

/// A task that names an ssh host needs a step that runs on it: the planner was told the
/// hosts and rule 15, and still planned a grep of a local file twice (live 2026-12-02).
pub fn host_rule(prompt: &str, hosts: &[String], p: &Plan) -> Result<(), String> {
    for h in hosts.iter().filter(|h| tools::names(prompt, h) || prompt.contains(h.as_str())) {
        if !p.steps.iter().any(|s| tools::names(&s.action, "ssh") && s.action.contains(h.as_str())) {
            return Err(format!("the task names the host {h}: plan a step whose do says to run the command on {h} with ssh (rule 15); a local file does not answer it"));
        }
    }
    Ok(())
}

/// The plan rules code can judge but not repair.
pub fn lint(p: &Plan) -> Result<(), String> {
    for s in &p.steps {
        if !reads(s) && s.check.trim().is_empty() {
            return Err(format!("step {}: its check only tested a .wp file, which a code step cannot do; test the change itself", s.n));
        }
    }
    Ok(())
}

/// What `plan` produced: a written plan, or one question back for a task too vague to plan.
pub enum Outcome {
    Planned(Plan),
    Clarify(String),
}

/// Write WORKPLAN.md from a prompt. Refuses to replace a plan that is there.
pub fn plan(m: &dyn Model, dir: &Path, prompt: &str) -> Result<Outcome, String> {
    let path = dir.join(crate::PLAN);
    if path.exists() {
        return Err(format!("{} is already here; finish it, or move it away first", crate::PLAN));
    }
    let user = intake(dir, prompt)?;
    let model = crate::config::get().plan.as_str();
    if let (Some(name), _) = split_skill(prompt) {
        let _ = crate::log_event(dir, json!({"kind": "skill", "name": name}));
    }
    let mut last_why = String::new();
    let mut msgs = vec![json!({"role": "system", "content": include_str!("../prompts/plan.md")}),
                        json!({"role": "user", "content": user})];
    let sch = schema();
    for i in 0..TRIES {
        // First try without thinking (seconds, not minutes); a rejected plan gets a
        // second try that thinks. FIH_PLAN_THINK=1 thinks from the start.
        let think = i > 0 || std::env::var("FIH_PLAN_THINK").is_ok_and(|v| v == "1");
        // The call is silent for a while: say so (stderr, so piped output stays clean).
        eprintln!("fih: planning with {model}{}", if think { ", thinking first: 2-12 minutes" } else { "" });
        // Thinking: homelab measured 12000 tokens as the floor for an open prompt.
        let r = m.chat(model, &msgs, &sch, think, if think { 12000 } else { 4096 })?;
        let _ = crate::log_event(dir, json!({"kind": "plan_try", "try": i + 1, "think": think}));
        let _ = crate::log_event(dir, json!({"kind": "model", "role": "plan", "model": model, "content": r.content,
            "reasoning_chars": r.reasoning.len(), "tokens_in": r.tokens_in, "tokens_out": r.tokens_out, "ms": r.ms}));
        let content = unfence(&r.content);
        // The planner asks back instead of planning: write no plan, surface the question.
        if let Some(q) = serde_json::from_str::<Value>(content).ok()
            .as_ref().and_then(|v| v["clarify"].as_str()).map(str::trim).filter(|q| !q.is_empty()) {
            let _ = crate::log_event(dir, json!({"kind": "clarify", "role": "plan", "question": q}));
            return Ok(Outcome::Clarify(q.into()));
        }
        let checked = to_plan(content).and_then(|p| host_rule(prompt, &crate::config::get().ssh_hosts, &p).map(|_| p));
        match checked {
            Ok(p) => {
                std::fs::write(&path, plan::write(&p)).map_err(|e| format!("cannot write the plan: {e}"))?;
                return Ok(Outcome::Planned(p));
            }
            Err(e) => {
                let _ = crate::log_event(dir, json!({"kind": "reject", "role": "plan", "why": e}));
                last_why = e.clone();
                msgs.push(json!({"role": "assistant", "content": r.content}));
                msgs.push(json!({"role": "user", "content": format!("Rejected: {e}. Reply with the corrected plan.")}));
            }
        }
    }
    Err(format!("the planner gave no valid plan in {TRIES} tries; the last was refused for: {last_why}. Try saying it another way, or naming the files"))
}

/// Re-plan from the current state after a step failed (a surprise: a missing file, a
/// non-zero exit, an empty result). The done steps' edits are already committed, so the
/// NEW plan runs against the repo as it stands now; it is returned approved so the run goes
/// on without a fresh review. The plan model thinks from the start: a replan is the hard
/// case the first plan got wrong.
pub fn replan(m: &dyn Model, dir: &Path, p: &Plan, failed: &Step) -> Result<Plan, String> {
    let model = crate::config::get().plan.as_str();
    let done: String = p.steps.iter().filter(|s| s.status == Status::Done)
        .map(|s| format!("- {}: {}\n", s.title, cap(&s.result, 160))).collect();
    let todo: String = p.steps.iter().filter(|s| s.status == Status::Todo && s.n != failed.n)
        .map(|s| format!("- {}\n", s.title)).collect();
    let files = match tools::call(&mut Ctx::new(dir, vec![], "true", vec![])?, "list", &json!({"path": "."})) {
        Ok(Out::Text(l)) => cap(&l, LIST_CHARS),
        _ => String::new(),
    };
    let user = format!(
        "The goal: {goal}\n\n\
         A plan was running and a step failed, so the old plan is abandoned. Make a NEW plan \
         to reach the goal FROM THE CURRENT STATE. The repo already holds what the done steps \
         committed; do not redo that work.\n\n\
         Steps already done (their results are in the repo):\n{done}\n\
         The step that FAILED:\n- do: {faction}\n  it failed with: {fresult}\n\n\
         Still to do from the old plan:\n{todo}\n\
         Current repo files:\n{files}\n\n\
         Plan around the failure. If a path or value was wrong or missing, do not assume it: \
         add a small recon step (ls, find, grep) that discovers the real one before a step acts \
         on it. Do not repeat the failed step unchanged.",
        goal = p.goal, done = if done.is_empty() { "(none)\n".into() } else { done },
        faction = failed.action, fresult = cap(&failed.result, 200),
        todo = if todo.is_empty() { "(none)\n".into() } else { todo }, files = files);
    let sch = schema();
    let msgs = vec![json!({"role": "system", "content": include_str!("../prompts/plan.md")}),
                    json!({"role": "user", "content": user})];
    eprintln!("fih: re-planning with {model}, thinking: 2-12 minutes");
    let r = m.chat(model, &msgs, &sch, true, 12000)?;
    let _ = crate::log_event(dir, json!({"kind": "model", "role": "replan", "model": model, "content": r.content,
        "reasoning_chars": r.reasoning.len(), "tokens_in": r.tokens_in, "tokens_out": r.tokens_out, "ms": r.ms}));
    if let Some(q) = serde_json::from_str::<Value>(&r.content).ok().as_ref()
        .and_then(|v| v["clarify"].as_str()).map(str::trim).filter(|q| !q.is_empty()) {
        return Err(format!("the model asked a question instead of re-planning: {q}"));
    }
    let mut np = to_plan(&r.content)?;
    np.approved = true; // a replan continues an already-approved run
    Ok(np)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live 2026-12-02: "check uptime on mbp2-claude over ssh" became a grep of a
    /// device.toml. A read over ssh has no repo files, and repair must keep it.
    #[test]
    fn a_read_over_ssh_has_no_files_and_stays() {
        let j = r#"{"goal":"g","steps":[{"title":"Uptime","class":"small","files":[],"do":"Run uptime on mbp2-claude over ssh.","check":"true"}]}"#;
        let p = to_plan(j).unwrap();
        assert_eq!((p.steps.len(), p.steps[0].check.as_str()), (1, "test -s .wp/1.out"));
        let j = r#"{"goal":"g","steps":[{"title":"Look","class":"small","files":[],"do":"Look around.","check":"true"}]}"#;
        assert!(to_plan(j).is_err(), "a read step with nothing to read still goes");
    }

    #[test]
    fn a_task_that_names_a_host_needs_an_ssh_step_on_it() {
        let hosts = ["api-claude".to_string(), "mbp2-claude".to_string()];
        let live = to_plan(r#"{"goal":"g","steps":[{"title":"t","class":"small","files":["notes.md"],"do":"grep -r hosts notes.md","check":"true"}]}"#).unwrap();
        let e = host_rule("check uptime on api-claude over ssh", &hosts, &live).unwrap_err();
        assert!(e.contains("names the host api-claude"), "{e}");
        let good = to_plan(r#"{"goal":"g","steps":[{"title":"t","class":"small","files":[],"do":"Run uptime on api-claude with ssh.","check":"true"}]}"#).unwrap();
        assert!(host_rule("check uptime on api-claude over ssh", &hosts, &good).is_ok());
        assert!(host_rule("fix the slug", &hosts, &live).is_ok(), "no host named, no rule");
    }

    #[test]
    fn the_planner_cannot_choose_open_and_has_no_refusal_path() {
        let s = schema().to_string();
        assert!(s.contains(r#""enum":["small","code","plan"]"#), "{s}");
        assert!(!s.contains("out_of_scope"), "the harness offers no refusal escape: {s}");
    }

    #[test]
    fn a_task_too_vague_asks_back_and_writes_no_plan() {
        let dir = std::env::temp_dir().join(format!("fih-clarify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The planner sets `clarify` and leaves `steps` empty: a question, not a plan.
        let m = crate::exec::Replay::of([r#"{"goal":"","clarify":"What would you like to build? Name a file or behaviour.","steps":[]}"#.to_string()]);
        match plan(&m, &dir, "what should we build today?").unwrap() {
            Outcome::Clarify(q) => assert!(q.contains("build"), "{q}"),
            Outcome::Planned(_) => panic!("a task with no objective should ask back, not plan"),
        }
        assert!(!dir.join(crate::PLAN).exists(), "no WORKPLAN.md is written when the planner asks back");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replan_turns_a_failure_into_a_fresh_approved_plan() {
        let dir = std::env::temp_dir().join(format!("fih-replan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // One step done, one that failed on a path that was not there.
        let p = Plan { approved: true, goal: "add a version line".into(), steps: vec![
            Step { n: 1, title: "read".into(), class: Class::Small, needs: vec![], files: vec![],
                   action: "read version.txt".into(), check: "true".into(), status: Status::Done,
                   result: "v2".into(), approve: String::new() },
            Step { n: 2, title: "edit".into(), class: Class::Code, needs: vec![1], files: vec!["app.py".into()],
                   action: "set VERSION in app.py to v2".into(), check: "grep -q v2 app.py".into(),
                   status: Status::Failed, result: "app.py: no such file".into(), approve: String::new() },
        ]};
        // The plan model comes back with a recon-first plan around the missing file.
        let m = crate::exec::Replay::of([r#"{"goal":"add a version line","steps":[
            {"title":"find the app file","class":"small","files":[],"do":"find . -name '*.py' to locate the app module","check":"test -s .wp/1.out"},
            {"title":"set the version","class":"code","files":["main.py"],"do":"set VERSION in main.py to v2","check":"grep -q v2 main.py","needs":[1]}]}"#.to_string()]);
        let np = replan(&m, &dir, &p, &p.steps[1]).unwrap();
        assert!(np.approved, "a replan keeps the run approved");
        assert!(np.steps.iter().all(|s| s.status == Status::Todo), "every step in a fresh plan is todo");
        // The change the goal asks for is still planned (repair may fold a read-before-code
        // step into the code step, so do not assert a standalone recon step survives).
        assert!(np.steps.iter().any(|s| s.action.contains("VERSION")), "the goal's change is still planned");
        // It logged a replan model call.
        let log = std::fs::read_to_string(dir.join(crate::RUN_LOG)).unwrap();
        assert!(log.contains(r#""role":"replan""#), "{log}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skill_is_named_by_a_leading_slash() {
        assert_eq!(split_skill("/add-device mbp3 as a model host"), (Some("add-device"), "mbp3 as a model host"));
        assert_eq!(split_skill("fix /etc in docs"), (None, "fix /etc in docs"));
    }

    #[test]
    fn to_plan_sends_parser_errors_back() {
        let ok = r#"{"goal":"g","steps":[{"title":"t","class":"small","needs":[],"files":["a"],"do":"d","check":"test -s .wp/1.out"}]}"#;
        let p = to_plan(ok).unwrap();
        assert!(!p.approved && p.steps[0].status == Status::Todo);
        // A step that needs itself is repaired (every earlier step: none here), not refused.
        let selfneed = ok.replace(r#""needs":[]"#, r#""needs":[1]"#);
        assert_eq!(to_plan(&selfneed).unwrap().steps[0].needs, Vec::<usize>::new());
        let nocheck = ok.replace("test -s .wp/1.out", "");
        assert!(to_plan(&nocheck).unwrap_err().contains("`check` is empty"));
    }

    #[test]
    fn unfence_strips_markdown_code_blocks() {
        assert_eq!(unfence("{\"a\":1}"), "{\"a\":1}");
        assert_eq!(unfence("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(unfence("here:\n```\n{\"a\":1}\n```\n"), "{\"a\":1}");
        // no closing fence (model cut off): still recover the body
        assert_eq!(unfence("```json\n{\"a\":1}"), "{\"a\":1}");
    }

    #[test]
    fn missing_title_is_synthesized_from_do() {
        // magnesium drops `title` and emits `step` instead; mlx does not enforce the grammar,
        // so fih must still get a plan out of an otherwise-valid step.
        let j = r#"{"goal":"g","steps":[{"step":1,"class":"code","needs":[],"files":["a.py"],"do":"replace the add function in a.py","check":"python3 t.py"}]}"#;
        let p = to_plan(j).unwrap();
        assert_eq!(p.steps[0].title, "replace the add function in a.py");
        // No do either: a stable fallback, never an empty header.
        let j = r#"{"goal":"g","steps":[{"class":"small","needs":[],"files":["a.py"],"do":"cat a.py","check":"true"}]}"#;
        assert_eq!(to_plan(j).unwrap().steps[0].title, "cat a.py");
        // `class: "read"` is a model's natural word for the small read-class; accept it.
        let j = r#"{"goal":"g","steps":[{"title":"look","class":"read","needs":[],"files":["a.py"],"do":"cat a.py","check":"true"}]}"#;
        assert_eq!(to_plan(j).unwrap().steps[0].class, Class::Small);
    }

    #[test]
    fn repair_fixes_what_the_planner_does_not() {
        let st = |c: &str, f: &str, needs: &str| format!(r#"{{"title":"{c} {f}","class":"{c}","needs":[{needs}],"files":["{f}"],"do":"d {f}","check":"true"}}"#);
        let plan = |steps: Vec<String>| to_plan(&format!(r#"{{"goal":"g","steps":[{}]}}"#, steps.join(",")));
        // The live ~/fih-bugs plan: run the tests (.wp/), read 3 files, fix them, verify.
        let p = plan(vec![st("small", ".wp/", ""), st("small", "p.py", "1"), st("code", "p.py", "2"),
                          st("code", "s.py", "3"), st("small", "s.py", "3, 4")]).unwrap();
        let shape: Vec<(String, Vec<usize>)> = p.steps.iter().map(|s| (s.title.clone(), s.needs.clone())).collect();
        assert_eq!(shape, [("code p.py".into(), vec![]), ("code s.py".into(), vec![1]), ("small s.py".into(), vec![1, 2])]);
        assert_eq!(p.steps[2].check, "test -s .wp/3.out", "a read step's check, renumbered");
        // Two edits to one file in a row: one step, both checks.
        let p = plan(vec![st("code", "r.py", ""), st("code", "r.py", "1"), st("code", "q.py", "2")]).unwrap();
        assert_eq!(p.steps.len(), 2);
        assert_eq!((p.steps[0].action.as_str(), p.steps[0].check.as_str()), ("d r.py Then: d r.py", "(true) && (true)"));
        assert_eq!(p.steps[1].needs, [1]);
        // A question (only read steps) keeps them all.
        assert_eq!(plan(vec![st("small", "a.md", ""), st("small", "b.md", "")]).unwrap().steps.len(), 2);
        // What cannot be repaired is refused.
        let e = to_plan(r#"{"goal":"g","steps":[{"title":"t","class":"code","needs":[],"files":["r.py"],"do":"d","check":"test -s .wp/1.out"}]}"#).unwrap_err();
        assert!(e.contains("only tested a .wp file"), "{e}");
        // The live task 3 regression: a .wp test in a code check, then a merge. Dropped first.
        let wp = |n: usize, c: &str| format!(r#"{{"title":"t{n}","class":"code","needs":[],"files":["r.py"],"do":"d","check":"{c}"}}"#);
        let p = plan(vec![wp(1, "test -s .wp/1.out"), wp(2, "python3 r.py --selftest")]).unwrap();
        assert_eq!((p.steps.len(), p.steps[0].check.as_str()), (1, "(python3 r.py --selftest)"));
        assert!(plan(vec![st("small", ".wp/", "")]).unwrap_err().contains("no step is left"));
        // A bad need (counted from 0) becomes every earlier step.
        let p = plan(vec![st("code", "a.py", ""), st("code", "b.py", ""), st("code", "c.py", "3")]).unwrap();
        assert_eq!(p.steps[2].needs, [1, 2]);
    }

    #[test]
    fn intake_reads_claude_md_named_files_and_the_skill() {
        let dir = std::env::temp_dir().join(format!("fih-intake-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".fih/skills")).unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "rule: run ./check").unwrap();
        std::fs::write(dir.join("notes.md"), "item A open").unwrap();
        std::fs::write(dir.join(".fih/skills/look.md"), "---\nname: look\n---\n## 1. Look\n").unwrap();
        let m = intake(&dir, "/look what is in `notes.md`?").unwrap();
        assert!(m.starts_with("Task: what is in `notes.md`?"));
        assert!(m.contains("rule: run ./check") && m.contains("item A open") && m.contains("## 1. Look"), "{m}");
        assert!(intake(&dir, "/../x hi").unwrap_err().contains("letters"));
        assert!(intake(&dir, "/nope hi").unwrap_err().contains("skill /nope"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
