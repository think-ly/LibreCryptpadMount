//! Other running copies of the app, found through `/proc` by process name,
//! so older versions (other app IDs, lock names or install paths) are seen
//! too
//!
//! Each copy records which build it is in `$XDG_RUNTIME_DIR`; a copy with no
//! record, or a different one, is from another build (eg still running from
//! before an update). Every launch stops those first, then the usual
//! single-instance locks take over. `cryptpad-mount quit` stops them all

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Process name (`/proc/PID/comm`); our processes are non-dumpable, so
/// `/proc/PID/exe` can't be read
const PROCESS_NAME: &str = "cryptpad-mount";
/// How long a copy gets to unmount and exit after SIGTERM before SIGKILL
/// (it first finishes saving files being written, up to a minute)
const STOP_TIMEOUT: Duration = Duration::from_secs(75);
const POLL_EVERY: Duration = Duration::from_millis(50);
/// Time a copy that has just started gets to record its build
const RECORD_GRACE: Duration = Duration::from_millis(1000);

pub struct Instance {
    pub pid: u32,
    /// Running the same build as this process
    pub same_build: bool,
    /// It hasn't recorded its build (yet: it may have only just started)
    pub unrecorded: bool,
}

fn record_path(pid: u32) -> PathBuf {
    dirs::runtime_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("{}.{pid}.build", crate::APP_ID))
}

/// Identifies this binary: version plus the executable file's identity,
/// which changes on every rebuild or reinstall
fn build_id() -> String {
    let file = crate::own_file()
        .and_then(std::fs::metadata)
        .map(|m| format!("{}:{}:{}", m.dev(), m.ino(), m.mtime()))
        .unwrap_or_default();
    format!("{} {file}", env!("CARGO_PKG_VERSION"))
}

/// Note which build this process is; removed again by `Record`'s drop
pub fn record() -> Record {
    let path = record_path(std::process::id());
    if let Err(e) = std::fs::write(&path, build_id()) {
        log::warn!("couldn't write {}: {e}", path.display());
    }
    Record(path)
}

pub struct Record(PathBuf);

impl Drop for Record {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn read_proc(pid: u32, file: &str) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/{file}")).ok()
}

/// One of our processes, still running (zombies don't count), other than an
/// unmount helper (see `fs::MountWatcher`), which exits with its service
fn is_ours(pid: u32, uid: u32) -> bool {
    if read_proc(pid, "cmdline").is_some_and(|c| c.split('\0').any(|a| a == "--watch-mount")) {
        return false;
    }
    let Some(status) = read_proc(pid, "status") else {
        return false;
    };
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    field("Name:") == PROCESS_NAME
        && !field("State:").starts_with('Z')
        && field("Uid:").split_whitespace().next() == Some(&uid.to_string())
}

/// Every other copy of the app this user is running
pub fn others() -> Vec<Instance> {
    let me = std::process::id();
    // SAFETY: plain syscall with no arguments
    let uid = unsafe { libc::getuid() };
    let mine = build_id();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| pid != me && is_ours(pid, uid))
        .map(|pid| {
            let record = std::fs::read_to_string(record_path(pid)).ok();
            Instance {
                pid,
                same_build: record.as_deref() == Some(mine.as_str()),
                unrecorded: record.is_none(),
            }
        })
        .collect()
}

fn signal(pid: u32, sig: i32) {
    // SAFETY: plain syscall; the pid is one of this user's own processes
    unsafe {
        libc::kill(pid as i32, sig);
    }
}

/// Ask copies to quit (SIGTERM: the background service unmounts first) and
/// wait for them; any still running after `STOP_TIMEOUT` are killed
fn stop(pids: &[u32]) {
    // SAFETY: plain syscall with no arguments
    let uid = unsafe { libc::getuid() };
    for &pid in pids {
        signal(pid, libc::SIGTERM);
    }
    let mut deadline = Instant::now() + STOP_TIMEOUT;
    let mut said = false;
    while pids.iter().any(|&p| is_ours(p, uid)) && Instant::now() < deadline {
        std::thread::sleep(POLL_EVERY);
        // As long as it takes to copy what's still in its memory: killing it
        // would lose that
        if let Some(text) = crate::daemon::read_status()
            .filter(|s| pids.contains(&s.pid))
            .and_then(|s| s.saving.text())
        {
            deadline = Instant::now() + STOP_TIMEOUT;
            if !std::mem::replace(&mut said, true) {
                eprintln!("{text}…");
            }
        }
    }
    for &pid in pids.iter().filter(|&&p| is_ours(p, uid)) {
        log::warn!("process {pid} didn't quit in time; killing it");
        signal(pid, libc::SIGKILL);
    }
    for &pid in pids {
        let _ = std::fs::remove_file(record_path(pid));
    }
}

/// Ask the other copies of this build to quit, without waiting (copies of
/// another build may be a newer version that is replacing this one)
pub fn request_quit_same_build() {
    for i in others().into_iter().filter(|i| i.same_build) {
        signal(i.pid, libc::SIGTERM);
    }
}

/// Stop copies from another build, eg an older version still running after
/// an update
pub fn stop_other_builds() {
    // Copies started at the same moment as this one (eg several clicks)
    // haven't written their record yet: give them a moment to
    if others().iter().any(|i| i.unrecorded) {
        std::thread::sleep(RECORD_GRACE);
    }
    let old: Vec<u32> = others()
        .into_iter()
        .filter(|i| !i.same_build)
        .map(|i| i.pid)
        .collect();
    if !old.is_empty() {
        log::info!("stopping copies from another version: {old:?}");
        stop(&old);
    }
}

/// `cryptpad-mount quit`: stop every other copy (windows and the background
/// service, which unmounts the drive); returns how many there were
pub fn quit_all() -> usize {
    let all: Vec<u32> = others().into_iter().map(|i| i.pid).collect();
    stop(&all);
    all.len()
}
