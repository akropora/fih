//! The TUI (DESIGN.md topic 7, layout B): one column, a stream. Finished steps fold to
//! one line, the current step shows its calls, an approval is a numbered box, a status
//! line sits at the bottom.
//!
//! Two ways in:
//! - `fih ui`: a viewer for the plan in this folder.
//! - `fih` alone: a session, like `claude`. An input line takes a request; each request
//!   is one turn: plan, review, run. A new request archives the turn to .wp/turns/<k>/,
//!   and the planner reads the archived turns as the session so far.
//!
//! It only reads files (WORKPLAN.md, .wp/run.jsonl, the turns) and an approval is a
//! write to the plan. The planner and `fih go` run as child processes.

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::exec::cut;
use crate::os::{self, Proc};
use crate::plan::{self, Class, Plan, Status};

/// Calls shown for the current step.
const TAIL: usize = 12;
/// The spinner, one frame per 100 ms redraw.
const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// A line stays bright this long after its event, then dims.
const FRESH_MS: u64 = 1500;

pub fn spin(now_ms: u64) -> &'static str {
    SPIN[(now_ms / 100) as usize % SPIN.len()]
}

/// "", ".", "..", "..." in turn: thinking dots.
fn dots(now_ms: u64) -> &'static str {
    ["", ".", "..", "..."][(now_ms / 400) as usize % 4]
}

fn secs_since(ts: Option<u64>, now: u64) -> u64 {
    ts.map_or(0, |t| now.saturating_sub(t) / 1000)
}
/// Lines of a read step's answer shown in the stream.
const ANSWER_LINES: usize = 20;
pub const TURNS: &str = ".wp/turns";
const PROMPT_FILE: &str = ".wp/prompt.txt";
/// Written when Esc stops the planner or the run.
const INTERRUPTED: &str = ".wp/interrupted";

#[derive(Debug, PartialEq)]
pub enum Ask {
    /// The plan is not approved yet.
    Plan,
    /// A step is blocked on an action that needs the user's approval.
    Step(usize, String),
}

pub struct View {
    pub lines: Vec<Line<'static>>,
    pub ask: Option<Ask>,
    pub status: String,
    /// The session's input line and its cursor (a char index); None in the viewer.
    pub input: Option<(String, usize)>,
    /// Shown in the input box's title: the slash commands and skills that match.
    pub hint: String,
}

fn dim(s: String) -> Span<'static> {
    Span::styled(s, Style::default().fg(Color::DarkGray))
}

/// Split text into lines of at most `w` chars (an answer is shown in full, not cut).
fn wrap(text: &str, w: usize) -> Vec<String> {
    let w = w.max(20);
    let mut out = Vec::new();
    for raw in text.lines() {
        let mut line = String::new();
        for word in raw.split(' ') {
            if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > w {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        out.push(line);
    }
    out
}

/// One event of the current step, as one line. None: not shown. `fresh`: just happened,
/// shown bright before it dims.
fn event_line(e: &Value, fresh: bool) -> Option<Line<'static>> {
    let s = |k: &str| e[k].as_str().unwrap_or("").to_string();
    let text = match e["kind"].as_str()? {
        "tool" if s("tool") == "check" => {
            let r = s("result");
            let pass = r.starts_with("check pass");
            return Some(Line::from(vec![Span::raw("    "), Span::styled(
                if pass { "check pass".to_string() } else { format!("check FAIL  {}", cut(&r, 70)) },
                Style::default().fg(if pass { Color::Green } else { Color::Red }))]));
        }
        "tool" => {
            let a = &e["args"];
            let target = a["path"].as_str().or(a["host"].as_str()).or(a["url"].as_str()).or(a["device"].as_str())
                .or(a["question"].as_str()).unwrap_or("");
            let target = cut(target, 70);
            let ok = e["ok"] == true;
            let mut l = format!("{} {target}", s("tool"));
            if !ok {
                l += &format!("   {}", cut(&s("result"), 70));
            }
            let style = Style::default().fg(if ok { Color::Reset } else { Color::Yellow });
            return Some(Line::from(vec![Span::raw("    "), Span::styled(l, if fresh { style.add_modifier(Modifier::BOLD) } else { style })]));
        }
        "watch" => format!("watcher: {}{}  {}", s("verdict"),
                           if e["overridden"] == true { " (approved)" } else if s("mode") == "shadow" { " (shadow)" } else { "" },
                           cut(&s("reason"), 60)),
        "reject" => format!("rejected: {}", cut(&s("why"), 80)),
        "switch" => format!("switch {} -> {} (a model load)", s("from"), s("to")),
        "escalate" => format!("escalate {} -> {}", s("from"), s("to")),
        "refusal" => format!("refused ({}) -> {}", s("by"), crate::config::get().open.as_deref().unwrap_or("-")),
        _ => return None,
    };
    Some(Line::from(vec![Span::raw("    "), if fresh { Span::styled(text, Style::default().fg(Color::White)) } else { dim(text) }]))
}

/// What the running step waits for, from its last event: the model's next call, or the
/// tool the model just chose.
fn pending_line(mine: &[&Value], model: &str, now: u64) -> Line<'static> {
    let last = mine.last();
    let since = secs_since(last.and_then(|e| e["ts"].as_u64()), now);
    let what = match last {
        Some(e) if e["kind"] == "model" => {
            let tool = e["content"].as_str().and_then(|c| serde_json::from_str::<Value>(c).ok())
                .and_then(|v| v["tool"].as_str().map(String::from)).unwrap_or_else(|| "the call".into());
            if tool == "check" { "running the check".to_string() } else { format!("running {tool}") }
        }
        _ if model.is_empty() => "starting".to_string(),
        _ => format!("{model} is choosing the next call"),
    };
    Line::from(vec![Span::raw("    "), Span::styled(format!("{} {what} · {since}s", spin(now)), Style::default().fg(Color::Cyan))])
}

/// The step lines of one plan: done steps fold, the current one shows its calls, a done
/// read step shows its answer. `live`: the time now, while a run goes on (spinner,
/// timers, the pending line); None for a finished or archived turn.
fn step_lines(p: &Plan, events: &[Value], width: usize, live: Option<u64>) -> Vec<Line<'static>> {
    let n = p.steps.len();
    let mut lines = Vec::new();
    // While a run goes on, the first open step is the one it works on, events or not.
    let first_todo = p.steps.iter().find(|s| s.status == Status::Todo).map(|s| s.n);
    for st in &p.steps {
        let mine: Vec<&Value> = events.iter().filter(|e| e["step"] == st.n).collect();
        // Events since the step's last end: a rerun (after an approval) starts fresh.
        let since = mine.iter().rposition(|e| e["kind"] == "end").map_or(0, |i| i + 1);
        let model = mine.iter().rev().find(|e| e["kind"] == "model").and_then(|e| e["model"].as_str()).unwrap_or("");
        let current = st.status == Status::Todo && (since < mine.len() || (live.is_some() && first_todo == Some(st.n)));
        let mut head = format!("[{}/{n} {:<5} {:<11}] {}", st.n, st.class.name(), model, st.title);
        if let (true, Some(now), Some(first)) = (current, live, mine.get(since)) {
            head += &format!(" · {}s", secs_since(first["ts"].as_u64(), now));
        }
        let (mark, color) = match st.status {
            Status::Done => ("✓", Color::Green),
            Status::Failed => ("✗", Color::Red),
            Status::Blocked => ("‖", Color::Yellow),
            Status::Todo if current => (live.map_or("●", spin), Color::Cyan),
            Status::Todo => ("○", Color::DarkGray),
        };
        let small = matches!(st.class, Class::Small | Class::Plan);
        let answer = (st.status == Status::Done && small).then(|| mine.iter().rev()
            .find(|e| e["kind"] == "tool" && e["tool"] == "done" && e["ok"] == true)
            .and_then(|e| e["args"]["report"].as_str().map(String::from))).flatten();
        let mut spans = vec![Span::styled(format!("{mark} "), Style::default().fg(color)), Span::raw(head)];
        if !st.result.is_empty() && answer.is_none() {
            spans.push(dim(format!("   -> {}", cut(&st.result, 80))));
        }
        lines.push(Line::from(spans));
        // Under review, each step shows what it will do: what is approved is what is seen.
        if !p.approved {
            let mut detail = Vec::new();
            if !st.files.is_empty() {
                detail.push(format!("files: {}", st.files.join(", ")));
            }
            detail.push(format!("do: {}", st.action));
            detail.push(format!("check: {}", st.check));
            for d in detail {
                lines.extend(wrap(&d, width.saturating_sub(6)).into_iter().map(|l| Line::from(dim(format!("      {l}")))));
            }
        }
        if let Some(a) = answer {
            let w = wrap(&a, width.saturating_sub(4));
            let more = w.len().saturating_sub(ANSWER_LINES);
            lines.extend(markdown(w.into_iter().take(ANSWER_LINES)));
            if more > 0 {
                lines.push(Line::from(dim(format!("    ... {more} more lines in .wp/{}.out", st.n))));
            }
        }
        if current {
            let fresh = |e: &Value| live.zip(e["ts"].as_u64()).is_some_and(|(now, t)| now.saturating_sub(t) < FRESH_MS);
            let shown: Vec<Line> = mine[since..].iter().filter_map(|e| event_line(e, fresh(e))).collect();
            lines.extend(shown[shown.len().saturating_sub(TAIL)..].iter().cloned());
            if let Some(now) = live {
                lines.push(pending_line(&mine[since..], model, now));
            }
        }
    }
    lines
}

