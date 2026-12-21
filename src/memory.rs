//! How much memory the computer has, and how much of it we may use

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How long what's available is taken to stay the same
const GOOD_FOR: Duration = Duration::from_millis(250);

/// A value from /proc/meminfo, in bytes
fn meminfo(name: &str) -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))?;
    let kb: u64 = line.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kb * 1024)
}

/// All of it (4 GB if that can't be told)
pub fn total() -> u64 {
    meminfo("MemTotal").unwrap_or(4 << 30)
}

/// What we could still use: of the computer's memory, or of less if the
/// system set a limit for us
pub fn available() -> u64 {
    let computer = meminfo("MemAvailable").unwrap_or(1 << 30);
    computer.min(left_of_limit().unwrap_or(u64::MAX))
}

/// What's left of the limit of our control group, or one it's in
fn left_of_limit() -> Option<u64> {
    let groups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let own = groups.lines().find_map(|l| l.strip_prefix("0::/"))?;
    let top = std::path::Path::new("/sys/fs/cgroup");
    let number = |p: std::path::PathBuf| std::fs::read_to_string(p).ok()?.trim().parse::<u64>().ok();
    let left = |g: &std::path::Path| Some(number(g.join("memory.max"))?.saturating_sub(number(g.join("memory.current"))?));
    top.join(own).ancestors().take_while(|g| *g != top).filter_map(left).min()
}

/// `most`, or less when memory is short: a quarter of what's available and
/// `used` already, but at least `least`
pub fn share(used: u64, least: u64, most: u64) -> u64 {
    static NOW: AtomicU64 = AtomicU64::new(0);
    static AT: AtomicU64 = AtomicU64::new(0);
    static START: OnceLock<Instant> = OnceLock::new();
    let now = START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
    let at = AT.load(Ordering::Relaxed);
    if at == 0 || now - at.min(now) > GOOD_FOR.as_millis() as u64 {
        NOW.store(available(), Ordering::Relaxed);
        AT.store(now, Ordering::Relaxed);
    }
    ((NOW.load(Ordering::Relaxed) + used) / 4).clamp(least, most)
}

/// Give big buffers (file contents) memory of their own, which goes back to
/// the system as soon as they're dropped. By default, the C library starts
/// to hold on to it after the first few
pub fn return_freed_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: only sets a parameter, before other threads are started
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn memory_is_read() {
        assert!(super::total() >= super::available() && super::available() > 1 << 20);
    }
}
