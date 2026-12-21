//! Leaves nothing about the drive behind on this computer
//!
//! Other programs keep notes about the files they see: file managers store
//! thumbnails (see `thumbs`), and desktops a list of recently used files.
//! Both are cleared of the drive's files whenever it's unmounted. And there is
//! no log: the system's journal would keep it for months.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Programs that were busy with a file as the drive went away note that a
/// moment later: keep looking for this long
const LINGER: Duration = Duration::from_secs(6);
const LOOK_EVERY: Duration = Duration::from_millis(500);

// --- the drive's files in other programs' notes -----------------------------

/// Where the drive is mounted, and where earlier versions mounted it
pub fn places(mount_point: &Path) -> Vec<PathBuf> {
    let mut places = vec![mount_point.to_path_buf()];
    if mount_point.starts_with("/media") {
        let name = mount_point.file_name().unwrap_or_default();
        let earlier = [mount_point.ancestors().nth(2).map(Path::to_path_buf), dirs::home_dir()];
        // (Unless something else is there now)
        places.extend(earlier.into_iter().flatten().map(|p| p.join(name)).filter(|p| !p.exists()));
    }
    places
}

/// What the addresses of the drive's files start with (unescaped), also as
/// they're shown in the desktop's trash
pub fn addresses(mount_point: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for p in places(mount_point) {
        let p = p.display().to_string();
        out.push(format!("file://{p}/"));
        out.push(format!("trash:///{}\\", p.replace('/', "\\")));
    }
    out
}

/// Remove the drive's files from thumbnails and recent files, once
pub fn clear(mount_point: &Path) {
    crate::thumbs::clear(mount_point, None);
    clear_recent(mount_point);
}

/// The drive was just unmounted: the same, and again for a little while.
/// Stops if it's mounted again
pub fn clear_after_unmount(mount_point: &Path) {
    let (start, since) = (Instant::now(), SystemTime::now() - Duration::from_secs(1));
    clear(mount_point);
    while start.elapsed() < LINGER {
        std::thread::sleep(LOOK_EVERY);
        if crate::fs::is_cryptpad_mount(mount_point) {
            return;
        }
        crate::thumbs::clear(mount_point, Some(since));
        clear_recent(mount_point);
    }
}

/// The lists of recent files: the desktop's, and those of sandboxed programs
fn recent_lists() -> Vec<PathBuf> {
    const NAME: &str = "recently-used.xbel";
    let dirs_in = |p: PathBuf| -> Vec<PathBuf> {
        std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect()
    };
    let mut out: Vec<PathBuf> = dirs::data_dir().into_iter().map(|d| d.join(NAME)).collect();
    if let Some(home) = dirs::home_dir() {
        out.extend(dirs_in(home.join(".var/app")).into_iter().map(|d| d.join("data").join(NAME)));
        for app in dirs_in(home.join("snap")) {
            out.extend(dirs_in(app).into_iter().map(|d| d.join(".local/share").join(NAME)));
        }
    }
    out.retain(|p| p.symlink_metadata().is_ok_and(|m| m.is_file()));
    out
}

fn clear_recent(mount_point: &Path) {
    let ours = addresses(mount_point);
    for list in recent_lists() {
        let Ok(text) = std::fs::read_to_string(&list) else { continue };
        let Some(new) = without(&text, &ours) else { continue };
        if let Err(e) = crate::config::write_private(&list, new.as_bytes()) {
            log::warn!("couldn't remove the drive's files from the recent files: {e:#}");
        }
    }
}

/// A list of recent files without the `<bookmark>`s of files at `ours`.
/// None: there are none (or it isn't understood, and is left alone)
fn without(list: &str, ours: &[String]) -> Option<String> {
    const END: &str = "</bookmark>";
    let mut out = String::with_capacity(list.len());
    let (mut rest, mut found) = (list, false);
    while let Some(start) = rest.find("<bookmark ") {
        let tag = start + rest[start..].find('>')?;
        let end = match rest[..tag].ends_with('/') {
            true => tag + 1,
            false => tag + rest[tag..].find(END)? + END.len(),
        };
        let href = rest[start..tag].split_once("href=\"")?.1.split('"').next()?;
        let at = crate::thumbs::unescape(href.replace("&apos;", "'").replace("&amp;", "&").as_bytes());
        // (A folder may be listed with or without a slash at its end)
        if ours.iter().any(|o| at.starts_with(o) || at == o[..o.len() - 1]) {
            found = true;
            out.push_str(rest[..start].trim_end_matches([' ', '\t']));
            rest = rest[end..].strip_prefix('\n').unwrap_or(&rest[end..]);
        } else {
            out.push_str(&rest[..end]);
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    found.then_some(out)
}

// --- no log --------------------------------------------------------------------

/// What a program started by the desktop prints goes to the system's log.
/// We have nothing to say there (log messages aren't even compiled in, see
/// Cargo.toml), but libraries may, and so may programs we start, like the file
/// manager: send all of it nowhere, unless somebody is watching in a terminal
pub fn keep_quiet() {
    use std::io::IsTerminal;
    use std::os::fd::AsRawFd;
    let Ok(nowhere) = std::fs::OpenOptions::new().write(true).open("/dev/null") else { return };
    let seen = [(std::io::stdout().is_terminal(), 1), (std::io::stderr().is_terminal(), 2)];
    for (_, fd) in seen.into_iter().filter(|(terminal, _)| !terminal) {
        // SAFETY: plain syscall with a descriptor we own, and one that's
        // meant to be replaced
        unsafe { libc::dup2(nowhere.as_raw_fd(), fd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_drives_recent_files_go() {
        let ours = addresses(Path::new("/media/u/CryptPad/CryptDrive"));
        let entry = |href: &str| format!("  <bookmark href=\"{href}\" added=\"x\">\n    <info>\n    </info>\n  </bookmark>\n");
        let (a, b) = (entry("file:///home/u/a%20b.txt"), entry("file:///media/u/CryptPad/CryptDrive2/x"));
        let list = |entries: &[&str]| format!("<?xml?>\n<xbel version=\"1.0\"\n>\n{}</xbel>", entries.concat());
        let all = list(&[
            &entry("file:///media/u/CryptPad/CryptDrive/a%20b%C3%A9.txt"),
            &a,
            &entry("trash:///%5Cmedia%5Cu%5CCryptPad%5CCryptDrive%5C.Trash-1000%5Cfiles%5Cx.jpg"),
            &entry("file:///media/u/CryptPad/CryptDrive"),
            &b,
        ]);
        assert_eq!(without(&all, &ours).unwrap(), list(&[&a, &b]));
        assert_eq!(without(&list(&[&a, &b]), &ours), None);
        assert_eq!(without("<xbel><bookmark href=\"file:///media/u/CryptPad/CryptDrive/x\">", &ours), None, "cut off");
    }
}
