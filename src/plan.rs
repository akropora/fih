//! WORKPLAN.md: the whole state of a run (DESIGN.md topic 4).
//!
//! A strict markdown subset. `parse` names the line of the first error;
//! `write` gives the canonical text, so `write(parse(t)) == t` for a canonical `t`.

use std::fmt;

pub const MAX_STEPS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Class {
    Small,
    Code,
    Open,
    Plan,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Status {
    Todo,
    Done,
    Failed,
    Blocked,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Small => "small",
            Class::Code => "code",
            Class::Open => "open",
            Class::Plan => "plan",
        }
    }
    fn from(s: &str) -> Option<Class> {
        [Class::Small, Class::Code, Class::Open, Class::Plan].into_iter().find(|c| c.name() == s)
    }
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Todo => "todo",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Blocked => "blocked",
        }
    }
    fn from(s: &str) -> Option<Status> {
        [Status::Todo, Status::Done, Status::Failed, Status::Blocked].into_iter().find(|c| c.name() == s)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub approved: bool,
    pub goal: String,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub n: usize,
    pub title: String,
    pub class: Class,
    pub needs: Vec<usize>,
    pub files: Vec<String>,
    /// The `do:` line.
    pub action: String,
    pub check: String,
    pub status: Status,
    pub result: String,
    /// An action the user approved for this step (`fih approve <n>`), e.g. `deploy api`.
    /// One use: the router clears it when the step ends.
    pub approve: String,
}

#[derive(Debug, PartialEq)]
pub struct ParseError {
    pub line: usize,
    pub msg: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "WORKPLAN.md:{}: {}", self.line, self.msg)
    }
}

const STEP_KEYS: [&str; 8] = ["class", "needs", "files", "do", "check", "status", "result", "approve"];

fn err<T>(line: usize, msg: impl Into<String>) -> Result<T, ParseError> {
    Err(ParseError { line, msg: msg.into() })
}

/// Fields of the section being read: (key, value, line).
type Fields = Vec<(String, String, usize)>;

fn take(fields: &Fields, key: &str) -> Option<(String, usize)> {
    fields.iter().find(|f| f.0 == key).map(|f| (f.1.clone(), f.2))
}

