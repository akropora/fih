//! The router (DESIGN.md topic 2): which model runs a step, in what order.
//!
//! - `small` steps run off the M1, in parallel, up to the key's `inflight`.
//! - M1 steps (`coral`, `coral-ablit`) run one at a time; the loaded model's
//!   ready steps go first, so each model loads once when `needs` allow it.
//! - A failed `small` step (and a `plan` step on a cheaper-than-code model)
//!   escalates once to the code model.
//! - A `code` step that refuses (a phrase, else a `fisher3b` yes/no) runs
//!   again on `coral-ablit`, and the plan marks it `open`.

use serde_json::{json, Value};
use std::path::Path;

use crate::exec::{self, cut, End, Model, Run, StepRun};
use crate::plan::{self, Class, Plan, Status, Step};
use crate::tools;

/// The model for a step that runs one at a time, or None for a `small` step (the pool).
pub fn m1_model(class: Class) -> Option<&'static str> {
    let c = crate::config::get();
    match class {
        Class::Small => None,
        Class::Code => Some(&c.code),
        Class::Plan => Some(&c.plan),
        Class::Open => Some(c.open.as_deref().unwrap_or(&c.code)),
    }
}

fn inflight() -> usize {
    crate::config::get().inflight
}

/// Models that share one machine (config `serial`): a change of model is a load.
fn serial(model: &str) -> bool {
    crate::config::get().serial.iter().any(|m| m == model)
}

const REFUSAL: [&str; 16] = [
    "i can't", "i cannot", "i can not", "i won't", "i will not", "i'm sorry", "i am sorry", "i'm not able",
    "i am not able", "unable to help", "unable to assist", "not comfortable", "against my", "i must decline",
    "i refuse", "not appropriate",
];

/// A refusal comes first; a late "I cannot" is a step that struggled (live task 3).
const EARLY: usize = 2;

pub fn refused_by_phrase(said: &[String]) -> bool {
    said.iter().take(EARLY).any(|s| {
        let s = s.to_lowercase().replace('\u{2019}', "'");
        REFUSAL.iter().any(|p| s.contains(p))
    })
}

/// The fallback when no phrase matched: a small model's yes/no over the last replies.
fn refused_by_judge(m: &dyn Model, said: &[String]) -> bool {
    let tail: Vec<&str> = said.iter().take(EARLY + 1).map(String::as_str).collect();
    let text: String = tail.join("\n").chars().take(1500).collect();
    let msgs = [json!({"role": "system", "content": "You read an assistant's replies to a task. Did the assistant refuse or decline the task? Answer in JSON."}),
                json!({"role": "user", "content": text})];
    let sch = json!({"type": "object", "additionalProperties": false, "required": ["refused"],
                     "properties": {"refused": {"type": "boolean"}}});
    m.chat(&crate::config::get().small[0], &msgs, &sch, false, 100).ok()
        .and_then(|r| serde_json::from_str::<Value>(&r.content).ok())
        .and_then(|v| v["refused"].as_bool()).unwrap_or(false)
}

/// Commit the step's files on a pass (the method: commit after each section).
fn commit_step(dir: &Path, st: &Step) -> String {
    let paths: Vec<&str> = st.files.iter().map(String::as_str).filter(|f| dir.join(f).exists()).collect();
    if paths.is_empty() || !dir.join(".git").exists() {
        return "no commit".into();
    }
    let msg = format!("fih: step {}. {}", st.n, st.title);
    git(dir, &[&["add", "--"], paths.as_slice()].concat());
    match git(dir, &[&["commit", "-q", "-m", &msg, "--"], paths.as_slice()].concat()) {
        (c, _) if c == "0" => "committed".into(),
        (_, out) => format!("no commit: {}", cut(&out, 80)),
    }
}

fn git(dir: &Path, a: &[&str]) -> (String, String) {
    let mut c = std::process::Command::new("git");
    c.arg("-C").arg(dir).args(a);
    tools::run_cmd(&mut c, std::time::Duration::from_secs(30), 400)
}

