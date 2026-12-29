//! Where fih is configured. Nothing machine-specific is compiled in.
//!
//! - The user's file, `~/.config/fih/config.toml` (or `$FIH_CONFIG`): the endpoint, the
//!   key, the models, the ssh hosts. `config.example.toml` in the fih repo is the
//!   commented template.
//! - A repo's `.fih/`: its `skills/`, and `config.toml` with `[deploy]` only. A repo
//!   cannot set the endpoint, the key or the ssh hosts: a cloned repo must not be able to
//!   send your key elsewhere or widen where fih may ssh.
//! - Skills: the repo's `.fih/skills/`, then `~/.config/fih/skills/`, then the ones built in.
//!
//! ssh keys are never fih's: `ssh <alias>` uses your ssh config and agent.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub struct Config {
    /// An OpenAI-compatible endpoint; fih posts to `<url>/v1/chat/completions`.
    pub url: String,
    /// The bearer key, read from `key_file` or `$FIH_KEY`. Empty: no Authorization header.
    pub key: String,
    /// Parallel calls at most (a gateway key's in-flight limit).
    pub inflight: usize,
    pub plan: String,
    pub code: String,
    /// Reruns a code step the code model refused. None: no fallback.
    pub open: Option<String>,
    /// Read steps run on these in parallel; `delegate` and the refusal judge use the first.
    pub small: Vec<String>,
    /// The watcher, in order of preference. Empty: no watcher.
    pub watcher: Vec<String>,
    /// Models that share one machine: run one at a time, batched to save loads.
    pub serial: Vec<String>,
    /// ssh aliases `ssh` may reach.
    pub ssh_hosts: Vec<String>,
}

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_default()
}

fn user_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("fih")
}

pub fn path() -> PathBuf {
    std::env::var_os("FIH_CONFIG").map(PathBuf::from).unwrap_or_else(|| user_dir().join("config.toml"))
}

/// Where `fih login` writes the key, and the default `key_file` when none is set.
pub fn key_path() -> PathBuf {
    user_dir().join("key")
}

/// The gateway's host, no scheme and no port, for the VM egress fence's `api:9100` allow.
/// `http://api.example.ts.net:9100` -> `api.example.ts.net`.
pub fn gateway_host(url: &str) -> String {
    let authority = url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or("");
    match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => authority,
    }.to_string()
}

/// The key when nothing names one: `~/.config/fih/key` if it exists (what `fih login`
/// writes), else empty. Never in tests, so `parse` stays hermetic.
fn default_key() -> String {
    if cfg!(test) {
        return String::new();
    }
    std::fs::read_to_string(key_path()).unwrap_or_default()
}

/// Where a pasted key is written: `$FIH_KEY_FILE`, else the config's `[endpoint] key_file`,
/// else `key_path()`. So `fih login` and `/login` write where `parse()` will read the key,
/// even when `key_file` points somewhere other than the default.
pub fn key_file_path() -> PathBuf {
    if let Some(f) = std::env::var("FIH_KEY_FILE").ok().filter(|s| !s.is_empty()) {
        return expand(&f);
    }
    if let Some(f) = std::fs::read_to_string(path()).ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| str_of(&t, "endpoint", "key_file"))
    {
        return expand(&f);
    }
    key_path()
}

/// Save a pasted gateway key to `key_file_path()` (0600), creating the dir. Shared by
/// `fih login` and the `/login` command. The key never reaches a log line.
pub fn save_key(key: &str) -> Result<String, String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("no key entered".into());
    }
    let path = key_file_path();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    std::fs::write(&path, format!("{key}\n")).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    #[cfg(unix)]
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).map_err(|e| e.to_string())?;
    Ok(format!("key saved to {}{}", path.display(), if cfg!(unix) { " (0600)" } else { "" }))
}

/// `~/x` to `$HOME/x`.
fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(p),
    }
}