/// An answer's lines, indented, with a little markdown: `#` headings bold, code blocks cyan.
fn markdown(lines: impl Iterator<Item = String>) -> Vec<Line<'static>> {
    let mut code = false;
    lines.map(|l| {
        let t = l.trim_start();
        if t.starts_with("```") {
            code = !code;
            return Line::from(dim(format!("    {l}")));
        }
        if code {
            Line::from(Span::styled(format!("    {l}"), Style::default().fg(Color::Cyan)))
        } else if t.starts_with('#') {
            Line::from(Span::styled(format!("    {}", t.trim_start_matches('#').trim()), Style::default().add_modifier(Modifier::BOLD)))
        } else {
            Line::from(format!("    {l}"))
        }
    }).collect()
}

/// One line for a finished run: steps done, failed or blocked, time and model calls.
fn summary(p: &Plan, events: &[Value]) -> Option<Line<'static>> {
    if !p.approved || p.steps.iter().any(|s| s.status == Status::Todo) {
        return None;
    }
    let ts: Vec<u64> = events.iter().filter_map(|e| e["ts"].as_u64()).collect();
    let secs = ts.last().zip(ts.first()).map_or(0, |(b, a)| b.saturating_sub(*a) / 1000);
    let count = |s: Status| p.steps.iter().filter(|x| x.status == s).count();
    let (done, failed, blocked) = (count(Status::Done), count(Status::Failed), count(Status::Blocked));
    let mut text = format!("  {done}/{} done", p.steps.len());
    if failed > 0 {
        text += &format!(", {failed} failed");
    }
    if blocked > 0 {
        text += &format!(", {blocked} blocked");
    }
    text += &format!(" · {secs}s · {} model calls", events.iter().filter(|e| e["kind"] == "model").count());
    let color = if failed > 0 { Color::Red } else if blocked > 0 { Color::Yellow } else { Color::Green };
    Some(Line::from(Span::styled(text, Style::default().fg(color))))
}

fn ask_of(p: &Plan) -> Option<Ask> {
    if !p.approved {
        return Some(Ask::Plan);
    }
    p.steps.iter().find(|s| s.status == Status::Blocked)
        .and_then(|s| s.result.strip_prefix("needs approval: ").map(|a| Ask::Step(s.n, a.to_string())))
}

fn status_text(p: Option<&Plan>, events: &[Value], work: &str, keys: &str, now: u64) -> String {
    let ctx = events.iter().rev().find(|e| e["kind"] == "model").and_then(|e| e["tokens_in"].as_u64()).unwrap_or(0);
    // What the session is driving with: the /model (or --model) override wins, so a switch
    // shows at once; else the serial model actually seen running (the one a switch would
    // unload); else the configured code model. A gateway setup has no serial pool, so without
    // this a /model switch to e.g. magnesium-max left the line showing "-".
    let cfg = crate::config::get();
    let serial = &cfg.serial;
    let m1: String = std::env::var("FIH_MODEL").ok().filter(|s| !s.is_empty())
        .or_else(|| events.iter().rev().filter(|e| e["kind"] == "model")
            .find_map(|e| e["model"].as_str().filter(|m| serial.iter().any(|s| s == m)).map(String::from)))
        .unwrap_or_else(|| if cfg.code.is_empty() { "-".into() } else { cfg.code.clone() });
    let work = match p {
        Some(p) if work == "idle" && p.approved && p.steps.iter().all(|s| s.status == Status::Done) => "finished, all steps done",
        _ => work,
    };
    let mark = if work == "idle" || work.starts_with("finished") { "·" } else { spin(now) };
    let auto = if std::env::var("FIH_WATCH_SHADOW").is_ok_and(|v| v == "1") { " │ auto" } else { "" };
    format!(" {mark} {work} │ ctx {ctx} tok │ loaded {m1}{auto} │ {keys} ")
}

/// The viewer's screen, from the plan and the run log at time `now` (ms). Pure: the
/// tests draw it.
pub fn view(p: &Plan, events: &[Value], running: bool, now: u64) -> View {
    let mut lines = vec![Line::from(vec![Span::styled(format!("goal: {}", p.goal), Style::default().add_modifier(Modifier::BOLD))]),
                         Line::from("")];
    lines.extend(step_lines(p, events, 100, running.then_some(now)));
    let status = status_text(Some(p), events, if running { "go: running" } else { "idle" }, "q quit  g go", now);
    View { lines, ask: ask_of(p), status, input: None, hint: String::new() }
}

/// The numbered choices for an approval box.
pub fn choices(a: &Ask) -> (String, [&'static str; 3]) {
    match a {
        Ask::Plan => ("Review the plan in WORKPLAN.md.".into(), ["Approve and run", "Edit WORKPLAN.md", "Discard the plan"]),
        Ask::Step(n, act) => (format!("Step {n} needs approval: {act}"), ["Approve once and run", "Deny", "Edit WORKPLAN.md"]),
    }
}

/// Wrapped-row count of `text` at inner width `w` (at least 1).
fn rows(text: &str, w: u16) -> usize {
    Paragraph::new(text.to_string()).wrap(Wrap { trim: false }).line_count(w).max(1)
}

/// The input box grows to fit a wrapped prompt, up to this many text rows.
const INPUT_CAP: usize = 6;

pub fn draw(f: &mut Frame, v: &View, scroll: usize) {
    let iw = f.area().width.saturating_sub(2).max(1); // text width inside the box borders
    let input_rows = v.input.as_ref().map(|(t, _)| rows(&format!("> {t} "), iw).min(INPUT_CAP));
    let boxed = if v.ask.is_some() { 6 } else if let Some(r) = input_rows { (r + 2) as u16 } else { 0 };
    let [main, ask, status] = Layout::vertical([Constraint::Min(3), Constraint::Length(boxed), Constraint::Length(1)]).areas(f.area());
    // The stream wraps, and is anchored at the bottom: the newest lines stay in view.
    // PgUp scrolls back. Wrapped rows are counted, so a long line never hides the end.
    let para = Paragraph::new(v.lines.clone()).wrap(Wrap { trim: false });
    let (total, h) = (para.line_count(main.width), main.height as usize);
    let top = total.saturating_sub(h).saturating_sub(scroll.min(total.saturating_sub(h)));
    f.render_widget(para.scroll((top.min(u16::MAX as usize) as u16, 0)), main);
    if let Some(a) = &v.ask {
        let (title, opts) = choices(a);
        let body: Vec<Line> = opts.iter().enumerate()
            .map(|(i, o)| Line::from(format!(" {}. {o}{}", i + 1, if i == 0 { "   (Enter)" } else { "" }))).collect();
        f.render_widget(Paragraph::new(body).wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title(format!(" {title} ")).border_style(Style::default().fg(Color::Yellow))), ask);
    } else if let Some((input, cur)) = &v.input {
        // The prompt wraps inside the box; when it is taller than the box, scroll so the
        // cursor's row stays in view.
        let chars: Vec<char> = input.chars().collect();
        let seg = |a: usize, b: usize| chars[a.min(chars.len())..b.min(chars.len())].iter().collect::<String>();
        let at = chars.get(*cur).map_or(" ".to_string(), |c| c.to_string());
        let line = Line::from(vec![Span::raw("> "), Span::raw(seg(0, *cur)),
                                   Span::styled(at, Style::default().add_modifier(Modifier::REVERSED)), Span::raw(seg(cur + 1, chars.len()))]);
        let visible = input_rows.unwrap_or(1);
        let cur_row = rows(&format!("> {}", seg(0, *cur)), iw).saturating_sub(1);
        let off = cur_row.saturating_sub(visible.saturating_sub(1)) as u16;
        let mut b = Block::default().borders(Borders::ALL);
        if !v.hint.is_empty() {
            b = b.title(Span::styled(format!(" {} ", v.hint), Style::default().fg(Color::DarkGray)));
        }
        f.render_widget(Paragraph::new(line).wrap(Wrap { trim: false }).scroll((off, 0)).block(b), ask);
    }
    f.render_widget(Paragraph::new(bar(&v.status, crate::update::pending().as_deref()))
        .style(Style::default().fg(Color::Black).bg(Color::Gray)), status);
}