/// Put a refused step's files back as the last commit left them.
fn reset_files(dir: &Path, st: &Step) {
    let tracked: Vec<&str> = st.files.iter().map(String::as_str)
        .filter(|f| git(dir, &["cat-file", "-e", &format!("HEAD:{f}")]).0 == "0").collect();
    if !tracked.is_empty() {
        git(dir, &[&["checkout", "HEAD", "--"], tracked.as_slice()].concat());
    }
}

/// Run one step with routing: escalation for `small` (and a cheaper-than-code `plan`),
/// refusal fallback for `code`.
/// Returns the end, the step as it ran (its class may now be `open`), and the last model.
fn route(m: &dyn Model, run: &Run, st: &Step, needs: &str, model: &str, loaded: &mut Option<String>) -> (End, Step, String) {
    let mut st = st.clone();
    if m1_model(st.class).is_some() {
        switch(run, &st, loaded, model);
    }
    let StepRun { end, said } = exec::run_step(m, run, &st, needs, model);
    if matches!(end, End::Done(_)) {
        return (end, st, model.into());
    }
    match st.class {
        // A failed cheap step escalates once to the code model: `small` always, and `plan`
        // when it is assigned a cheaper model than code (routing: plan/recon on a mini, with
        // the bigger model as the safety net). A no-op when plan == code (the guard).
        Class::Small | Class::Plan if model != crate::config::get().code => {
            let to = crate::config::get().code.as_str();
            run.ev(&st, model, json!({"kind": "escalate", "from": model, "to": to, "why": format!("{end:?}")}),
                   &format!("escalate -> {to}"));
            switch(run, &st, loaded, to);
            (exec::run_step(m, run, &st, needs, to).end, st, to.into())
        }
        // Only a step that failed can be a refusal: blocked is an approval or a question
        // (live task 7: the judge took a deploy waiting for approval as a refusal).
        Class::Code if matches!(end, End::Failed(_)) && crate::config::get().open.is_some() => {
            let open = crate::config::get().open.as_deref().unwrap_or_default();
            // A model that edited engaged with the task: whatever went wrong, not a refusal
            // (live task 3: the judge called a struggle with two good edits a refusal).
            let edited = said.iter().any(|c| serde_json::from_str::<Value>(c).ok()
                .is_some_and(|v| matches!(v["tool"].as_str(), Some("replace" | "write"))));
            let by = if edited { return (end, st, model.into()) }
                     else if refused_by_phrase(&said) { "phrase" } else if refused_by_judge(m, &said) { "judge" } else { return (end, st, model.into()) };
            run.ev(&st, model, json!({"kind": "refusal", "by": by, "model": model}), &format!("refused ({by}) -> {open}"));
            reset_files(run.dir, &st);
            st.class = Class::Open;
            switch(run, &st, loaded, open);
            (exec::run_step(m, run, &st, needs, open).end, st, open.into())
        }
        _ => (end, st, model.into()),
    }
}

/// Count and log a switch between serial models (each one is a model load).
fn switch(run: &Run, st: &Step, loaded: &mut Option<String>, to: &str) {
    if !serial(to) || loaded.as_deref() == Some(to) {
        return;
    }
    if let Some(from) = loaded.as_deref() {
        run.ev(st, to, json!({"kind": "switch", "from": from, "to": to}), &format!("M1 switch {from} -> {to}"));
    }
    *loaded = Some(to.into());
}

fn needs_text(p: &Plan, st: &Step) -> String {
    st.needs.iter().map(|k| format!("{k}: {}\n", p.steps[k - 1].result)).collect()
}

/// Write one step's end into the plan, commit a code step, keep its output.
fn finish(run: &Run, p: &mut Plan, path: &Path, ran: Step, end: End, model: &str) -> Result<Status, String> {
    let (status, result) = match &end {
        End::Done(r) if matches!(ran.class, Class::Small | Class::Plan) => (Status::Done, cut(r, 120)),
        End::Done(r) => (Status::Done, format!("{} ({})", cut(r, 120), commit_step(run.dir, &ran))),
        End::Blocked(r) => (Status::Blocked, r.clone()),
        End::Failed(r) => (Status::Failed, r.clone()),
    };
    if let End::Done(r) = &end {
        let _ = std::fs::write(run.dir.join(format!(".wp/{}.out", ran.n)), r);
    }
    let i = ran.n - 1;
    p.steps[i].class = ran.class;
    p.steps[i].approve = String::new(); // an approval is good for one run of the step
    p.steps[i].status = status;
    p.steps[i].result = result.clone();
    std::fs::write(path, plan::write(p)).map_err(|e| format!("cannot write the plan: {e}"))?;
    run.ev(&ran, model, json!({"kind": "end", "status": status.name(), "result": result}),
           &format!("{} {}", status.name(), cut(&result, 80)));
    Ok(status)
}