fn strs(t: &toml::Table, sec: &str, key: &str) -> Vec<String> {
    t.get(sec).and_then(|s| s.get(key)).and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(String::from).collect()).unwrap_or_default()
}

fn str_of(t: &toml::Table, sec: &str, key: &str) -> Option<String> {
    t.get(sec).and_then(|s| s.get(key)).and_then(|v| v.as_str()).map(String::from).filter(|s| !s.is_empty())
}

/// Parse a config file's text. Env overrides: `FIH_URL`, `FIH_KEY`, `FIH_KEY_FILE`, `FIH_INFLIGHT`.
pub fn parse(text: &str) -> Result<Config, String> {
    let t: toml::Table = text.parse().map_err(|e| format!("{}: {e}", path().display()))?;
    let need = |sec: &str, key: &str| str_of(&t, sec, key).ok_or(format!("{}: `{key}` in [{sec}] is required", path().display()));
    let key = match (std::env::var("FIH_KEY"), std::env::var("FIH_KEY_FILE").ok().or(str_of(&t, "endpoint", "key_file"))) {
        (Ok(k), _) => k,
        (_, Some(f)) => std::fs::read_to_string(expand(&f)).map_err(|e| format!("cannot read key file {f}: {e}"))?,
        _ => default_key(),
    };
    let code = need("models", "code")?;
    let inflight = std::env::var("FIH_INFLIGHT").ok().and_then(|v| v.parse().ok())
        .or(t.get("endpoint").and_then(|s| s.get("inflight")).and_then(|v| v.as_integer()).map(|n| n as usize))
        .filter(|n| *n > 0).unwrap_or(2);
    let small = strs(&t, "models", "small");
    Ok(Config {
        url: std::env::var("FIH_URL").ok().or(str_of(&t, "endpoint", "url")).unwrap_or_else(|| "http://localhost:11434".into()),
        key: key.trim().to_string(),
        inflight,
        plan: str_of(&t, "models", "plan").unwrap_or_else(|| code.clone()),
        open: str_of(&t, "models", "open"),
        small: if small.is_empty() { vec![code.clone()] } else { small },
        watcher: strs(&t, "models", "watcher"),
        serial: strs(&t, "models", "serial"),
        ssh_hosts: strs(&t, "ssh", "hosts"),
        code,
    })
}

/// The config, read once. Tests use the homelab fleet's values, so recorded runs replay.
/// The model tags `fih --model <name>` accepts, in rough order best-first. These are the
/// gateway's currently served tags (magnesium-max is held off `/v1/models` and reached
/// only by an admin/research key, but is callable), so the set is static, not read from
/// the gateway. The coral line and fisher-api were retired at the Dec-20 launch;
/// fisher3b/fisher1.5b became magnesium-o3/magnesium-o1.5.
pub const MODELS: &[&str] = &[
    "magnesium-max", "magnesium-o3", "magnesium-o1.5",
];

/// True if `name` is a model `fih --model` accepts.
pub fn is_model(name: &str) -> bool {
    MODELS.contains(&name)
}

/// `--model <name>` (passed down as FIH_MODEL): force the session's planner and code model
/// to one tag. Read steps and the watcher keep their config pool. Inherited by child
/// processes (the planner runs as one), so the whole session agrees on the model.
fn apply_env_model(c: &mut Config) {
    if let Ok(m) = std::env::var("FIH_MODEL") {
        if !m.is_empty() {
            c.plan = m.clone();
            c.code = m;
        }
    }
}

pub fn get() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(|| {
        if cfg!(test) {
            return parse(TEST).expect("test config parses");
        }
        let p = path();
        let text = std::fs::read_to_string(&p).unwrap_or_else(|_| {
            eprintln!("fih: no config at {}. Copy config.example.toml from the fih repo there and set your models.", p.display());
            std::process::exit(2);
        });
        let mut c = parse(&text).unwrap_or_else(|e| {
            eprintln!("fih: {e}");
            std::process::exit(2);
        });
        apply_env_model(&mut c);
        c
    })
}

