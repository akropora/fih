# fih

A small agent harness for **Akropora's models**. It takes a prompt, plans the
work, routes each step to the model that fits, runs the step behind guard rails,
and verifies it with a check you control.

fih drives the Akropora models (the magnesium family) over the gateway — they
run there, not on your machine. The endpoint is OpenAI-compatible, so any server
that speaks that API works too.

fih is **security-first**: point it at an authorized engagement and it boxes
itself to that scope. With no engagement it is an ordinary coding agent.

It runs on **Linux, macOS and Windows** (Windows needs Git for Windows for its
shell — see [Requirements](#requirements)). When a newer fih is published, the
status bar shows `⬆ fih <version> · /update`; run `fih update` to replace the
binary in place (on Windows, `cargo install --git …`, which the message names).

> **Status: v1.** fih runs real work today against localhost targets (CTF boxes
> on a loopback) and as a general coding harness. Live *external-target*
> engagements are on the roadmap, not yet enforced — see [Scope](#scope-and-safety)
> and [Roadmap](#roadmap). Treat it as capable-but-young: read what a step will
> do before you approve it.

## How it works

A fixed pipeline, each stage a plain function — no graph engine:

```
intake -> plan -> [approve] -> dispatch -> execute -> verify -> record
                                  ^                              |
                                  +------ retry / replan --------+
```

- **intake** reads the prompt and any files it names, in code, before the model.
- **plan** turns the prompt into `WORKPLAN.md`: small steps, each tagged with a
  size class and a model class.
- **approve** is a hard stop. The plan is written `approved: no`; you read it,
  edit if needed, set `approved: yes`, and run `fih go`. `go` refuses an
  unapproved plan.
- **dispatch** sends each step to the model its class maps to, batching steps
  that share a machine so a model loads once.
- **execute** runs the step through the tool registry and its guards.
- **verify** runs the step's `check` command in code — a step isn't done until
  its check passes.
- **record** keeps `WORKPLAN.md` as the whole state. A restart resumes at the
  first open step.

## Requirements

- Rust (stable) to build.
- An OpenAI-compatible chat endpoint — your Akropora gateway (run `fih login`
  to save its key), or any server that answers `POST <url>/v1/chat/completions`
  with JSON-schema `response_format`.
- A model for code steps. Smaller models for read/summarize steps and an
  optional watcher model improve it but aren't required.
- On Windows, [Git for Windows](https://git-scm.com/download/win): fih runs checks
  and `grep` with the `bash` it ships. There is no prebuilt binary yet, so build from
  source. The config goes in `%USERPROFILE%\.config\fih\config.toml`.

## Quickstart

```sh
cargo install --path .

# Configure your endpoint and models.
mkdir -p ~/.config/fih
cp config.example.toml ~/.config/fih/config.toml
$EDITOR ~/.config/fih/config.toml      # set [models] code at minimum

# Plan a task, review it, run it.
cd your/project
fih plan "fix the failing slug test and add one case"
$EDITOR WORKPLAN.md                    # read the steps; set approved: yes
fih go
```

See `config.example.toml` for every option (endpoint, model routing, ssh
allowlist). Only `[models] code` is required.

## Commands

| Command | What it does |
|---------|--------------|
| `fih plan [/skill] <prompt>` | Plan a task into `WORKPLAN.md`. A `/skill` preloads a prompt from `skills/`. |
| `fih go` | Run the approved plan, step by step, resuming where it left off. |
| `fih status` | Show the plan's progress. |
| `fih ui` | The same, in a terminal UI. |
| `fih approve <n>` | Approve step *n*'s pending action for one run, then `fih go`. |
| `fih watch <run.jsonl>` | Replay a run's calls past the watcher model, to tune it. |
| `fih eval <task>` | Run a task from `eval/` (development). |

`fih --model <name>` before any command picks the session model, overriding the
config default: `magnesium`, `magnesium-mini`, `coral`, `coral-think`,
`fisher3b`, `fisher1.5b` or `fisher-api`. An unknown name lists the choices; a
model your key does not unlock is named with a link to get a key. Read steps and
the watcher keep their configured models.

Press `Esc` to stop `fih go`.

## Tools

A step sees only the tools its class needs. Every tool is guarded in code — the
model is treated as untrusted:

- `read`, `grep`, `list` — confined to the working tree; no `..`, no absolute
  paths out.
- `write` (new files only), `replace` (edit in place) — only files the step owns.
- `run` — a shell command, localhost-only, behind a deny list (no `sudo`, no
  `rm -rf /`, no pipe-to-shell, no disk or power control, …). Not offered on
  Windows, where fih has no way yet to keep a command off the network.
- `fetch` — HTTP, and **only** to hosts in the engagement scope (see below).
- `ssh` — only to aliases you allowlist in config; a read-only command runs
  freely, anything that writes waits for your approval; commands that could cut
  your own access (pfctl, sshd_config, `tailscale up/down`) are always refused.
- `delegate` — hand a read-and-answer subtask to a small model to save context.
- `check`, `done`.

An optional **watcher** model judges each call that has effects before it runs
and can route it to you for approval.

## Scope and safety

Drop a `.fih/scope.toml` in the project (copy `scope.example.toml`) and fih
switches to **engagement mode**: `fetch` reaches only the hosts you listed, the
planner is told the boundary, and no step may widen it. Out-of-scope requests
are refused before any packet leaves.

With **no** scope file fih is a general coding harness: `fetch` is open, `run`
is still localhost-only.

v1 matches targets on **host only** (a `:port` is advisory; no CIDR or wildcard
yet). CTF boxes on a loopback work today. Driving `run` egress to *external*
scope targets needs the sandbox fence and egress allowlist on the roadmap — so
for external work, run fih inside a network you already control.

**fih never reads your keys.** ssh keys stay in your ssh agent/config; the
endpoint bearer key, if any, is read from a file you point it at.

## Roadmap

- `run` egress to external scope targets (sandbox allowlist, CIDR + port
  matching in scope).
- A fenced sandbox VM whose only route out is the engagement scope.
- User-extensible tools: drop an executable script in a tools dir, exposed as a
  guarded tool without recompiling.

## License

See [LICENSE](LICENSE).