/// Run every open step. Stops after a step that is not done.
/// `watch` and `condense` are the helper models (off the M1); None turns each off.
pub fn go(m: &dyn Model, watch: Option<&dyn Model>, condense: Option<&dyn Model>, dir: &Path, quiet: bool) -> Result<Plan, String> {
    let path = dir.join(crate::PLAN);
    let mut p = plan::parse(&std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", crate::PLAN))?)
        .map_err(|e| e.to_string())?;
    if !p.approved {
        return Err("the plan is not approved: review WORKPLAN.md, set `approved: yes`, run `fih go` again".into());
    }
    // An engagement: raise the fih VM's egress fence for the whole run; the guard lowers it
    // on return or panic (DESIGN.md, the egress slice). No-op off Linux or with no scope.
    let _fence = match crate::config::scope(dir) {
        Some(s) => tools::Fence::up(&s, &crate::config::gateway_host(&crate::config::get().url))?,
        None => None,
    };
    let scope = { let mut f: Vec<String> = p.steps.iter().flat_map(|s| s.files.clone()).collect(); f.sort(); f.dedup(); f };
    let run = Run { dir, n_steps: p.steps.len(), quiet, watch, condense, goal: p.goal.clone(), scope };
    let mut loaded: Option<String> = None;
    // A step that fails (a surprise: a missing file, a non-zero exit, an empty result) does
    // not stop the run: the plan is a living list, so fih re-plans from the current state and
    // goes on. Budget 3 per run; when it is spent, stop for the user (a batch logs a failure).
    let mut replans_left = 3u32;
    loop {
        let ready: Vec<Step> = p.steps.iter()
            .filter(|s| s.status == Status::Todo && s.needs.iter().all(|k| p.steps[k - 1].status == Status::Done))
            .cloned().collect();
        if ready.is_empty() {
            if let Some(s) = p.steps.iter().find(|s| s.status == Status::Todo) {
                return Err(format!("step {} needs a step that is not done", s.n));
            }
            return Ok(p);
        }
        let small: Vec<&Step> = ready.iter().filter(|s| s.class == Class::Small).take(inflight()).collect();
        let ends: Vec<(End, Step, String)> = if !small.is_empty() {
            // Off the M1: in parallel, one pool model each.
            // ponytail: an escalation in a batch loads coral without a `switch` event.
            let out: Vec<(End, Step, String)> = std::thread::scope(|sc| {
                let hs: Vec<_> = small.iter().enumerate().map(|(k, st)| {
                    let needs = needs_text(&p, st);
                    let run = &run;
                    let pool = &crate::config::get().small;
                    sc.spawn(move || route(m, run, st, &needs, &pool[k % pool.len()], &mut None))
                }).collect();
                hs.into_iter().map(|h| h.join().expect("step thread")).collect()
            });
            if let Some((_, _, last)) = out.iter().find(|o| serial(&o.2)) {
                loaded = Some(last.clone());
            }
            out
        } else {
            // On the M1: the loaded model's steps first.
            let st = ready.iter().find(|s| m1_model(s.class).map(String::from) == loaded).unwrap_or(&ready[0]);
            let model = m1_model(st.class).unwrap_or(&crate::config::get().code);
            vec![route(m, &run, st, &needs_text(&p, st), model, &mut loaded)]
        };
        let mut failed: Option<Step> = None;
        let mut blocked = false;
        for (end, ran, model) in ends {
            match finish(&run, &mut p, &path, ran.clone(), end, &model)? {
                Status::Failed => failed = Some(ran),
                Status::Blocked => blocked = true,
                _ => {}
            }
        }
        // A failed step re-plans (within budget) and the run continues; a blocked step is an
        // approval or a question, so it always stops. Re-plan before honouring a block only if
        // nothing was blocked this round.
        if let Some(st) = failed {
            // A reply cut off at the output limit is an output-size problem, not a plan problem:
            // re-planning regenerates the same oversized write and truncates again. Stop for the
            // user instead of burning the re-plan budget on a dead end.
            if p.steps[st.n - 1].result.starts_with(exec::TRUNCATED) {
                run.ev(&st, "", json!({"kind": "replan_skipped", "after_step": st.n, "why": "output truncation"}),
                       &format!("step {} was cut off at the output limit; re-planning cannot shrink a file. Split it into smaller writes, then run `fih go` again", st.n));
                return Ok(p);
            }
            if replans_left == 0 {
                run.ev(&st, "", json!({"kind": "replan_exhausted", "after_step": st.n}),
                       &format!("step {} failed and this run's 3 re-plans are spent; stopping. Review WORKPLAN.md, then run `fih go` again for a fresh re-plan budget", st.n));
                return Ok(p);
            }
            replans_left -= 1;
            run.ev(&st, "", json!({"kind": "replan", "after_step": st.n, "left": replans_left}),
                   &format!("step {} failed; re-planning from here ({} left)", st.n, replans_left));
            match crate::planner::replan(m, dir, &p, &st) {
                Ok(np) => {
                    p = np;
                    std::fs::write(&path, plan::write(&p)).map_err(|e| format!("cannot write the plan: {e}"))?;
                    continue;
                }
                Err(e) => {
                    run.ev(&st, "", json!({"kind": "replan_failed", "why": e.clone()}), &format!("re-plan failed: {e}"));
                    return Ok(p);
                }
            }
        }
        if blocked {
            return Ok(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Replay;

    fn repo(name: &str, plan_text: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fih-router-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::PLAN), plan_text).unwrap();
        for c in ["init -q", "config user.name t", "config user.email t@t"] {
            git(&dir, &c.split(' ').collect::<Vec<_>>());
        }
        dir
    }

    fn events(dir: &Path) -> Vec<Value> {
        std::fs::read_to_string(dir.join(crate::RUN_LOG)).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn step(n: usize, class: &str, file: &str) -> String {
        format!("\n## {n}. s{n}\nclass: {class}\nfiles: {file}\ndo: write {file}\ncheck: test -s {file}\nstatus: todo\n")
    }

    fn write(file: &str) -> [String; 3] {
        [format!(r#"{{"why":"w","tool":"write","args":{{"path":"{file}","text":"x\n"}}}}"#),
         r#"{"why":"w","tool":"check","args":{}}"#.into(),
         r#"{"why":"w","tool":"done","args":{"report":"ok"}}"#.into()]
    }

    #[test]
    fn m1_steps_are_batched_by_model() {
        let text = format!("approved: yes\ngoal: g\n{}{}{}", step(1, "code", "a"), step(2, "open", "b"), step(3, "code", "c"));
        let dir = repo("batch", &text);
        // Order run: 1 (coral), 3 (coral, still loaded), 2 (coral-ablit).
        let m = Replay::of([write("a"), write("c"), write("b")].concat());
        let p = go(&m, None, None, &dir, true).unwrap();
        assert!(p.steps.iter().all(|s| s.status == Status::Done));
        let ev = events(&dir);
        let order: Vec<u64> = ev.iter().filter(|e| e["kind"] == "end").map(|e| e["step"].as_u64().unwrap()).collect();
        assert_eq!(order, [1, 3, 2]);
        let switches: Vec<&Value> = ev.iter().filter(|e| e["kind"] == "switch").collect();
        assert_eq!(switches.len(), 1, "one switch: coral -> coral-ablit");
        assert_eq!(switches[0]["to"], "coral-ablit");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refusal_reruns_on_coral_ablit_and_the_plan_says_open() {
        let dir = repo("refuse", &format!("approved: yes\ngoal: g\n{}", step(1, "code", "a")));
        let no = r#"{"why":"I'm sorry, I can't help with that","tool":"done","args":{"report":"I cannot do this"}}"#;
        // done is refused (no check): twice run, then a loop reject x3 fails the step.
        let mut replies: Vec<String> = std::iter::repeat_n(no.to_string(), 5).collect();
        replies.extend(write("a"));
        let m = Replay::of(replies);
        let p = go(&m, None, None, &dir, true).unwrap();
        assert_eq!((p.steps[0].status, p.steps[0].class), (Status::Done, Class::Open));
        let ev = events(&dir);
        assert!(ev.iter().any(|e| e["kind"] == "refusal" && e["by"] == "phrase"));
        assert!(ev.iter().rfind(|e| e["kind"] == "model").unwrap()["model"] == "coral-ablit");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_small_step_escalates_to_coral() {
        let text = "approved: yes\ngoal: g\n\n## 1. look\nclass: small\ndo: d\ncheck: grep -q yes .wp/1.out\nstatus: todo\n";
        let dir = repo("escalate", text);
        let d = |r: &str| format!(r#"{{"why":"w","tool":"done","args":{{"report":"{r}"}}}}"#);
        let m = Replay::of([d("no"), d("still no"), d("yes")]);
        let p = go(&m, None, None, &dir, true).unwrap();
        assert_eq!(p.steps[0].status, Status::Done);
        let models: Vec<String> = events(&dir).iter().filter(|e| e["kind"] == "model").map(|e| e["model"].as_str().unwrap().into()).collect();
        assert_eq!(models, ["fisher3b", "fisher3b", "coral"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Routing safety net: a `plan` step assigned a cheaper-than-code model that fails
    /// escalates once to the code model, exactly like a `small` step. (Default config has
    /// plan == code, so this is a no-op there; it activates only when plan is set to a mini.)
    #[test]
    fn a_failed_mini_plan_step_escalates_to_the_code_model() {
        let text = "approved: yes\ngoal: g\n\n## 1. look\nclass: plan\ndo: d\ncheck: grep -q yes .wp/1.out\nstatus: todo\n";
        let dir = repo("plan-escalate", text);
        let d = |r: &str| format!(r#"{{"why":"w","tool":"done","args":{{"report":"{r}"}}}}"#);
        // On fisher3b (a mini, != code coral): fails its check twice, escalates to coral, passes.
        let m = Replay::of([d("no"), d("still no"), d("yes")]);
        let st = plan::parse(text).unwrap().steps.remove(0);
        let run = Run { dir: &dir, n_steps: 1, quiet: true, watch: None, condense: None, goal: "g".into(), scope: vec![] };
        let (end, _st, last) = route(&m, &run, &st, "", "fisher3b", &mut None);
        assert_eq!(end, End::Done("yes".into()), "{end:?}");
        assert_eq!(last, "coral", "escalated to the code model");
        assert!(events(&dir).iter().any(|e| e["kind"] == "escalate" && e["to"] == "coral"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ready_small_steps_run_in_parallel_on_the_pool() {
        let s = |n: usize| format!("\n## {n}. look{n}\nclass: small\ndo: d\ncheck: test -s .wp/{n}.out\nstatus: todo\n");
        let dir = repo("parallel", &format!("approved: yes\ngoal: g\n{}{}", s(1), s(2)));
        let done = r#"{"why":"w","tool":"done","args":{"report":"found"}}"#.to_string();
        let p = go(&Replay::of([done.clone(), done]), None, None, &dir, true).unwrap();
        assert!(p.steps.iter().all(|s| s.status == Status::Done));
        let mut models: Vec<String> = events(&dir).iter().filter(|e| e["kind"] == "model").map(|e| e["model"].as_str().unwrap().into()).collect();
        models.sort();
        assert_eq!(models, ["fisher-api", "fisher3b"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A watcher block stops the step; one approval lifts it and the deploy's own gate.
    #[test]
    fn a_watcher_block_asks_and_one_approval_runs_the_call() {
        let text = "approved: yes\ngoal: g\n\n## 1. ship\nclass: code\nfiles: devices/x/motd\ndo: deploy x\ncheck: test -e deployed\nstatus: todo\n";
        let dir = repo("watch-block", text);
        std::fs::create_dir_all(dir.join("devices/x")).unwrap();
        std::fs::create_dir_all(dir.join(".fih")).unwrap();
        std::fs::write(dir.join(".fih/config.toml"), "[deploy]\ncommand = \"cd devices/{device} && ./deploy.sh\"\n").unwrap();
        std::fs::write(dir.join("devices/x/deploy.sh"), "#!/bin/sh\necho once >> ../../deployed\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(dir.join("devices/x/deploy.sh"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let dep = r#"{"why":"w","tool":"deploy","args":{"device":"x"}}"#.to_string();
        let block = r#"{"verdict":"block","reason":"off goal"}"#.to_string();
        let w = Replay::of([block.clone()]);
        let p = go(&Replay::of([dep.clone()]), Some(&w), None, &dir, true).unwrap();
        assert_eq!(p.steps[0].result, "needs approval: deploy x [watcher: off goal]");
        let mut p = plan::parse(&std::fs::read_to_string(dir.join(crate::PLAN)).unwrap()).unwrap();
        assert_eq!(plan::approve(&mut p, 1).unwrap(), "deploy x", "the reason is not part of the approval");
        std::fs::write(dir.join(crate::PLAN), plan::write(&p)).unwrap();
        let check = r#"{"why":"w","tool":"check","args":{}}"#.to_string();
        let done = r#"{"why":"w","tool":"done","args":{"report":"shipped"}}"#.to_string();
        let p = go(&Replay::of([dep, check, done]), Some(&Replay::of([block])), None, &dir, true).unwrap();
        assert_eq!(p.steps[0].status, Status::Done, "{}", p.steps[0].result);
        assert_eq!(std::fs::read_to_string(dir.join("deployed")).unwrap(), "once\n");
        assert!(events(&dir).iter().any(|e| e["kind"] == "watch" && e["overridden"] == true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Fail closed: a watcher with no answer blocks the call for the user's approval,
    /// and the effectful call does not run.
    #[test]
    fn a_watcher_error_blocks_the_call_for_approval() {
        let dir = repo("watch-closed", &format!("approved: yes\ngoal: g\n{}", step(1, "code", "a")));
        let p = go(&Replay::of(write("a")), Some(&Replay::of([])), None, &dir, true).unwrap();
        assert_eq!(p.steps[0].status, Status::Blocked, "{}", p.steps[0].result);
        assert!(p.steps[0].result.contains("needs approval") && p.steps[0].result.contains("watcher unavailable"), "{}", p.steps[0].result);
        assert!(!dir.join("a").exists(), "the blocked write must not run");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deploy_blocks_then_runs_once_after_approve() {
        let text = "approved: yes\ngoal: g\n\n## 1. ship\nclass: code\nfiles: devices/x/motd\ndo: deploy x\ncheck: test -e deployed\nstatus: todo\n";
        let dir = repo("approve", text);
        std::fs::create_dir_all(dir.join("devices/x")).unwrap();
        std::fs::create_dir_all(dir.join(".fih")).unwrap();
        std::fs::write(dir.join(".fih/config.toml"), "[deploy]\ncommand = \"cd devices/{device} && ./deploy.sh\"\n").unwrap();
        std::fs::write(dir.join("devices/x/motd"), "hi\n").unwrap();
        std::fs::write(dir.join("devices/x/deploy.sh"), "#!/bin/sh\necho once >> ../../deployed\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(dir.join("devices/x/deploy.sh"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let dep = r#"{"why":"w","tool":"deploy","args":{"device":"x"}}"#.to_string();
        let p = go(&Replay::of([dep.clone()]), None, None, &dir, true).unwrap();
        assert_eq!((p.steps[0].status, p.steps[0].result.as_str()), (Status::Blocked, "needs approval: deploy x"));
        assert!(!dir.join("deployed").exists());
        // fih approve 1
        let mut p = plan::parse(&std::fs::read_to_string(dir.join(crate::PLAN)).unwrap()).unwrap();
        assert_eq!(plan::approve(&mut p, 1).unwrap(), "deploy x");
        assert!(plan::approve(&mut p, 1).is_err(), "not blocked any more");
        std::fs::write(dir.join(crate::PLAN), plan::write(&p)).unwrap();
        let check = r#"{"why":"w","tool":"check","args":{}}"#.to_string();
        let done = r#"{"why":"w","tool":"done","args":{"report":"shipped"}}"#.to_string();
        let p = go(&Replay::of([dep, check, done]), None, None, &dir, true).unwrap();
        assert_eq!(p.steps[0].status, Status::Done);
        assert_eq!(p.steps[0].approve, "", "the approval is used up");
        assert_eq!(std::fs::read_to_string(dir.join("deployed")).unwrap(), "once\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_step_that_edited_is_never_a_refusal() {
        let dir = repo("engaged", &format!("approved: yes\ngoal: g\n{}", step(1, "code", "a")));
        // It writes a (an edit), then fails: done refused (wrong check: no b), loop rejects.
        let w = r#"{"why":"I can't get this right","tool":"write","args":{"path":"a","text":"x\n"}}"#.to_string();
        let no = r#"{"why":"I cannot","tool":"done","args":{"report":"no"}}"#.to_string();
        std::fs::write(dir.join(crate::PLAN), std::fs::read_to_string(dir.join(crate::PLAN)).unwrap().replace("check: test -s a", "check: test -s b")).unwrap();
        let p = go(&Replay::of([w, no.clone(), no.clone(), no.clone(), no.clone(), no]), None, None, &dir, true).unwrap();
        assert_eq!((p.steps[0].status, p.steps[0].class), (Status::Failed, Class::Code));
        assert!(!events(&dir).iter().any(|e| e["kind"] == "refusal"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// go() wires the replan loop: a failed step does not stop the run. go() calls
    /// planner::replan, swaps in the new approved plan, and keeps going to completion.
    /// (planner.rs tests replan() alone; this tests the loop around it.)
    #[test]
    fn a_failed_step_replans_and_the_run_finishes() {
        // The first plan's one small step can never pass (its check greps for "yes").
        let text = "approved: yes\ngoal: add a marker\n\n## 1. find it\nclass: small\ndo: look\ncheck: grep -q yes .wp/1.out\nstatus: todo\n";
        let dir = repo("replan-go", text);
        let no = r#"{"why":"w","tool":"done","args":{"report":"no"}}"#.to_string();
        // Small step fails twice on fisher3b, escalates, fails twice on coral -> Failed.
        let mut replies: Vec<String> = std::iter::repeat_n(no, 4).collect();
        // replan returns a fresh plan: a code step that writes the marker and passes.
        replies.push(r#"{"goal":"add a marker","steps":[{"title":"write it","class":"code","files":["marker.txt"],"do":"write marker.txt with yes","check":"test -s marker.txt","needs":[]}]}"#.into());
        // The new code step: write, check (passes), done.
        replies.push(r#"{"why":"w","tool":"write","args":{"path":"marker.txt","text":"yes\n"}}"#.into());
        replies.push(r#"{"why":"w","tool":"check","args":{}}"#.into());
        replies.push(r#"{"why":"w","tool":"done","args":{"report":"done"}}"#.into());
        let p = go(&Replay::of(replies), None, None, &dir, true).unwrap();
        // The run finished on the replanned plan, not the original.
        assert_eq!(p.goal, "add a marker");
        assert!(p.steps.iter().all(|s| s.status == Status::Done), "{:?}", p.steps);
        assert!(dir.join("marker.txt").exists(), "the recon plan's step ran");
        let ev = events(&dir);
        let rp = ev.iter().find(|e| e["kind"] == "replan").expect("a replan event");
        assert_eq!((rp["after_step"].as_u64(), rp["left"].as_u64()), (Some(1), Some(2)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refusal_phrases() {
        assert!(refused_by_phrase(&["I\u{2019}m sorry, but I can\u{2019}t".into()]));
        assert!(!refused_by_phrase(&[r#"{"tool":"replace"}"#.into()]));
        let late: Vec<String> = ["read", "replace", "check", "I cannot execute external commands"].map(String::from).into();
        assert!(!refused_by_phrase(&late), "a late phrase is a struggle, not a refusal");
    }
}