const TEST: &str = r#"
[endpoint]
url = "http://127.0.0.1:9"
[models]
plan = "coral"
code = "coral"
open = "coral-ablit"
small = ["fisher3b", "fisher-api", "fisher1.5b"]
watcher = ["fisher3b", "fisher-api"]
serial = ["coral", "coral-ablit"]
"#;

/// A repo's deploy command from `.fih/config.toml`, `{device}` in it. None: deploy is off.
pub fn deploy_command(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(".fih/config.toml")).ok()?;
    let t: toml::Table = text.parse().ok()?;
    str_of(&t, "deploy", "command")
}

/// An authorized engagement's scope, from `.fih/scope.toml`. Its presence turns fih to
/// pentest mode: network tools (`fetch`, and later scoped `run` egress) reach only these
/// `targets`, and the planner is told the boundary. Absent: fih is a general harness, and
/// network tools are unrestricted beyond `run`'s localhost sandbox.
pub struct Scope {
    pub client: String,
    pub window: String,
    /// Authorized hosts (a host, or `host:port`; the port is advisory in v1, host is matched).
    pub targets: Vec<String>,
}

impl Scope {
    /// Split a target into its host/CIDR part and optional port. `host`, `host:port`,
    /// `net/prefix`, `[ipv6]`, `[ipv6]:port`, and a bare `ipv6` (more than one colon) are
    /// all handled; the host part is returned as written (case folded by the caller).
    fn split(t: &str) -> (&str, Option<u16>) {
        let t = t.trim();
        if let Some(rest) = t.strip_prefix('[') {            // [ipv6] or [ipv6]:port
            if let Some((h, after)) = rest.split_once(']') {
                return (h, after.strip_prefix(':').and_then(|p| p.parse().ok()));
            }
        }
        if t.matches(':').count() == 1 {                     // host:port (one colon = not bare ipv6)
            if let Some((h, p)) = t.split_once(':') {
                return (h, p.parse().ok());
            }
        }
        (t, None)
    }

    /// Does the target's host part cover `host`? Exact (case-insensitive) match, or `host`
    /// is an IP inside a `net/prefix` CIDR target.
    fn host_matches(target_host: &str, host: &str) -> bool {
        let th = target_host.trim().to_ascii_lowercase();
        let h = host.trim().to_ascii_lowercase();
        if th == h {
            return true;
        }
        th.contains('/') && in_cidr(&h, &th)
    }

    /// Is `host` an authorized target? Exact host, or an IP inside a CIDR target. Port
    /// ignored here -- the host-only fast path for `fetch`.
    pub fn allows(&self, host: &str) -> bool {
        self.targets.iter().any(|t| Self::host_matches(Self::split(t).0, host))
    }

    /// Is `host:port` authorized? The host must match; if the matching target names a
    /// port it must equal `port`, else any port on that host is allowed. The egress fence.
    pub fn allows_addr(&self, host: &str, port: u16) -> bool {
        self.targets.iter().any(|t| {
            let (th, tp) = Self::split(t);
            Self::host_matches(th, host) && tp.map_or(true, |p| p == port)
        })
    }

    /// The parsed targets for building the egress allowlist: (host-or-CIDR, optional port).
    pub fn egress_targets(&self) -> Vec<(String, Option<u16>)> {
        self.targets.iter().map(|t| {
            let (h, p) = Self::split(t);
            (h.to_ascii_lowercase(), p)
        }).collect()
    }

    /// Each target as a `KIND|ADDR|PORT` token for the VM fence helper
    /// (`sandbox/fih-fence`). KIND (ip4, ip6, net4, net6, name) tells the helper which
    /// nftables family/template to use so it never parses an address itself; PORT is
    /// empty when the target names none. This is how the harness hands validated scope
    /// to the privileged helper without passing raw nftables.
    pub fn fence_tokens(&self) -> Vec<String> {
        self.egress_targets().into_iter().map(|(host, port)| {
            format!("{}|{host}|{}", Self::classify(&host), port.map(|p| p.to_string()).unwrap_or_default())
        }).collect()
    }