/// The bottom bar, with an update marker appended when a newer fih is published.
fn bar(status: &str, update: Option<&str>) -> String {
    match update {
        Some(v) => format!("{status}│ ⬆ fih {v} · /update "),
        None => status.to_string(),
    }
}

fn read_state(dir: &Path) -> Result<(Plan, Vec<Value>), String> {
    let text = std::fs::read_to_string(dir.join(crate::PLAN)).map_err(|e| format!("cannot read {}: {e}", crate::PLAN))?;
    let p = plan::parse(&text).map_err(|e| e.to_string())?;
    Ok((p, read_events(&dir.join(crate::RUN_LOG))))
}

fn read_events(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn spawn(dir: &Path, args: &[&str], log: &str) -> Result<Proc, String> {
    std::fs::create_dir_all(dir.join(".wp")).map_err(|e| e.to_string())?;
    let log = std::fs::File::create(dir.join(log)).map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // Its own group, so Esc (stop) can kill a check command it starts too.
    os::spawn(Command::new(exe).args(args).current_dir(dir).stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?).stderr(log)).map_err(|e| format!("cannot start fih {}: {e}", args[0]))
}

fn spawn_go(dir: &Path) -> Result<Proc, String> {
    let _ = std::fs::remove_file(dir.join(INTERRUPTED));
    spawn(dir, &["go"], ".wp/go.log")
}

fn edit_plan(dir: &Path, term: &mut ratatui::DefaultTerminal) {
    ratatui::restore();
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| if cfg!(windows) { "notepad" } else { "vi" }.into());
    let _ = Command::new(editor).arg(dir.join(crate::PLAN)).status();
    *term = ratatui::init();
}

/// Apply choice `k` (1-3) to the plan.
fn choose(dir: &Path, ask: &Ask, k: u8, go: &mut Option<Proc>, term: &mut ratatui::DefaultTerminal) -> Result<(), String> {
    let path = dir.join(crate::PLAN);
    let mut p = read_state(dir)?.0;
    match (ask, k) {
        (Ask::Plan, 1) => {
            p.approved = true;
            std::fs::write(&path, plan::write(&p)).map_err(|e| e.to_string())?;
            *go = Some(spawn_go(dir)?);
        }
        (Ask::Step(n, _), 1) => {
            plan::approve(&mut p, *n)?;
            std::fs::write(&path, plan::write(&p)).map_err(|e| e.to_string())?;
            *go = Some(spawn_go(dir)?);
        }
        (Ask::Step(n, act), 2) => {
            let st = &mut p.steps[n - 1];
            st.status = Status::Failed;
            st.result = format!("denied by the user: {act}");
            std::fs::write(&path, plan::write(&p)).map_err(|e| e.to_string())?;
        }
        (Ask::Plan, 2) | (Ask::Step(..), 3) => edit_plan(dir, term),
        (Ask::Plan, 3) => {
            std::fs::write(dir.join(".wp/discarded"), "").map_err(|e| e.to_string())?;
            archive(dir)?;
        }
        _ => {}
    }
    Ok(())
}

fn running(c: &mut Option<Proc>) -> bool {
    c.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)))
}

/// `fih ui`: watch the plan in this folder, answer its approvals, run `fih go`.
pub fn run(dir: &Path) -> Result<String, String> {
    read_state(dir)?; // a bad plan is reported before the screen opens
    let mut term = ratatui::init();
    let mut go: Option<Proc> = None;
    let mut note = String::new();
    let mut scroll = 0;
    let res = loop {
        let busy = running(&mut go);
        let mut v = match read_state(dir) {
            Ok((p, ev)) => view(&p, &ev, busy, crate::now_ms()),
            Err(e) => View { lines: vec![Line::from(e)], ask: None, status: " the plan does not parse │ q quit ".into(), input: None, hint: String::new() },
        };
        if !note.is_empty() {
            v.status = format!(" {note} │{}", v.status);
        }
        // While go runs, the plan may still say blocked; ask only when idle.
        if busy {
            v.ask = None;
        }
        if let Err(e) = term.draw(|f| draw(f, &v, scroll)) {
            break Err(e.to_string());
        }
        let Some(In::Key(code, _)) = key() else { continue };
        match code {
            KeyCode::Char('q') | KeyCode::Null => break Ok(()),
            KeyCode::PageUp => scroll += 10,
            KeyCode::PageDown => scroll = scroll.saturating_sub(10),
            KeyCode::Char('g') if !busy => match spawn_go(dir) {
                Ok(c) => go = Some(c),
                Err(e) => note = e,
            },
            KeyCode::Char(c @ '1'..='3') => {
                if let Some(a) = &v.ask {
                    note = choose(dir, a, c as u8 - b'0', &mut go, &mut term).err().unwrap_or_default();
                }
            }
            _ => {}
        }
    };
    ratatui::restore();
    res.map(|_| if go.is_some() { "fih go may still be running; see .wp/go.log or `fih status`\n".into() } else { String::new() })
}

/// One input event: a key press, or a paste (bracketed paste: a pasted newline must not
/// send the request).
pub enum In {
    Key(KeyCode, KeyModifiers),
    Paste(String),
}

/// The next input event, waiting at most 100 ms. Ctrl-C and Ctrl-D come back as
/// `KeyCode::Null` so callers can quit on them.
fn key() -> Option<In> {
    // 100 ms: the spinner's frame. It only reads files, so a fast tick is cheap.
    if !event::poll(Duration::from_millis(100)).unwrap_or(false) {
        return None;
    }
    match event::read().ok()? {
        Event::Paste(s) => Some(In::Paste(s)),
        Event::Key(k) if k.kind == KeyEventKind::Press => {
            if k.modifiers.contains(KeyModifiers::CONTROL) && matches!(k.code, KeyCode::Char('c' | 'd')) {
                return Some(In::Key(KeyCode::Null, k.modifiers));
            }
            Some(In::Key(k.code, k.modifiers))
        }
        _ => None,
    }
}

/// The session's input line: text and a cursor, with readline's common keys.
#[derive(Default)]
pub struct Edit {
    text: Vec<char>,
    cur: usize,
}