fn list(v: &str) -> Vec<String> {
    v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

pub fn parse(text: &str) -> Result<Plan, ParseError> {
    let mut header: Fields = Vec::new();
    // (n, title, header line, fields)
    let mut sections: Vec<(usize, String, usize, Fields)> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let ln = i + 1;
        let line = raw.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("## ") {
            let Some((num, title)) = rest.split_once(". ") else {
                return err(ln, "a step header is `## <n>. <title>`");
            };
            let want = sections.len() + 1;
            if num.parse::<usize>() != Ok(want) {
                return err(ln, format!("step number must be {want}, got `{num}`"));
            }
            if title.trim().is_empty() {
                return err(ln, "step title is empty");
            }
            if want > MAX_STEPS {
                return err(ln, format!("more than {MAX_STEPS} steps; split the goal into phases"));
            }
            sections.push((want, title.trim().to_string(), ln, Vec::new()));
            continue;
        }
        let Some((key, val)) = line.split_once(':') else {
            return err(ln, "expected `key: value`");
        };
        let (key, val) = (key.trim(), val.trim());
        let (fields, allowed): (&mut Fields, &[&str]) = match sections.last_mut() {
            Some(s) => (&mut s.3, &STEP_KEYS),
            None => (&mut header, &["approved", "goal"]),
        };
        if !allowed.contains(&key) {
            return err(ln, format!("unknown key `{key}`; expected one of {}", allowed.join(", ")));
        }
        if let Some((_, first)) = take(fields, key) {
            return err(ln, format!("`{key}` given twice (first on line {first})"));
        }
        fields.push((key.to_string(), val.to_string(), ln));
    }

    let approved = match take(&header, "approved") {
        Some((v, _)) if v == "yes" => true,
        Some((v, _)) if v == "no" => false,
        Some((v, l)) => return err(l, format!("approved must be yes or no, got `{v}`")),
        None => return err(1, "missing `approved: yes|no`"),
    };
    let goal = match take(&header, "goal") {
        Some((v, _)) if !v.is_empty() => v,
        Some((_, l)) => return err(l, "goal is empty"),
        None => return err(1, "missing `goal:`"),
    };
    if sections.is_empty() {
        return err(text.lines().count().max(1), "no steps; a step starts with `## 1. <title>`");
    }

    let mut steps = Vec::new();
    for (n, title, hl, f) in sections {
        let need = |key: &str| match take(&f, key) {
            Some((v, l)) if v.is_empty() && key != "result" => err(l, format!("step {n}: `{key}` is empty")),
            Some((v, _)) => Ok(v),
            None => err(hl, format!("step {n}: missing `{key}`")),
        };
        let (cv, cl) = (need("class")?, take(&f, "class").unwrap().1);
        let Some(class) = Class::from(&cv) else {
            return err(cl, format!("class must be small, code, open or plan, got `{cv}`"));
        };
        let action = need("do")?;
        let check = need("check")?;
        let (sv, sl) = (need("status")?, take(&f, "status").unwrap().1);
        let Some(status) = Status::from(&sv) else {
            return err(sl, format!("status must be todo, done, failed or blocked, got `{sv}`"));
        };
        // files must be inside the repo: write() refuses an absolute or `..` path, and also a
        // path not in this list, so an out-of-repo entry leaves no legal write and the step
        // deadlocks. Catch it here (seen live: a planner put `/tmp/x.py` in files).
        let files = match take(&f, "files") {
            Some((v, l)) => {
                let fs = list(&v);
                for p in &fs {
                    if !crate::tools::stays_inside(p) {
                        return err(l, format!("step {n}: file `{p}` must be inside the repo (no leading `/`, no `..`)"));
                    }
                }
                fs
            }
            None => Vec::new(),
        };
        let mut needs = Vec::new();
        if let Some((v, l)) = take(&f, "needs") {
            for s in list(&v) {
                match s.parse::<usize>() {
                    Ok(k) if k >= 1 && k < n => needs.push(k),
                    _ => return err(l, format!("step {n}: needs `{s}` is not an earlier step")),
                }
            }
        }
        steps.push(Step {
            n,
            title,
            class,
            needs,
            files,
            action,
            check,
            status,
            result: take(&f, "result").map(|(v, _)| v).unwrap_or_default(),
            approve: take(&f, "approve").map(|(v, _)| v).unwrap_or_default(),
        });
    }
    Ok(Plan { approved, goal, steps })
}

