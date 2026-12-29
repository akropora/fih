//! What differs between Unix and Windows: the shell, and stopping a command with everything
//! it started. On Windows the shell and its tools (`grep`, `tail`, ...) are the ones Git for
//! Windows ships, since fih needs git anyway.

use std::io;
use std::ops::{Deref, DerefMut};
use std::process::{Child, Command};

/// `bash` or `sh` (`name`), set to run `cmd`.
#[cfg(unix)]
pub fn shell(name: &str, cmd: &str) -> Command {
    let mut c = Command::new(name);
    c.args(["-c", cmd]);
    c
}

/// By full path: a bare `bash` on Windows is WSL's. `cmd` goes in the environment: msys globs
/// and unquotes the arguments it gets from a Windows program (`it's` arrives as `its`).
#[cfg(windows)]
pub fn shell(name: &str, cmd: &str) -> Command {
    let bin = git_usr_bin();
    let mut path = bin.as_os_str().to_owned();
    path.push(";");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let mut c = Command::new(bin.join(format!("{name}.exe")));
    c.args(["-c", r#"eval "$FIH_RUN""#]).env("FIH_RUN", cmd).env("PATH", path);
    c
}

/// `<git>/usr/bin`, from git's own `<git>/mingw64/libexec/git-core`.
#[cfg(windows)]
fn git_usr_bin() -> &'static std::path::Path {
    use std::path::{Path, PathBuf};
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let out = Command::new("git").arg("--exec-path").output().map(|o| o.stdout).unwrap_or_default();
        let core = String::from_utf8_lossy(&out).trim().to_string();
        Path::new(&core).ancestors().nth(3).unwrap_or(Path::new(r"C:\Program Files\Git")).join(r"usr\bin")
    })
}

/// A running command that `kill_all` stops together with everything it started: a process
/// group, or on Windows a job (`taskkill /T` loses the children of a parent that has exited).
pub struct Proc {
    child: Child,
    #[cfg(windows)]
    job: std::os::windows::io::OwnedHandle,
}

impl Deref for Proc {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.child
    }
}

impl DerefMut for Proc {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

#[cfg(unix)]
pub fn spawn(c: &mut Command) -> io::Result<Proc> {
    use std::os::unix::process::CommandExt;
    Ok(Proc { child: c.process_group(0).spawn()? })
}

#[cfg(unix)]
impl Proc {
    /// SIGKILL the group. No libc dep: `kill` reads a negative argument as a group id.
    pub fn kill_all(&self) {
        use std::process::Stdio;
        let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", self.id())])
            .stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(attrs: *const std::ffi::c_void, name: *const u16) -> std::os::windows::io::RawHandle;
    fn AssignProcessToJobObject(job: std::os::windows::io::RawHandle, process: std::os::windows::io::RawHandle) -> i32;
    fn TerminateJobObject(job: std::os::windows::io::RawHandle, exit_code: u32) -> i32;
}

#[cfg(windows)]
pub fn spawn(c: &mut Command) -> io::Result<Proc> {
    use std::os::windows::{io::{AsRawHandle, FromRawHandle, OwnedHandle}, process::CommandExt};
    /// Ctrl-C in the terminal does not reach the child, as with a Unix process group.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
    // SAFETY: null arguments ask for an unnamed job with default security; the handle is checked, then owned.
    let job = unsafe {
        let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(h)
    };
    let child = c.creation_flags(CREATE_NEW_PROCESS_GROUP).spawn()?;
    // Fails only for a child that has already exited, which has nothing left to kill.
    // ponytail: a process the child starts before this line is outside the job; a shell takes longer to load.
    // SAFETY: both handles are open for the whole call.
    unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
    Ok(Proc { child, job })
}

#[cfg(windows)]
impl Proc {
    pub fn kill_all(&self) {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: `job` is open as long as `self` lives.
        unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn the_shell_gets_its_command_verbatim() {
        let out = shell("bash", r#"printf '%s|' "it's" 'a\\b' *.none "$((1+1))" | cat; uname -s"#).output().unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        assert!(out.starts_with(r"it's|a\\b|*.none|2|"), "{out}");
        assert!(cfg!(unix) || out.contains("_NT"), "Git's bash, not WSL's: {out}");
    }

    /// The background `sleep` outlives its parent and holds the pipe open: only killing
    /// the whole tree lets the reader finish.
    #[test]
    fn a_command_takes_what_it_started_with_it() {
        for (cmd, timeout, label) in [("(sleep 20 &); echo hi", 10_000, "0"), ("(sleep 20 &); sleep 20", 1_000, "124")] {
            let t = Instant::now();
            let (code, _) = crate::tools::run_cmd(&mut shell("sh", cmd), Duration::from_millis(timeout), 400);
            assert_eq!(code, label, "{cmd}");
            assert!(t.elapsed() < Duration::from_secs(9), "{cmd} took {:?}", t.elapsed());
        }
    }
}
