//! Self-update. The running binary checks `$FIH_BASE/dl/version` and can replace itself
//! from `$FIH_BASE/dl/fih-<target>` -- the same files the install script serves. No new
//! deps: HTTP is ureq (as the gateway and `fetch` use it), and the checksum is the
//! platform `sha256sum`/`shasum`, exactly as install.sh verifies before installing.
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// Compiled-in version, from Cargo.toml.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where the prebuilt binaries and the `version` marker are served. Same default and env
/// var as install.sh, so one origin serves the installer and the updater alike.
fn base() -> String {
    std::env::var("FIH_BASE").ok().filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://try.akropora.xyz".into())
}

/// This machine's release target, or None if no binary is published for it. The list
/// matches install.sh's `case`.
pub fn target() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        _ => return None,
    })
}

/// The latest published version string, or None when the check fails (offline, no origin).
/// A short timeout, so a session never hangs on a dead origin.
pub fn latest() -> Option<String> {
    let resp = ureq::get(&format!("{}/dl/version", base())).timeout(Duration::from_secs(4)).call().ok()?;
    let v = resp.into_string().ok()?.trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// The newer version if one is published, else None. The origin only ever publishes
/// forward, so any difference from the compiled-in version means an update is available
/// (no semver parse).
pub fn update_available() -> Option<String> {
    latest().filter(|v| v != VERSION)
}

/// A newer version, for the status bar to show. The first call starts the check
/// (one HTTP GET, off-thread); it returns None until the reply lands, then the
/// version string for as long as the process runs. Non-blocking, safe every frame.
pub fn pending() -> Option<String> {
    use std::sync::{Arc, Mutex, OnceLock};
    static PENDING: OnceLock<Arc<Mutex<Option<String>>>> = OnceLock::new();
    let cell = PENDING.get_or_init(|| {
        let cell = Arc::new(Mutex::new(None));
        let c = Arc::clone(&cell);
        std::thread::spawn(move || *c.lock().unwrap() = update_available());
        cell
    });
    cell.lock().unwrap().clone()
}

/// The checksum for `file` from a `checksums.txt` body ("<sha256>  fih-<target>" lines).
fn find_sum<'a>(sums: &'a str, file: &str) -> Option<&'a str> {
    sums.lines().find_map(|l| {
        let mut p = l.split_whitespace();
        let h = p.next()?;
        (p.next() == Some(file)).then_some(h)
    })
}

fn get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let resp = ureq::get(url).timeout(Duration::from_secs(60)).call().map_err(|e| format!("download failed: {e}"))?;
    let mut buf = Vec::new();
    resp.into_reader().take(64 * 1024 * 1024).read_to_end(&mut buf).map_err(|e| format!("download failed: {e}"))?;
    Ok(buf)
}

/// SHA-256 of a file as lowercase hex, via the platform tool (no crate): `sha256sum` where
/// it exists (Linux), else `shasum -a 256` (macOS). The first field of its output.
fn sha256_file(p: &Path) -> Result<String, String> {
    let out = if Command::new("sha256sum").arg("--version").output().map(|o| o.status.success()).unwrap_or(false) {
        Command::new("sha256sum").arg(p).output()
    } else {
        Command::new("shasum").args(["-a", "256"]).arg(p).output()
    }.map_err(|e| format!("no sha256 tool: {e}"))?;
    String::from_utf8_lossy(&out.stdout).split_whitespace().next().map(str::to_string)
        .ok_or_else(|| "the sha256 tool gave no output".into())
}

/// Download the binary for this target, verify its SHA-256 against the published checksums
/// (the install script's own check), and replace the running binary in place. Returns the
/// new version. The install dir must be writable; a system path (root-owned) needs the
/// installer run with the right permissions instead.
pub fn self_update() -> Result<String, String> {
    let target = target().ok_or_else(|| format!("no prebuilt fih for {}/{}; update with `cargo install --git https://github.com/akropora/fih`",
                                                   std::env::consts::OS, std::env::consts::ARCH))?;
    let base = base();
    let file = format!("fih-{target}");
    let bin = get_bytes(&format!("{base}/dl/{file}"))?;
    let sums = ureq::get(&format!("{base}/dl/checksums.txt")).timeout(Duration::from_secs(15)).call()
        .map_err(|e| format!("checksums download failed: {e}"))?
        .into_string().map_err(|e| e.to_string())?;
    let want = find_sum(&sums, &file).ok_or_else(|| format!("{file} is not in checksums.txt"))?.to_string();

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("the binary has no parent directory")?;
    let tmp = dir.join(".fih.update.tmp");
    std::fs::write(&tmp, &bin).map_err(|e| format!("cannot write to {} ({e}); is the install dir writable?", dir.display()))?;
    let got = match sha256_file(&tmp) {
        Ok(g) => g,
        Err(e) => { let _ = std::fs::remove_file(&tmp); return Err(e); }
    };
    if got != want {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("SHA-256 mismatch (got {got}, want {want}); not updating"));
    }
    #[cfg(unix)]
    std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o755)).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &exe).map_err(|e| format!("cannot replace {} ({e}); is the install dir writable?", exe.display()))?;
    Ok(latest().unwrap_or_else(|| "the latest version".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_compiled_in() {
        assert!(!VERSION.is_empty());
        // The host that runs the tests is one we publish for (no Windows binary yet).
        assert!(cfg!(windows) || target().is_some(), "no target for {}/{}", std::env::consts::OS, std::env::consts::ARCH);
    }

    #[test]
    fn find_sum_reads_the_right_line() {
        let sums = "aaa111  fih-x86_64-unknown-linux-musl\nbbb222  fih-aarch64-unknown-linux-musl\n";
        assert_eq!(find_sum(sums, "fih-aarch64-unknown-linux-musl"), Some("bbb222"));
        assert_eq!(find_sum(sums, "fih-x86_64-unknown-linux-musl"), Some("aaa111"));
        assert_eq!(find_sum(sums, "fih-nope"), None);
    }
}