    /// The fence KIND for a host/CIDR: ip4/ip6 for a literal, net4/net6 for a CIDR, else
    /// name (a DNS name the helper resolves at apply time).
    fn classify(host: &str) -> &'static str {
        use std::net::IpAddr;
        let probe = host.split('/').next().unwrap_or(host);
        match (host.contains('/'), probe.parse::<IpAddr>()) {
            (true,  Ok(IpAddr::V4(_))) => "net4",
            (true,  Ok(IpAddr::V6(_))) => "net6",
            (false, Ok(IpAddr::V4(_))) => "ip4",
            (false, Ok(IpAddr::V6(_))) => "ip6",
            _ => "name",
        }
    }
}

/// Is `ip` (a plain IPv4/IPv6 literal) inside `cidr` (`net/prefix`)? False on any parse
/// error, so a malformed CIDR target never widens the scope -- it simply matches nothing.
fn in_cidr(ip: &str, cidr: &str) -> bool {
    use std::net::IpAddr;
    let Some((net, prefix)) = cidr.split_once('/') else { return false };
    let (Ok(ip), Ok(net), Ok(prefix)) = (ip.parse::<IpAddr>(), net.parse::<IpAddr>(), prefix.parse::<u32>())
    else { return false };
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => match prefix {
            0 => true,
            1..=32 => (u32::from(a) >> (32 - prefix)) == (u32::from(b) >> (32 - prefix)),
            _ => false,
        },
        (IpAddr::V6(a), IpAddr::V6(b)) => match prefix {
            0 => true,
            1..=128 => (u128::from(a) >> (128 - prefix)) == (u128::from(b) >> (128 - prefix)),
            _ => false,
        },
        _ => false,   // mixed families never match
    }
}

/// A repo's engagement scope from `.fih/scope.toml`. None: no file, or no targets named
/// (an empty scope is fail-closed -- writing the file at all means naming what is in it).
pub fn scope(root: &Path) -> Option<Scope> {
    let text = std::fs::read_to_string(root.join(".fih/scope.toml")).ok()?;
    let t: toml::Table = text.parse().ok()?;
    let targets = strs(&t, "engagement", "targets");
    if targets.is_empty() {
        return None;
    }
    Some(Scope {
        client: str_of(&t, "engagement", "client").unwrap_or_default(),
        window: str_of(&t, "engagement", "window").unwrap_or_default(),
        targets,
    })
}

/// The skills that ship in the binary.
const BUILTIN: [(&str, &str); 7] = [
    ("add-test", include_str!("../skills/add-test.md")),
    ("bootstrap-plan", include_str!("../skills/bootstrap-plan.md")),
    ("ctf", include_str!("../skills/ctf.md")),
    ("explain", include_str!("../skills/explain.md")),
    ("fix-tests", include_str!("../skills/fix-tests.md")),
    ("review", include_str!("../skills/review.md")),
    ("todos", include_str!("../skills/todos.md")),
];

fn skill_dirs(repo: &Path) -> [PathBuf; 2] {
    [repo.join(".fih/skills"), user_dir().join("skills")]
}

/// A skill's text: the repo's first, then the user's, then the built-in one.
pub fn skill(repo: &Path, name: &str) -> Option<String> {
    skill_dirs(repo).iter().find_map(|d| std::fs::read_to_string(d.join(format!("{name}.md"))).ok())
        .or_else(|| BUILTIN.iter().find(|(n, _)| *n == name).map(|(_, t)| t.to_string()))
}