#[allow(dead_code)]
/// One line: a newline in a value would break the format, so it becomes a space.
fn flat(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[allow(dead_code)] // the executor (build phase 3) writes status back
pub fn write(p: &Plan) -> String {
    let mut s = format!("approved: {}\ngoal: {}\n", if p.approved { "yes" } else { "no" }, flat(&p.goal));
    for st in &p.steps {
        s += &format!("\n## {}. {}\nclass: {}\n", st.n, flat(&st.title), st.class.name());
        if !st.needs.is_empty() {
            let n: Vec<String> = st.needs.iter().map(|k| k.to_string()).collect();
            s += &format!("needs: {}\n", n.join(", "));
        }
        if !st.files.is_empty() {
            s += &format!("files: {}\n", flat(&st.files.join(", ")));
        }
        s += &format!("do: {}\ncheck: {}\nstatus: {}\n", flat(&st.action), flat(&st.check), st.status.name());
        if !st.result.is_empty() {
            s += &format!("result: {}\n", flat(&st.result));
        }
        if !st.approve.is_empty() {
            s += &format!("approve: {}\n", flat(&st.approve));
        }
    }
    s
}

/// `fih approve <n>`: a step blocked on "needs approval: <action>" gets `approve: <action>`
/// and goes back to todo. The approval is a write to the plan (DESIGN.md topic 7).
pub fn approve(p: &mut Plan, n: usize) -> Result<String, String> {
    let st = p.steps.get_mut(n.wrapping_sub(1)).ok_or(format!("no step {n}"))?;
    let Some(action) = st.result.strip_prefix("needs approval: ").filter(|_| st.status == Status::Blocked) else {
        return Err(format!("step {n} is not waiting for an approval (status {}, result `{}`)", st.status.name(), st.result));
    };
    st.approve = action.split(crate::exec::WATCHER).next().unwrap_or(action).to_string();
    st.status = Status::Todo;
    st.result = String::new();
    Ok(st.approve.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "approved: no
goal: fix the off-by-one in api

## 1. Find the bug
class: small
files: devices/api/bin/gateway
do: grep for the loop over ROUTES and report its line
check: test -s .wp/1.out
status: done
result: line 402

## 2. Fix it
class: code
needs: 1
files: devices/api/bin/gateway, devices/api/README.md
do: change range(n) to range(n + 1) on line 402
check: ./devices/api/bin/gateway --selftest
status: todo
";

    #[test]
    fn canonical_plan_round_trips() {
        let p = parse(GOOD).unwrap();
        assert_eq!(write(&p), GOOD);
        assert_eq!(parse(&write(&p)).unwrap(), p);
        assert_eq!(p.steps[1].needs, vec![1]);
        assert_eq!(p.steps[1].files.len(), 2);
        assert_eq!(p.steps[1].class, Class::Code);
        assert!(!p.approved);
    }

    #[test]
    fn writer_flattens_newlines() {
        let mut p = parse(GOOD).unwrap();
        p.steps[0].result = "two\nlines".into();
        assert_eq!(parse(&write(&p)).unwrap().steps[0].result, "two lines");
    }

    /// Each bad plan names the line of its first error.
    #[test]
    fn bad_plan_names_its_line() {
        let cases: [(&str, &str, usize, &str); 9] = [
            ("approved: no", "approved: maybe", 1, "yes or no"),
            ("class: code", "class: big", 13, "class must be"),
            ("check: ./devices/api/bin/gateway --selftest\n", "", 12, "missing `check`"),
            ("needs: 1", "needs: 2", 14, "not an earlier step"),
            ("needs: 1", "needs: 1\nneeds: 1", 15, "given twice (first on line 14)"),
            ("## 2. Fix it", "## 3. Fix it", 12, "must be 2"),
            ("status: todo", "status: running", 18, "status must be"),
            ("do: grep", "colour: red\ndo: grep", 7, "unknown key `colour`"),
            ("check: test -s .wp/1.out", "check:", 8, "`check` is empty"),
        ];
        for (from, to, line, msg) in cases {
            let bad = GOOD.replacen(from, to, 1);
            let e = parse(&bad).unwrap_err();
            assert_eq!(e.line, line, "{from:?} -> {to:?}: {e}");
            assert!(e.msg.contains(msg), "{from:?} -> {to:?}: {e}");
        }
    }

    #[test]
    fn files_must_be_inside_the_repo() {
        let drive = if cfg!(windows) { "files: C:/tmp/x.py\n" } else { "files: /tmp/x.py\n" };
        for bad in ["files: /tmp/x.py\n", "files: ../x.py\n", drive] {
            let p = GOOD.replacen("files: devices/api/bin/gateway\n", bad, 1);
            assert!(parse(&p).unwrap_err().msg.contains("inside the repo"), "{bad:?}");
        }
    }

    #[test]
    fn step_cap_and_empty_plan() {
        let mut p = parse(GOOD).unwrap();
        let base = p.steps[0].clone();
        p.steps = (1..=11).map(|n| Step { n, needs: vec![], ..base.clone() }).collect();
        assert!(parse(&write(&p)).unwrap_err().msg.contains("more than 10"));
        assert!(parse("approved: no\ngoal: g\n").unwrap_err().msg.contains("no steps"));
    }
}