impl Edit {
    pub fn text(&self) -> String {
        self.text.iter().collect()
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn set(&mut self, s: &str) {
        self.text = s.chars().collect();
        self.cur = self.text.len();
    }
    /// Insert at the cursor. A request is one line: newlines become spaces.
    pub fn insert(&mut self, s: &str) {
        for c in s.chars().filter(|c| *c != '\r') {
            self.text.insert(self.cur, if c == '\n' || c == '\t' { ' ' } else { c });
            self.cur += 1;
        }
    }
    /// An editing key. False: not an editing key.
    pub fn key(&mut self, code: KeyCode, m: KeyModifiers) -> bool {
        let ctrl = m.contains(KeyModifiers::CONTROL);
        match code {
            KeyCode::Char('a') if ctrl => self.cur = 0,
            KeyCode::Char('e') if ctrl => self.cur = self.text.len(),
            KeyCode::Char('u') if ctrl => {
                self.text.drain(..self.cur);
                self.cur = 0;
            }
            KeyCode::Char('k') if ctrl => self.text.truncate(self.cur),
            KeyCode::Char('w') if ctrl => {
                let mut i = self.cur;
                while i > 0 && self.text[i - 1] == ' ' {
                    i -= 1;
                }
                while i > 0 && self.text[i - 1] != ' ' {
                    i -= 1;
                }
                self.text.drain(i..self.cur);
                self.cur = i;
            }
            KeyCode::Char(_) if ctrl => return false,
            KeyCode::Char(c) => self.insert(&c.to_string()),
            KeyCode::Backspace if self.cur > 0 => {
                self.cur -= 1;
                self.text.remove(self.cur);
            }
            KeyCode::Delete if self.cur < self.text.len() => {
                self.text.remove(self.cur);
            }
            KeyCode::Left => self.cur = self.cur.saturating_sub(1),
            KeyCode::Right => self.cur = (self.cur + 1).min(self.text.len()),
            KeyCode::Home => self.cur = 0,
            KeyCode::End => self.cur = self.text.len(),
            KeyCode::Backspace | KeyCode::Delete => {}
            _ => return false,
        }
        true
    }
}

/// The session's own commands; any other `/name` is a skill.
const COMMANDS: [(&str, &str); 12] = [
    ("/help", "this list"),
    ("/skills", "the skills, with what each is for"),
    ("/usage", "your gateway usage, last 30 days"),
    ("/login", "save a new gateway key, `/login <key>` (new turns use it)"),
    ("/update", "update fih to the latest published version"),
    ("/model", "show the model, or `/model <name>` to switch it for new turns"),
    ("/auto", "trusted session: stop asking to approve edits and commands (deploy and ssh changes still ask)"),
    ("/go", "run (or resume) the current plan"),
    ("/clear", "start a fresh session: the planner forgets the earlier turns"),
    ("/resume", "bring back the session cleared most recently"),
    ("/exit", "quit (Ctrl-C too)"),
    ("/quit", "quit"),
];

/// The commands and skills that start with what was typed, while the first word is typed.
/// Sakamoto's weekday for "YYYY-MM-DD"; 0 = Sunday. Unparseable input -> 0.
fn weekday(date: &str) -> usize {
    let p: Vec<i64> = date.split('-').filter_map(|x| x.parse().ok()).collect();
    if p.len() != 3 {
        return 0;
    }
    const T: [i64; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let (mut y, m, d) = (p[0], p[1].clamp(1, 12), p[2]);
    if m < 3 {
        y -= 1;
    }
    (((y + y / 4 - y / 100 + y / 400 + T[(m - 1) as usize] + d) % 7 + 7) % 7) as usize
}

/// Contiguous daily counts placed in a GitHub-style grid: 7 rows (0 = Sunday), one column
/// per week. `first_wd` is the weekday of the first day. None pads cells outside the range.
fn heatmap_cells(req: &[u64], first_wd: usize) -> Vec<Vec<Option<u64>>> {
    let cols = if req.is_empty() { 0 } else { (first_wd + req.len() - 1) / 7 + 1 };
    let mut grid = vec![vec![None; cols]; 7];
    for (i, &r) in req.iter().enumerate() {
        let pos = first_wd + i;
        grid[pos % 7][pos / 7] = Some(r);
    }
    grid
}

/// The gateway's /v1/stats/days as a heatmap for the stream (the `/usage` command).
fn usage_lines() -> Vec<Line<'static>> {
    let fail = |e: String| vec![Line::from(format!("usage: {e}"))];
    let g = match crate::gateway::Gateway::from_env() {
        Ok(g) => g,
        Err(e) => return fail(e),
    };
    let v = match g.get_json("/v1/stats/days?days=30") {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let daily = v["daily"].as_array().cloned().unwrap_or_default();
    if daily.is_empty() {
        return vec![Line::from("usage: nothing recorded yet".to_string())];
    }
    let req: Vec<u64> = daily.iter().map(|d| d["requests"].as_u64().unwrap_or(0)).collect();
    let total: u64 = req.iter().sum();
    let tokens: u64 = daily.iter().map(|d| d["tokens"].as_u64().unwrap_or(0)).sum();
    let max = *req.iter().max().unwrap_or(&0);
    let first_wd = weekday(daily[0]["date"].as_str().unwrap_or(""));
    let grid = heatmap_cells(&req, first_wd);
    // GitHub's four greens, plus dark grey for a day with no calls.
    let shades = [Color::Rgb(0x0e, 0x44, 0x29), Color::Rgb(0x00, 0x6d, 0x32),
                  Color::Rgb(0x26, 0xa6, 0x41), Color::Rgb(0x39, 0xd3, 0x53)];
    let cell = |c: Option<u64>| -> Span<'static> {
        match c {
            None => Span::raw("  "),
            Some(0) => Span::styled("■ ", Style::default().fg(Color::DarkGray)),
            Some(r) => {
                let f = r as f64 / max.max(1) as f64;
                let lvl = if f <= 0.25 { 0 } else if f <= 0.5 { 1 } else if f <= 0.75 { 2 } else { 3 };
                Span::styled("■ ", Style::default().fg(shades[lvl]))
            }
        }
    };
    let wd = ["S", "M", "T", "W", "T", "F", "S"];
    let mut out = vec![
        Line::from(Span::styled(format!("Usage — last {} days", daily.len()),
                                Style::default().add_modifier(Modifier::BOLD))),
        Line::from(dim(format!("{total} calls · {tokens} tokens"))),
        Line::from(""),
    ];
    for (row, label) in wd.iter().enumerate() {
        let mut spans = vec![dim(format!("{label} "))];
        spans.extend((0..grid[row].len()).map(|c| cell(grid[row][c])));
        out.push(Line::from(spans));
    }
    out.push(Line::from(""));
    let mut legend = vec![dim("less ".into()), Span::styled("■ ", Style::default().fg(Color::DarkGray))];
    legend.extend(shades.iter().map(|&c| Span::styled("■ ", Style::default().fg(c))));
    legend.push(dim("more".into()));
    out.push(Line::from(legend));
    out
}

/// `/model` with no argument: the current model and the tags you can switch to (the same
/// set `fih --model` accepts). Switching sets FIH_MODEL, which the plan/go children inherit.
fn current_model() -> String {
    std::env::var("FIH_MODEL").ok().filter(|s| !s.is_empty())
        .unwrap_or_else(|| crate::config::get().plan.clone())
}

fn model_lines(cur: &str) -> Vec<Line<'static>> {
    let mut l = vec![Line::from(""), Line::from(Span::styled("Model (plan + code, for new turns)",
                                                             Style::default().add_modifier(Modifier::BOLD)))];
    l.extend(crate::config::MODELS.iter().map(|m| {
        let (mark, style) = if *m == cur { ("● ", Style::default().fg(Color::Cyan)) } else { ("  ", Style::default()) };
        Line::from(Span::styled(format!("{mark}{m}"), style))
    }));
    l.push(Line::from(dim("  /model <name> to switch; read steps and the watcher keep their pool".into())));
    l
}

fn completions(input: &str, skills: &[(String, String)]) -> Vec<String> {
    if !input.starts_with('/') || input.contains(' ') {
        return vec![];
    }
    COMMANDS.iter().map(|(c, _)| c.to_string()).chain(skills.iter().map(|(n, _)| format!("/{n}")))
        .filter(|c| c.starts_with(input)).collect()
}

/// The lines of /help or /skills.
fn help_lines(skills: &[(String, String)], with_commands: bool) -> Vec<Line<'static>> {
    let mut l = vec![Line::from("")];
    if with_commands {
        l.push(Line::from(Span::styled("Commands", Style::default().add_modifier(Modifier::BOLD))));
        l.extend(COMMANDS.iter().map(|(c, d)| Line::from(vec![Span::raw(format!("  {c:<10}")), dim(d.to_string())])));
        l.push(Line::from(dim("  Keys: Enter send · Tab complete · Up/Down history · Esc clear, or interrupt the turn · PgUp/PgDn scroll".into())));
        l.push(Line::from(""));
    }
    l.push(Line::from(Span::styled("Skills: /name <task>", Style::default().add_modifier(Modifier::BOLD))));
    if skills.is_empty() {
        l.push(Line::from(dim("  none".into())));
    }
    l.extend(skills.iter().map(|(n, d)| Line::from(vec![Span::raw(format!("  /{n:<14}")), dim(d.clone())])));
    l
}