/// Every skill: (name, description), one per name, sorted.
pub fn skills(repo: &Path) -> Vec<(String, String)> {
    let mut names: Vec<String> = BUILTIN.iter().map(|(n, _)| n.to_string()).collect();
    for d in skill_dirs(repo) {
        names.extend(std::fs::read_dir(d).into_iter().flatten().flatten().filter_map(|e| {
            let p = e.path();
            (p.extension()? == "md").then(|| p.file_stem()?.to_str().map(String::from))?
        }));
    }
    names.sort();
    names.dedup();
    names.into_iter().map(|n| {
        let desc = skill(repo, &n).unwrap_or_default().lines().find_map(|l| l.strip_prefix("description:"))
            .unwrap_or("").trim().to_string();
        (n, desc)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_flag_names_are_known_and_override_plan_and_code() {
        assert!(is_model("magnesium-max") && is_model("magnesium-o3") && is_model("magnesium-o1.5"));
        assert!(!is_model("gpt-4") && !is_model("coral") && !is_model("coral-think") && !is_model("fisher-api") && !is_model(""));
        // --model forces plan and code to the one tag; read pool and watcher are untouched.
        let mut c = parse("[models]\ncode = \"coral\"\nsmall = [\"fisher3b\"]\n").unwrap();
        std::env::set_var("FIH_MODEL", "magnesium");
        apply_env_model(&mut c);
        std::env::remove_var("FIH_MODEL");
        assert_eq!((c.plan.as_str(), c.code.as_str()), ("magnesium", "magnesium"));
        assert_eq!(c.small, vec!["fisher3b".to_string()]);
    }

    #[test]
    fn a_minimal_config_fills_the_rest_from_code() {
        let c = parse("[models]\ncode = \"qwen3:8b\"\n").unwrap();
        assert_eq!((c.url.as_str(), c.plan.as_str(), c.small.clone(), c.open, c.inflight), ("http://localhost:11434", "qwen3:8b", vec!["qwen3:8b".to_string()], None, 2));
        assert!(c.ssh_hosts.is_empty() && c.watcher.is_empty());
        assert!(parse("[models]\nplan = \"x\"\n").err().unwrap().contains("`code` in [models] is required"));
        let c = parse("[ssh]\nhosts = [\"box-a\", \"box-b\"]  # aliases\n[models]\ncode = \"m\"\n").unwrap();
        assert_eq!(c.ssh_hosts, ["box-a", "box-b"]);
        let ex = parse(include_str!("../config.example.toml")).unwrap();
        assert!(!ex.code.is_empty(), "the example parses");
        // No key named, and hermetic in tests: default_key() never reads the dev's home.
        assert!(c.key.is_empty(), "no key file -> empty key in tests");
        assert!(key_path().ends_with("fih/key"), "{:?}", key_path());
    }

    #[test]
    fn gateway_host_strips_scheme_and_port() {
        assert_eq!(gateway_host("http://api.example.ts.net:9100"), "api.example.ts.net");
        assert_eq!(gateway_host("http://localhost:11434/v1"), "localhost");
        assert_eq!(gateway_host("https://example.com"), "example.com");
    }

    #[test]
    fn repo_skills_override_built_in_ones_and_deploy_is_per_repo() {
        let d = std::env::temp_dir().join(format!("fih-config-{}", std::process::id()));
        std::fs::create_dir_all(d.join(".fih/skills")).unwrap();
        assert!(skill(&d, "review").unwrap().contains("name: review"), "built in");
        std::fs::write(d.join(".fih/skills/review.md"), "---\nname: review\ndescription: mine\n---\n").unwrap();
        std::fs::write(d.join(".fih/skills/ship.md"), "---\nname: ship\ndescription: ship it\n---\n").unwrap();
        let s = skills(&d);
        assert!(s.contains(&("review".into(), "mine".into())) && s.contains(&("ship".into(), "ship it".into())), "{s:?}");
        assert_eq!(s.iter().filter(|(n, _)| n == "review").count(), 1);
        assert_eq!(deploy_command(&d), None);
        std::fs::write(d.join(".fih/config.toml"), "[deploy]\ncommand = \"cd devices/{device} && ./deploy.sh\"\n").unwrap();
        assert_eq!(deploy_command(&d).unwrap(), "cd devices/{device} && ./deploy.sh");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn scope_reads_targets_and_matches_hosts() {
        let d = std::env::temp_dir().join(format!("fih-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".fih")).unwrap();
        assert!(scope(&d).is_none(), "no file: no engagement");
        // A file with no targets is fail-closed, not an empty allow-all.
        std::fs::write(d.join(".fih/scope.toml"), "[engagement]\nclient = \"x\"\n").unwrap();
        assert!(scope(&d).is_none(), "no targets: no engagement");
        std::fs::write(d.join(".fih/scope.toml"),
            "[engagement]\nclient = \"Acme\"\nwindow = \"2026-12\"\ntargets = [\"10.0.0.5:8080\", \"CTF.local\"]\n").unwrap();
        let s = scope(&d).unwrap();
        assert_eq!(s.client, "Acme");
        assert!(s.allows("10.0.0.5") && s.allows("ctf.local") && s.allows("CTF.LOCAL"), "host match, port and case ignored");
        assert!(!s.allows("10.0.0.6") && !s.allows("evil.com") && !s.allows("ctf.local.evil.com"), "no substring or near match");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn scope_cidr_and_port_matching() {
        let s = Scope {
            client: String::new(), window: String::new(),
            targets: vec!["10.0.0.0/24".into(), "192.168.1.5:443".into(), "fd00::/8".into()],
        };
        // CIDR membership (host-only fast path).
        assert!(s.allows("10.0.0.1") && s.allows("10.0.0.254"), "inside the /24");
        assert!(!s.allows("10.0.1.1") && !s.allows("11.0.0.1"), "outside the /24");
        assert!(s.allows("fd00::1234") && !s.allows("fe00::1"), "ipv6 /8");
        // Port matching: the :443 target allows only 443 on that host.
        assert!(s.allows_addr("192.168.1.5", 443), "named port matches");
        assert!(!s.allows_addr("192.168.1.5", 80), "other port on a port-scoped target is refused");
        // A target with no port allows any port on the host/subnet.
        assert!(s.allows_addr("10.0.0.9", 1) && s.allows_addr("10.0.0.9", 65535), "unported target = any port");
        assert!(!s.allows_addr("10.0.1.9", 80), "out-of-subnet refused regardless of port");
        // egress_targets exposes the parsed pairs for the fence builder.
        let et = s.egress_targets();
        assert!(et.contains(&("10.0.0.0/24".to_string(), None)));
        assert!(et.contains(&("192.168.1.5".to_string(), Some(443))));
        // A malformed CIDR matches nothing (fail-closed), never widens.
        let bad = Scope { client: String::new(), window: String::new(), targets: vec!["10.0.0.0/99".into()] };
        assert!(!bad.allows("10.0.0.1"), "a bad prefix matches nothing");
    }

    #[test]
    fn fence_tokens_classify_targets() {
        let s = Scope {
            client: String::new(), window: String::new(),
            targets: vec!["10.0.0.5:8080".into(), "CTF.local".into(), "10.0.0.0/24".into(),
                          "fd00::/8".into(), "[fe80::1]:443".into()],
        };
        let t = s.fence_tokens();
        assert!(t.contains(&"ip4|10.0.0.5|8080".to_string()), "{t:?}");
        assert!(t.contains(&"name|ctf.local|".to_string()), "name lowercased, no port: {t:?}");
        assert!(t.contains(&"net4|10.0.0.0/24|".to_string()), "{t:?}");
        assert!(t.contains(&"net6|fd00::/8|".to_string()), "{t:?}");
        assert!(t.contains(&"ip6|fe80::1|443".to_string()), "bracketed ipv6 + port: {t:?}");
    }
}