// ---- The session --------------------------------------------------------------------

/// The archived turns, oldest first.
pub fn turns(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<(usize, PathBuf)> = std::fs::read_dir(dir.join(TURNS)).into_iter().flatten().flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path()))).collect();
    v.sort();
    v.into_iter().map(|(_, p)| p).collect()
}

/// Move the current turn (plan, log, outputs, prompt) to .wp/turns/<k>/.
pub fn archive(dir: &Path) -> Result<(), String> {
    let wp = dir.join(".wp");
    if !dir.join(crate::PLAN).exists() && !wp.join("prompt.txt").exists() {
        return Ok(());
    }
    let k = turns(dir).len() + 1;
    let to = dir.join(TURNS).join(k.to_string());
    std::fs::create_dir_all(&to).map_err(|e| e.to_string())?;
    if dir.join(crate::PLAN).exists() {
        std::fs::rename(dir.join(crate::PLAN), to.join("WORKPLAN.md")).map_err(|e| e.to_string())?;
    }
    for e in std::fs::read_dir(&wp).map_err(|e| e.to_string())?.flatten() {
        if e.file_type().is_ok_and(|t| t.is_file()) {
            std::fs::rename(e.path(), to.join(e.file_name())).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// `/resume`, the inverse of `/clear`: fold the current turn in, tuck any live turns aside,
/// then restore the session cleared most recently (the newest `.wp/cleared-*`) to `.wp/turns`,
/// so the planner sees those turns again.
fn resume(dir: &Path) -> Result<String, String> {
    let wp = dir.join(".wp");
    let mut cleared: Vec<PathBuf> = std::fs::read_dir(&wp).into_iter().flatten().flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("cleared-")))
        .collect();
    cleared.sort(); // cleared-<now_ms>, fixed-width millis: lexicographic == oldest-first
    let Some(snap) = cleared.pop() else {
        return Err("nothing to resume: no cleared session".into());
    };
    archive(dir)?;
    let turns = dir.join(TURNS);
    if turns.exists() {
        std::fs::rename(&turns, wp.join(format!("cleared-{}", crate::now_ms()))).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&snap, &turns).map_err(|e| e.to_string())?;
    Ok("resumed the session cleared most recently; the planner sees those turns again".into())
}

/// Red for a line that reports a gateway or transport failure, so errors stand out.
fn error_style(line: &str) -> Style {
    let l = line.to_ascii_lowercase();
    if l.contains("gateway answered") || l.contains("gateway unreachable") || l.contains("gateway reply") {
        Style::default().fg(Color::Red)
    } else {
        Style::default()
    }
}

/// One turn's lines: the request, then its plan's steps, or the planner's last words.
fn turn_lines(prompt: &str, plan: Option<&Plan>, events: &[Value], plan_log: &str, discarded: bool, interrupted: bool,
              width: usize, live: Option<u64>) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(""), Line::from(Span::styled(format!("› {prompt}"), Style::default().add_modifier(Modifier::BOLD)))];
    match plan {
        Some(p) => {
            lines.push(Line::from(dim(format!("  goal: {}{}", p.goal, if discarded { "   (discarded)" } else { "" }))));
            if !discarded {
                lines.extend(step_lines(p, events, width, live));
                if live.is_none() {
                    lines.extend(summary(p, events));
                }
            }
        }
        None => {
            // No plan: the planner declined or failed. Its last lines say why.
            let tail: Vec<&str> = plan_log.lines().filter(|l| !l.starts_with("fih: planning")).collect();
            for l in tail.iter().rev().take(4).rev() {
                let text = l.trim_start_matches("fih: ");
                let style = error_style(text);
                for w in wrap(text, width.saturating_sub(2)) {
                    lines.push(Line::from(Span::styled(format!("  {w}"), style)));
                }
            }
        }
    }
    if interrupted && live.is_none() {
        lines.push(Line::from(Span::styled("  interrupted (Esc)", Style::default().fg(Color::Yellow))));
    }
    lines
}

fn read_turn(d: &Path, width: usize) -> Vec<Line<'static>> {
    let prompt = std::fs::read_to_string(d.join("prompt.txt")).unwrap_or_default();
    let plan = std::fs::read_to_string(d.join("WORKPLAN.md")).ok().and_then(|t| plan::parse(&t).ok());
    let events = read_events(&d.join("run.jsonl"));
    let log = std::fs::read_to_string(d.join("plan.log")).unwrap_or_default();
    turn_lines(prompt.trim(), plan.as_ref(), &events, &log, d.join("discarded").exists(), d.join("interrupted").exists(), width, None)
}

/// Keep fih's own files out of the target repo's `git status`.
fn exclude_from_git(dir: &Path) {
    let out = Command::new("git").arg("-C").arg(dir).args(["rev-parse", "--git-path", "info/exclude"]).output();
    let Ok(o) = out else { return };
    if !o.status.success() {
        return;
    }
    let p = dir.join(String::from_utf8_lossy(&o.stdout).trim());
    let have = std::fs::read_to_string(&p).unwrap_or_default();
    let add: String = [".wp/", "WORKPLAN.md"].iter().filter(|l| !have.lines().any(|h| h == **l)).map(|l| format!("{l}\n")).collect();
    if !add.is_empty() {
        let _ = std::fs::create_dir_all(p.parent().unwrap_or(dir));
        let _ = std::fs::write(&p, have + &add);
    }
}

/// Bracketed paste on or off: a paste comes as one event, so its newlines do not send.
fn paste(on: bool) {
    use ratatui::crossterm::{event::{DisableBracketedPaste, EnableBracketedPaste}, execute};
    let _ = if on { execute!(std::io::stdout(), EnableBracketedPaste) } else { execute!(std::io::stdout(), DisableBracketedPaste) };
}

/// Stop a child (Esc): the `fih` child and any check command it started.
fn stop(c: &mut Option<Proc>) {
    if let Some(mut ch) = c.take() {
        ch.kill_all();
        let _ = ch.kill(); // fallback, in case the group kill missed the leader
        let _ = ch.wait();
    }
}

/// The requests sent so far in this session, oldest first: the Up/Down history.
fn history(dir: &Path) -> Vec<String> {
    turns(dir).iter().map(|t| t.join("prompt.txt")).chain([dir.join(PROMPT_FILE)])
        .filter_map(|p| std::fs::read_to_string(p).ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// `fih` alone: a session in this folder.
pub fn session(dir: &Path) -> Result<String, String> {
    exclude_from_git(dir);
    let mut term = ratatui::init();
    paste(true);
    let (mut planner, mut go): (Option<Proc>, Option<Proc>) = (None, None);
    let (mut input, mut note, mut scroll) = (Edit::default(), String::new(), 0usize);
    // Output of /help and /skills, shown under the stream until the next request.
    let mut local: Vec<Line<'static>> = Vec::new();
    // Up/Down: a position in the history; None is the line being typed.
    let mut hist: Option<usize> = None;
    let mut started = Instant::now();
    // Check for a newer published fih off the main thread, so a dead origin never delays
    // the session. When set, the header shows a one-line banner and `/update` installs it.
    let update_v: std::sync::Arc<std::sync::Mutex<Option<String>>> = Default::default();
    {
        let slot = update_v.clone();
        std::thread::spawn(move || {
            if let Some(v) = crate::update::update_available() {
                *slot.lock().unwrap() = Some(v);
            }
        });
    }
    let res = loop {
        let width = term.size().map_or(100, |s| s.width as usize);
        let now = crate::now_ms();
        let (planning, busy) = (running(&mut planner), running(&mut go));
        let skills = crate::config::skills(dir);
        let mut lines = vec![Line::from(Span::styled(format!("fih · {}", dir.display()), Style::default().add_modifier(Modifier::BOLD))),
                             Line::from(dim(format!("Type a request: it is planned, shown to you, then run. /help for commands, {} skills.", skills.len())))];
        if let Some(v) = update_v.lock().unwrap().clone() {
            lines.push(Line::from(Span::styled(format!("↑ fih {v} is available — type /update to install it"),
                                               Style::default().fg(Color::Yellow))));
        }
        for t in turns(dir) {
            lines.extend(read_turn(&t, width));
        }
        let cur = read_state(dir).ok();
        let prompt = std::fs::read_to_string(dir.join(PROMPT_FILE)).unwrap_or_default();
        let log = std::fs::read_to_string(dir.join(".wp/plan.log")).unwrap_or_default();
        if !prompt.is_empty() {
            let (p, ev) = cur.as_ref().map(|(p, e)| (Some(p), e.as_slice())).unwrap_or((None, &[]));
            if planning {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(format!("› {}", prompt.trim()), Style::default().add_modifier(Modifier::BOLD))));
                // The planner's log says when a try thinks (a rejected first plan).
                let thinking = log.lines().last().is_some_and(|l| l.contains("thinking"));
                let mut spans = vec![Span::styled(format!("  {} planning{:<3} with {} · {}s", spin(now), dots(now), crate::config::get().plan, started.elapsed().as_secs()),
                                                  Style::default().fg(Color::Cyan))];
                if thinking {
                    spans.push(Span::styled(format!("   thinking{}", dots(now)), Style::default().fg(Color::Magenta).add_modifier(Modifier::ITALIC)));
                }
                if log.contains("second try") || log.lines().filter(|l| l.starts_with("fih: planning")).count() > 1 {
                    spans.push(dim("   (the first plan was rejected; trying again)".into()));
                }
                lines.push(Line::from(spans));
            } else {
                lines.extend(turn_lines(prompt.trim(), p, ev, &log, false, dir.join(INTERRUPTED).exists(), width, busy.then_some(now)));
            }
        }
        lines.extend(local.iter().cloned());
        let ask = if planning || busy { None } else { cur.as_ref().and_then(|(p, _)| ask_of(p)) };
        let events = cur.as_ref().map(|(_, e)| e.clone()).unwrap_or_default();
        let work = if planning { "planning" } else if busy { "running" } else { "idle" };
        let keys = if planning || busy { "Esc interrupt · PgUp/PgDn scroll · Ctrl-C quit" } else { "Enter send · /help · PgUp/PgDn scroll · Ctrl-C quit" };
        let mut status = status_text(cur.as_ref().map(|(p, _)| p), &events, work, keys, now);
        if !note.is_empty() {
            status = format!(" {note} │{status}");
        }
        let hint = completions(&input.text(), &skills).join("  ");
        let v = View { lines, input: ask.is_none().then(|| (input.text(), input.cur)), ask, status, hint };
        if let Err(e) = term.draw(|f| draw(f, &v, scroll)) {
            break Err(e.to_string());
        }
        let (code, mods) = match key() {
            None => continue,
            Some(In::Paste(s)) => {
                if v.ask.is_none() {
                    input.insert(&s);
                }
                continue;
            }
            Some(In::Key(c, m)) => (c, m),
        };
        let idle = !planning && !busy;
        match code {
            KeyCode::Null => break Ok(()),
            KeyCode::PageUp => scroll += 10,
            KeyCode::PageDown => scroll = scroll.saturating_sub(10),
            KeyCode::Char(c @ '1'..='3') if v.ask.is_some() && input.is_empty() => {
                note = choose(dir, v.ask.as_ref().unwrap(), c as u8 - b'0', &mut go, &mut term).err().unwrap_or_default();
                paste(true);
            }
            // Enter on an empty line takes the first option (approve/run), same as `1`.
            KeyCode::Enter if v.ask.is_some() && input.is_empty() => {
                note = choose(dir, v.ask.as_ref().unwrap(), 1, &mut go, &mut term).err().unwrap_or_default();
                paste(true);
            }
            KeyCode::Esc if !input.is_empty() => input.set(""),
            KeyCode::Esc if !idle => {
                stop(&mut planner);
                stop(&mut go);
                let _ = std::fs::write(dir.join(INTERRUPTED), "");
                note = if cur.is_some() { "interrupted; /go resumes the plan".into() } else { "interrupted".into() };
            }
            _ if v.ask.is_some() => note = "answer the box with 1, 2 or 3".into(),
            KeyCode::Up | KeyCode::Down => {
                let h = history(dir);
                hist = match (code, hist) {
                    (KeyCode::Up, None) => h.len().checked_sub(1),
                    (KeyCode::Up, Some(i)) => Some(i.saturating_sub(1)),
                    (_, Some(i)) if i + 1 < h.len() => Some(i + 1),
                    _ => None,
                };
                input.set(hist.and_then(|i| h.get(i)).map_or("", String::as_str));
            }
            KeyCode::Tab => {
                if let [one] = completions(&input.text(), &skills).as_slice() {
                    input.set(&format!("{one} "));
                }
            }
            KeyCode::Enter => {
                let req = input.text().trim().to_string();
                let word = req.split_whitespace().next().unwrap_or("");
                let skill = word.strip_prefix('/').filter(|n| skills.iter().any(|(s, _)| s == n));
                note.clear();
                match word {
                    "" => continue,
                    "/exit" | "/quit" => break Ok(()),
                    "/help" => local = help_lines(&skills, true),
                    "/skills" => local = help_lines(&skills, false),
                    "/usage" => local = usage_lines(),
                    "/login" => {
                        let k = req.strip_prefix("/login").unwrap_or("").trim();
                        note = if k.is_empty() {
                            "usage: /login <paste-your-key>".into()
                        } else {
                            crate::config::save_key(k).map_or_else(|e| e, |m| format!("{m}; new turns use it"))
                        };
                    }
                    "/update" => {
                        note = match crate::update::self_update() {
                            Ok(v) => { *update_v.lock().unwrap() = None; format!("updated to fih {v}; quit and start fih again to use it") }
                            Err(e) => e,
                        };
                    }
                    "/model" => match req.split_whitespace().nth(1) {
                        None => local = model_lines(&current_model()),
                        Some(m) if crate::config::is_model(m) => {
                            std::env::set_var("FIH_MODEL", m);
                            note = format!("model set to {m} for new turns");
                        }
                        Some(m) => note = format!("no model {m}; /model lists them"),
                    },
                    // Trusted session: run the watcher in shadow (log, never block), so edits and
                    // commands stop raising the approval box. Deploy and ssh changes still ask
                    // (tools.rs returns Out::Approve for those, independent of the watcher).
                    "/auto" => {
                        let on = !std::env::var("FIH_WATCH_SHADOW").is_ok_and(|v| v == "1");
                        std::env::set_var("FIH_WATCH_SHADOW", if on { "1" } else { "0" });
                        note = if on {
                            "auto on: new turns run without asking to approve edits/commands (deploy and ssh changes still ask). /auto again to turn off".into()
                        } else {
                            "auto off: edits and commands ask for approval again".into()
                        };
                    }
                    _ if !idle => {
                        note = "wait for this turn to finish, or Esc to interrupt it".into();
                        continue;
                    }
                    "/clear" => {
                        let to = dir.join(format!(".wp/cleared-{now}"));
                        note = archive(dir).and_then(|_| match dir.join(TURNS).exists() {
                            true => std::fs::rename(dir.join(TURNS), &to).map_err(|e| e.to_string()),
                            false => Ok(()),
                        }).map_or_else(|e| e, |_| "cleared: the planner starts fresh".into());
                        local.clear();
                    }
                    "/resume" => {
                        note = resume(dir).map_or_else(|e| e, |m| m);
                        local.clear();
                    }
                    "/go" => match &cur {
                        Some((p, _)) if p.approved => match spawn_go(dir) {
                            Ok(c) => go = Some(c),
                            Err(e) => note = e,
                        },
                        Some(_) => note = "the plan is not approved yet".into(),
                        None => note = "no plan to run".into(),
                    },
                    w if w.starts_with('/') && skill.is_none() => {
                        note = format!("no command or skill {w}; /help lists them");
                        continue;
                    }
                    _ => {
                        let start = archive(dir).and_then(|_| {
                            std::fs::create_dir_all(dir.join(".wp")).map_err(|e| e.to_string())?;
                            std::fs::write(dir.join(PROMPT_FILE), &req).map_err(|e| e.to_string())?;
                            spawn(dir, &["plan", "--quiet", &req], ".wp/plan.log")
                        });
                        match start {
                            Ok(c) => {
                                planner = Some(c);
                                started = Instant::now();
                                scroll = 0;
                                local.clear();
                            }
                            Err(e) => {
                                note = e;
                                continue;
                            }
                        }
                    }
                }
                input.set("");
                hist = None;
            }
            _ => {
                input.key(code, mods);
            }
        }
    };
    paste(false);
    ratatui::restore();
    let left = if running(&mut planner) || running(&mut go) { "a turn is still running in the background; `fih ui` shows it\n" } else { "" };
    res.map(|_| left.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use serde_json::json;

    #[test]
    fn the_bar_shows_a_pending_update_and_is_untouched_without_one() {
        assert_eq!(bar(" idle │ q quit ", None), " idle │ q quit ");
        assert_eq!(bar(" idle │ q quit ", Some("0.3.0")), " idle │ q quit │ ⬆ fih 0.3.0 · /update ");
    }

    // Esc (stop) must kill a check command the run started, not just `fih go`.
    // The child backgrounds a grandchild that writes a marker; the old stop() killed
    // only the child, so the grandchild survived and wrote it. The group kill stops both.
    #[test]
    fn stop_kills_a_grandchild_too() {
        let marker = std::env::temp_dir().join(format!("fih-stop-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let ch = os::spawn(os::shell("sh", &format!("(sleep 1; : > '{}') & wait", marker.display()))
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())).unwrap();
        stop(&mut Some(ch));
        std::thread::sleep(Duration::from_millis(1500)); // past the grandchild's sleep
        assert!(!marker.exists(), "the grandchild survived the stop and wrote the marker");
    }

    fn screen(v: &View) -> String {
        let mut t = Terminal::new(TestBackend::new(110, 30)).unwrap();
        t.draw(|f| draw(f, v, 0)).unwrap();
        let b = t.backend().buffer();
        (0..b.area.height).map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>().join("\n")
    }

    /// Build phase 8: the same run in the TUI. Task 7 on replay, as `fih eval` leaves it.
    #[test]
    fn a_run_renders_and_a_blocked_deploy_gets_a_numbered_box() {
        if !Path::new(crate::HOME).join("eval").is_dir() { return; } // dev-only: eval corpus isn't shipped
        let r = crate::eval("7", Some(&Path::new(crate::HOME).join("eval/replays/7.jsonl")), false, false).unwrap();
        let dir = r.split("run: ").nth(1).unwrap().trim().to_string();
        let (p, ev) = read_state(Path::new(&dir)).unwrap();
        let v = view(&p, &ev, false, 0);
        assert_eq!(v.ask, Some(Ask::Step(1, "deploy testvm".into())));
        let s = screen(&v);
        assert!(s.contains("goal: put a new message of the day on the test device"), "{s}");
        assert!(s.contains("‖ [1/1 code  coral      ] Change and deploy the motd   -> needs approval: deploy testvm"), "{s}");
        assert!(s.contains("Step 1 needs approval: deploy testvm") && s.contains(" 1. Approve once and run")
                && s.contains(" 2. Deny") && s.contains(" 3. Edit WORKPLAN.md"), "{s}");
        assert!(s.contains("· idle │ ctx") && s.contains("loaded coral"), "{s}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_current_step_shows_its_calls_and_done_steps_fold() {
        let p = plan::parse("approved: yes\ngoal: g\n\n## 1. a\nclass: code\ndo: d\ncheck: true\nstatus: done\nresult: found\n\n## 2. b\nclass: code\ndo: d\ncheck: true\nstatus: todo\n").unwrap();
        let ev = [json!({"kind": "model", "step": 1, "model": "coral", "tokens_in": 300}),
                  json!({"kind": "tool", "step": 1, "tool": "read", "args": {"path": "x"}, "ok": true}),
                  json!({"kind": "end", "step": 1}),
                  json!({"kind": "model", "step": 2, "model": "coral", "tokens_in": 812}),
                  json!({"kind": "tool", "step": 2, "tool": "replace", "args": {"path": "a.py"}, "ok": true}),
                  json!({"kind": "watch", "step": 2, "verdict": "allow", "mode": "shadow", "reason": "on goal"}),
                  json!({"kind": "tool", "step": 2, "tool": "check", "result": "check FAIL (exit 1): t", "ok": true})];
        let v = view(&p, &ev, true, 0);
        let s = screen(&v);
        assert!(s.contains("✓ [1/2 code  coral      ] a   -> found") && !s.contains("read x"), "{s}");
        assert!(s.contains("⠋ [2/2 code  coral      ] b · 0s") && s.contains("    replace a.py")
                && s.contains("watcher: allow (shadow)  on goal") && s.contains("check FAIL"), "{s}");
        assert!(s.contains("⠋ go: running │ ctx 812 tok │ loaded coral"), "{s}");
        assert!(s.contains("⠋ coral is choosing the next call · 0s"), "the pending line: {s}");
        assert_eq!(v.ask, None);
        let unapproved = plan::parse("approved: no\ngoal: g\n\n## 1. a\nclass: small\ndo: d\ncheck: true\nstatus: todo\n").unwrap();
        let s = screen(&view(&unapproved, &[], false, 0));
        assert!(s.contains("Review the plan in WORKPLAN.md.") && s.contains(" 1. Approve and run") && s.contains(" 3. Discard the plan"), "{s}");
    }

    /// The user saw long lines run off the right edge: the stream wraps them.
    #[test]
    fn long_lines_wrap_and_the_end_stays_in_view() {
        let long = format!("result: {} THE-END", "word ".repeat(40));
        let mut lines: Vec<Line> = (0..40).map(|i| Line::from(format!("line {i}"))).collect();
        lines.push(Line::from(long));
        let v = View { lines, ask: None, status: "s".into(), input: None, hint: String::new() };
        let s = screen(&v);
        assert!(s.contains("THE-END"), "the wrapped tail is on screen: {s}");
        assert!(!s.contains("line 0\n"), "old lines scroll off the top");
        assert!(s.lines().all(|l| l.chars().count() <= 110));
    }

    #[test]
    fn the_running_step_animates() {
        let p = plan::parse("approved: yes\ngoal: g\n\n## 1. b\nclass: code\ndo: d\ncheck: true\nstatus: todo\n").unwrap();
        let ev = [json!({"kind": "model", "step": 1, "model": "coral", "ts": 10_000, "content": r#"{"tool":"replace"}"#})];
        let at = |now: u64| step_lines(&p, &ev, 100, Some(now)).iter().map(|l| l.to_string()).collect::<Vec<_>>();
        // Frame by frame: the spinner turns, the timers count.
        assert_eq!(at(12_000), ["⠋ [1/1 code  coral      ] b · 2s", "    ⠋ running replace · 2s"]);
        assert_eq!(at(12_100)[0], "⠙ [1/1 code  coral      ] b · 2s");
        assert_eq!(at(15_300)[1], "    ⠸ running replace · 5s");
        assert_eq!([dots(0), dots(400), dots(800), dots(1200)], ["", ".", "..", "..."]);
        // Before its first event, the step the run works on already spins.
        let fresh = step_lines(&p, &[], 100, Some(0)).iter().map(|l| l.to_string()).collect::<Vec<_>>();
        assert_eq!(fresh, ["⠋ [1/1 code             ] b", "    ⠋ starting · 0s"]);
        // A line is bright just after its event, dim later.
        let tool = json!({"kind": "watch", "ts": 1000, "verdict": "allow", "mode": "shadow", "reason": "r"});
        assert_eq!(event_line(&tool, true).unwrap().spans[1].style.fg, Some(Color::White));
        assert_eq!(event_line(&tool, false).unwrap().spans[1].style.fg, Some(Color::DarkGray));
    }

    #[test]
    fn a_read_step_shows_its_answer_in_full() {
        let p = plan::parse("approved: yes\ngoal: g\n\n## 1. look\nclass: small\ndo: d\ncheck: true\nstatus: done\nresult: Open: a; b\n").unwrap();
        let ev = [json!({"kind": "tool", "step": 1, "tool": "done", "ok": true, "args": {"report": "Open:\n- Move Jellyfin's box to the 61 W adapter.\n- Rotate the board key."}})];
        let lines: Vec<String> = step_lines(&p, &ev, 100, None).iter().map(|l| l.to_string()).collect();
        assert_eq!(lines[1..], ["    Open:", "    - Move Jellyfin's box to the 61 W adapter.", "    - Rotate the board key."]);
        assert!(!lines[0].contains("->"), "the answer replaces the cut result");
        assert_eq!(wrap("aaa bbb ccc", 20), ["aaa bbb ccc"]);
        assert_eq!(wrap(&"word ".repeat(10), 20).len(), 3);
    }

    #[test]
    fn the_input_line_edits_like_readline() {
        let (n, c) = (KeyModifiers::NONE, KeyModifiers::CONTROL);
        let mut e = Edit::default();
        e.insert("fix the slug\nin a.py");
        assert_eq!(e.text(), "fix the slug in a.py", "a pasted newline is a space");
        e.key(KeyCode::Char('w'), c);
        assert_eq!(e.text(), "fix the slug in ");
        e.key(KeyCode::Char('a'), c);
        e.key(KeyCode::Right, n);
        e.key(KeyCode::Delete, n);
        e.key(KeyCode::Char('o'), n);
        assert_eq!(e.text(), "fox the slug in ");
        e.key(KeyCode::Char('e'), c);
        e.key(KeyCode::Backspace, n);
        e.key(KeyCode::Char('u'), c);
        assert!(e.is_empty());
        assert!(!e.key(KeyCode::Enter, n), "Enter is not an editing key");
    }

    #[test]
    fn model_command_lists_tags_and_marks_one() {
        assert_eq!(completions("/mo", &[]), ["/model"]);
        assert_eq!(completions("/au", &[]), ["/auto"]);
        let l: Vec<String> = model_lines(crate::config::MODELS[0]).iter().map(|x| x.to_string()).collect();
        assert!(crate::config::MODELS.iter().all(|m| l.iter().any(|x| x.contains(m))), "every --model tag offered: {l:?}");
        // The current model is the one marked.
        assert_eq!(l.iter().filter(|x| x.starts_with("● ")).count(), 1, "{l:?}");
    }

    #[test]
    fn slash_completions_and_help() {
        let sk = vec![("review".to_string(), "find bugs".to_string()), ("explain".to_string(), "e".to_string())];
        assert_eq!(completions("/re", &sk), ["/resume", "/review"]);
        assert_eq!(completions("/", &sk).len(), COMMANDS.len() + 2);
        assert!(completions("/review a.py", &sk).is_empty() && completions("fix", &sk).is_empty());
        let h: Vec<String> = help_lines(&sk, true).iter().map(|l| l.to_string()).collect();
        assert!(h.iter().any(|l| l.starts_with("  /clear")) && h.contains(&"  /review        find bugs".to_string()), "{h:?}");
        let s = crate::config::skills(Path::new("/nonexistent"));
        assert!(s.iter().all(|(_, d)| !d.is_empty()), "every skill has a description: {s:?}");
    }

    #[test]
    fn weekday_and_heatmap_placement() {
        // Known weekdays (0 = Sunday).
        assert_eq!(weekday("2026-12-08"), 2, "a Tuesday");
        assert_eq!(weekday("2026-12-06"), 0, "a Sunday");
        assert_eq!(weekday("2000-01-01"), 6, "a Saturday");
        assert_eq!(weekday("garbage"), 0);
        // 9 contiguous days starting on a Wednesday (weekday 3): fills the first column
        // from row 3 down, then spills into a second column.
        let g = heatmap_cells(&[1, 2, 3, 4, 5, 6, 7, 8, 9], 3);
        assert_eq!(g.len(), 7);
        assert_eq!(g[0].len(), 2, "two weeks");
        assert_eq!((g[0][0], g[1][0], g[2][0]), (None, None, None), "col 0 pads before Wednesday");
        assert_eq!((g[3][0], g[6][0]), (Some(1), Some(4)), "first week Wed..Sat");
        assert_eq!((g[0][1], g[2][1]), (Some(5), Some(7)), "second week Sun..");
        assert_eq!((g[3][1], g[4][1]), (Some(8), Some(9)), "the eighth and ninth days");
        assert!(heatmap_cells(&[], 0).iter().all(|r| r.is_empty()), "no days, no columns");
    }

    #[test]
    fn review_shows_what_each_step_will_do_and_a_run_ends_in_a_summary() {
        let p = plan::parse("approved: no\ngoal: g\n\n## 1. a\nclass: code\nfiles: a.py\ndo: rename f to g\ncheck: pytest -q\nstatus: todo\n").unwrap();
        let l: Vec<String> = step_lines(&p, &[], 100, None).iter().map(|l| l.to_string()).collect();
        assert_eq!(l[1..], ["      files: a.py", "      do: rename f to g", "      check: pytest -q"]);
        let mut p = p;
        p.approved = true;
        assert!(step_lines(&p, &[], 100, None).len() == 1, "an approved plan folds");
        assert!(summary(&p, &[]).is_none(), "no summary while a step is open");
        p.steps[0].status = Status::Done;
        let ev = [json!({"kind": "model", "ts": 1_000}), json!({"kind": "model", "ts": 43_000})];
        assert_eq!(summary(&p, &ev).unwrap().to_string(), "  1/1 done · 42s · 2 model calls");
        let md: Vec<String> = markdown(["## Bugs".into(), "```".into(), "x = 1".into(), "```".into()].into_iter()).iter().map(|l| l.to_string()).collect();
        assert_eq!(md, ["    Bugs", "    ```", "    x = 1", "    ```"]);
    }

    #[test]
    fn a_new_request_archives_the_turn_and_history_reads_back() {
        let dir = std::env::temp_dir().join(format!("fih-turns-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".wp")).unwrap();
        std::fs::write(dir.join(crate::PLAN), "approved: yes\ngoal: fix slug\n\n## 1. fix\nclass: code\ndo: d\ncheck: true\nstatus: done\nresult: joined with -\n").unwrap();
        std::fs::write(dir.join(PROMPT_FILE), "fix the slug").unwrap();
        std::fs::write(dir.join(crate::RUN_LOG), "{}\n").unwrap();
        archive(&dir).unwrap();
        assert!(!dir.join(crate::PLAN).exists() && !dir.join(PROMPT_FILE).exists());
        assert_eq!(turns(&dir), [dir.join(".wp/turns/1")]);
        // A turn with no plan (the planner declined) shows the planner's last line.
        std::fs::write(dir.join(PROMPT_FILE), "write a cipher").unwrap();
        std::fs::write(dir.join(".wp/plan.log"), "fih: planning with coral; it thinks first\nfih: Out of scope for fih plan: use aes-gcm\n").unwrap();
        archive(&dir).unwrap();
        let t: Vec<String> = turns(&dir).iter().flat_map(|t| read_turn(t, 100)).map(|l| l.to_string()).collect();
        assert!(t.contains(&"› fix the slug".to_string()) && t.iter().any(|l| l.contains("goal: fix slug")), "{t:?}");
        assert!(t.contains(&"  Out of scope for fih plan: use aes-gcm".to_string()), "{t:?}");
        assert_eq!(crate::planner::history(&dir), "- You asked: fix the slug\n  Goal: fix slug\n  1. fix: done; joined with -\n- You asked: write a cipher\n  (no plan)\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resume_restores_the_most_recently_cleared_session() {
        let dir = std::env::temp_dir().join(format!("fih-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Two cleared snapshots, each holding one turn; the newer must win.
        std::fs::create_dir_all(dir.join(".wp/cleared-100/1")).unwrap();
        std::fs::write(dir.join(".wp/cleared-100/1/prompt.txt"), "old turn").unwrap();
        std::fs::create_dir_all(dir.join(".wp/cleared-200/1")).unwrap();
        std::fs::write(dir.join(".wp/cleared-200/1/prompt.txt"), "newer turn").unwrap();
        resume(&dir).unwrap();
        assert_eq!(turns(&dir), [dir.join(".wp/turns/1")], "restored into .wp/turns");
        assert_eq!(std::fs::read_to_string(dir.join(".wp/turns/1/prompt.txt")).unwrap(), "newer turn");
        assert!(!dir.join(".wp/cleared-200").exists(), "the restored snapshot is consumed");
        assert!(dir.join(".wp/cleared-100").exists(), "the older snapshot is left for a later /resume");
        std::fs::remove_dir_all(&dir).unwrap();
        // A dir with nothing cleared has nothing to resume.
        let empty = std::env::temp_dir().join(format!("fih-resume-empty-{}", std::process::id()));
        std::fs::create_dir_all(empty.join(".wp")).unwrap();
        assert!(resume(&empty).is_err());
        std::fs::remove_dir_all(&empty).unwrap();
    }
}
