//! Keeps thumbnails of the drive's files off the disk
//!
//! File managers store the thumbnails they make in `~/.cache/thumbnails`,
//! whatever drive the files are on: small decrypted pictures of encrypted
//! files, left on the disk for good. There's no way to ask them not to for
//! one drive, so while it's mounted, a thread of ours watches that folder
//! and moves what belongs to the drive to `$XDG_RUNTIME_DIR` (which is in
//! memory, and only the user can read), with a link in its place. They
//! still show up as usual, also the next time a folder is opened, and go
//! when the drive is unmounted. (Or, with "Clear system thumbnails on unmount"
//! off, when the user logs out, as that memory is cleared then, or signs out.)
//!
//! With "Disable thumbnail caching", programs that make them can't open the drive's
//! files in the first place, and what's made anyway (by programs we don't
//! know, or notes that there's no thumbnail) is removed at once.
//!
//! The same goes for thumbnails that qimgv makes (see `viewer`).
//!
//! (A new thumbnail is on the disk for a moment as far as the file system is
//! concerned, but Linux writes new files out only after several seconds:
//! one that's gone by then normally never gets there.)

use std::ffi::{CString, OsStr};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use crate::drive::Tree;
use crate::viewer;

/// Most memory for them; the oldest go first (they're made again if needed)
const MOST: u64 = 256 << 20;
/// How long the watching thread takes to notice it should stop
const STOP_CHECK_MS: i32 = 300;
/// The text we look for is near the start of the file
const HEADER: u64 = 8192;

pub struct Keeper {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Start keeping thumbnails of files below `mount_point` in memory. `tree`
/// gives the drive as it is
pub fn keep_in_memory(mount_point: &Path, tree: Box<dyn Fn() -> Arc<Tree> + Send>) -> Option<Keeper> {
    let mut store = Store::new(mount_point)?;
    store.names = Some(Mutex::new(viewer::Names::new(crate::traces::places(mount_point), tree)));
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::Builder::new().name("thumbnails".into()).spawn(move || {
        // Left over from a crash, or from before the app did this
        store.clear(None, may_stay());
        if let Err(e) = store.watch(&stopped) {
            log::warn!("thumbnails of the drive's files may be stored on the disk: {e}");
        }
        store.clear(None, may_stay());
    });
    match thread {
        Ok(t) => Some(Keeper { stop, thread: Some(t) }),
        Err(e) => {
            log::warn!("couldn't look after thumbnails: {e}");
            None
        }
    }
}

/// Where desktops store thumbnails. It may not exist: some systems have
/// another way, and on new ones it appears with the first thumbnail
pub fn system_folder() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("thumbnails"))
}

/// "Disable thumbnail caching" is on
static DISABLED: AtomicBool = AtomicBool::new(false);

/// Returns whether that's a change
pub fn disable(on: bool) -> bool {
    DISABLED.swap(on, Ordering::Relaxed) != on
}

/// Whether thread `pid` mustn't open a file, as it would make a thumbnail of it
pub fn turned_away(pid: u32) -> bool {
    DISABLED.load(Ordering::Relaxed)
        && std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| makes_thumbnails(&c))
}

/// Whether that's the command line (with a NUL after each part) of a program
/// that only makes thumbnails: GNOME and the desktops related to it start one
/// for each file, with "thumbnail" in its name; Xfce has a service; and KDE
/// a plugin
fn makes_thumbnails(command_line: &[u8]) -> bool {
    let mut parts = command_line.split(|b| *b == 0).map(String::from_utf8_lossy);
    let name = |p: &str| p.rsplit('/').next().unwrap_or_default().to_lowercase();
    let Some(program) = parts.next().map(|p| name(&p)) else { return false };
    let ours = |n: &str| n.contains("thumbnail") || n == "tumblerd";
    let script = ["python", "perl", "sh", "bash", "dash"].iter().any(|i| {
        program.strip_prefix(i).is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'))
    });
    let mut rest = parts.take(2);
    ours(&program)
        || (script && rest.clone().find(|p| !p.starts_with('-')).is_some_and(|p| ours(&name(&p))))
        || (program.starts_with("kio") && rest.any(|p| name(&p) == "thumbnail.so"))
}

/// Those in memory may stay there while the drive isn't mounted: the user
/// wants that, and is signed in
fn may_stay() -> bool {
    let prefs = crate::config::Prefs::load();
    !prefs.clear_thumbnails && !prefs.disable_thumbnails && crate::config::Config::load().is_some()
}

/// Remove the thumbnails of files in the drive at `mount_point`, as the user
/// wants it: all, or only those made since some time
pub fn clear(mount_point: &Path, since: Option<SystemTime>) {
    if let Some(s) = Store::new(mount_point) {
        s.clear(since, may_stay());
    }
}

/// Remove all of them, whatever the setting (they're another account's)
pub fn clear_all(mount_point: &Path) {
    if let Some(s) = Store::new(mount_point) {
        s.clear(None, false);
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Store {
    cache: PathBuf,
    memory: PathBuf,
    /// The URIs of the drive's files start with one of these (unescaped)
    below: Vec<String>,
    /// qimgv's thumbnails
    viewer: Option<PathBuf>,
    /// What those of the drive's files are called, while it's mounted
    names: Option<Mutex<viewer::Names>>,
}

/// Where qimgv's are below `Store::memory`
const VIEWER: &str = "qimgv";

/// The file a thumbnail is of: `Thumb::URI` among the texts of the PNG file
fn made_from(thumbnail: &Path) -> Option<String> {
    let mut head = Vec::new();
    std::fs::File::open(thumbnail).ok()?.take(HEADER).read_to_end(&mut head).ok()?;
    let mut rest = head.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    loop {
        let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let kind = rest.get(4..8)?;
        if kind == b"IDAT" {
            return None;
        }
        let data = rest.get(8..8 + len)?;
        if kind == b"tEXt"
            && let Some(uri) = data.strip_prefix(b"Thumb::URI\0")
        {
            return Some(unescape(uri));
        }
        rest = rest.get(12 + len..)?;
    }
}

/// `%41` → `A`
pub fn unescape(uri: &[u8]) -> String {
    let mut out = Vec::with_capacity(uri.len());
    let mut i = 0;
    while i < uri.len() {
        let hex = uri.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match hex.and_then(|h| u8::from_str_radix(h, 16).ok()).filter(|_| uri[i] == b'%') {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(uri[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Store {
    fn new(mount_point: &Path) -> Option<Store> {
        Some(Store {
            cache: system_folder()?,
            memory: dirs::runtime_dir()?.join(format!("{}.thumbnails", crate::APP_ID)),
            below: crate::traces::addresses(mount_point),
            viewer: viewer::thumbnails(),
            names: None,
        })
    }

    /// Where the thumbnails in `sub` of our memory are from
    fn folder_of(&self, sub: &Path) -> PathBuf {
        match (&self.viewer, sub.strip_prefix(VIEWER)) {
            (Some(v), Ok(rest)) => v.join(rest),
            _ => self.cache.join(sub),
        }
    }

    /// `dir` is a folder that thumbnails are in, or may appear below
    fn matters(&self, dir: &Path) -> bool {
        [Some(&self.cache), self.viewer.as_ref()].into_iter().flatten().any(|r| r.starts_with(dir) || dir.starts_with(r))
    }

    /// The folders thumbnails are in: one per size, and notes about files
    /// that have none (`fail/<program>/`)
    fn folders(&self) -> Vec<PathBuf> {
        let dirs = |p: &Path| -> Vec<PathBuf> {
            let entries = std::fs::read_dir(p).into_iter().flatten().flatten();
            entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect()
        };
        let mut out = dirs(&self.cache);
        out.extend(dirs(&self.cache.join("fail")));
        out.extend(self.viewer.clone().filter(|v| v.is_dir()));
        out
    }

    fn is_ours(&self, thumbnail: &Path) -> bool {
        if self.viewer.is_some() && thumbnail.parent() == self.viewer.as_deref() {
            let names = self.names.as_ref().map(|n| n.lock().unwrap_or_else(|e| e.into_inner()));
            return names.is_some_and(|mut n| n.has(thumbnail));
        }
        made_from(thumbnail).is_some_and(|uri| self.below.iter().any(|b| uri.starts_with(b)))
    }

    /// Remove everything about the drive's files, in memory and on the disk
    /// (if `since` is given, only what's newer). With `stay`, those in memory
    /// are left there, with the links to them
    fn clear(&self, since: Option<SystemTime>, stay: bool) {
        let mut n = 0;
        for dir in self.folders() {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = e.path();
                if since.is_some_and(|s| e.metadata().and_then(|m| m.modified()).is_ok_and(|m| m < s)) {
                    continue;
                }
                let ours = match e.file_type() {
                    // (After a logout, only the link is left)
                    Ok(t) if t.is_symlink() => {
                        std::fs::read_link(&path).is_ok_and(|to| to.starts_with(&self.memory) && !(stay && to.exists()))
                    }
                    Ok(t) if t.is_file() => self.is_ours(&path),
                    _ => false,
                };
                if ours && std::fs::remove_file(&path).is_ok() {
                    n += 1;
                }
            }
        }
        if !stay {
            let _ = std::fs::remove_dir_all(&self.memory);
        }
        if n > 0 {
            log::info!("removed {n} thumbnail(s) of the drive's files");
        }
    }

    /// Move a thumbnail to memory, if it's of a file in the drive
    fn take(&self, dir: &Path, name: &OsStr) -> std::io::Result<()> {
        let path = dir.join(name);
        if !dir.starts_with(&self.cache) && Some(dir) != self.viewer.as_deref() {
            return Ok(());
        }
        if path.extension() != Some(OsStr::new("png")) || !path.symlink_metadata()?.is_file() || !self.is_ours(&path) {
            return Ok(());
        }
        if DISABLED.load(Ordering::Relaxed) {
            return std::fs::remove_file(&path);
        }
        let sub = dir.strip_prefix(&self.cache).unwrap_or(Path::new(VIEWER));
        let to = self.memory.join(sub);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&to)?;
        let (to, link) = (to.join(name), dir.join(format!(".{}.link", name.to_string_lossy())));
        std::fs::write(&to, std::fs::read(&path)?)?;
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&to, &link)?;
        // (In one step, so there's always one to show)
        std::fs::rename(&link, &path)?;
        self.make_room();
        Ok(())
    }

    fn make_room(&self) {
        let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut stack = vec![self.memory.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                match e.metadata() {
                    Ok(m) if m.is_dir() => stack.push(e.path()),
                    Ok(m) => files.push((m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len(), e.path())),
                    Err(_) => {}
                }
            }
        }
        let mut size: u64 = files.iter().map(|f| f.1).sum();
        if size <= MOST {
            return;
        }
        files.sort();
        for (_, len, path) in files {
            if size <= MOST / 4 * 3 {
                break;
            }
            if let Ok(sub) = path.strip_prefix(&self.memory) {
                let _ = std::fs::remove_file(self.folder_of(sub));
            }
            let _ = std::fs::remove_file(&path);
            size -= len;
        }
    }

    /// Look at every new file in the thumbnail folders, until `stop`
    fn watch(&self, stop: &AtomicBool) -> std::io::Result<()> {
        // SAFETY: plain syscall; the descriptor is owned from here on
        let fd = unsafe {
            match libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) {
                -1 => return Err(std::io::Error::last_os_error()),
                fd => OwnedFd::from_raw_fd(fd),
            }
        };
        let mut watched: std::collections::HashMap<i32, PathBuf> = Default::default();
        let add = |watched: &mut std::collections::HashMap<i32, PathBuf>, dir: PathBuf| {
            let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else { return };
            let events = libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE | libc::IN_CREATE | libc::IN_ONLYDIR;
            // SAFETY: valid descriptor and NUL-terminated path
            let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), events) };
            if wd >= 0 {
                watched.insert(wd, dir);
            }
        };
        // It may appear only now, or be deleted and appear again
        for folder in [Some(&self.cache), self.viewer.as_ref()].into_iter().flatten() {
            // (The folder itself, the one it's in, and if need be those up to
            // the one all caches are in)
            let caches = self.cache.parent().unwrap_or(&self.cache);
            let above = folder.ancestors().enumerate().take_while(|(i, a)| *i < 2 || a.starts_with(caches));
            for (_, dir) in above {
                add(&mut watched, dir.to_path_buf());
            }
        }
        add(&mut watched, self.cache.join("fail"));
        for d in self.folders() {
            add(&mut watched, d);
        }
        let mut buf = vec![0u8; 64 * 1024];
        while !stop.load(Ordering::Relaxed) {
            let mut p = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd; then a read into a buffer of that size
            let n = unsafe {
                if libc::poll(&mut p, 1, STOP_CHECK_MS) <= 0 {
                    continue;
                }
                libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
            };
            let mut at = 0;
            let size = std::mem::size_of::<libc::inotify_event>();
            while at + size <= n.max(0) as usize {
                // SAFETY: the kernel wrote a whole event there (unaligned)
                let ev: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(at).cast()) };
                let name = &buf[at + size..at + size + ev.len as usize];
                let name = OsStr::from_bytes(name.split(|b| *b == 0).next().unwrap_or_default());
                at += size + ev.len as usize;
                let Some(dir) = watched.get(&ev.wd).cloned() else { continue };
                let new = dir.join(name);
                if !self.matters(&new) {
                    continue;
                }
                if ev.mask & libc::IN_ISDIR != 0 {
                    // A size that wasn't used before (and what's in it by now)
                    let mut new = vec![new];
                    while let Some(d) = new.pop() {
                        add(&mut watched, d.clone());
                        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                            match e.file_type() {
                                Ok(t) if t.is_dir() && self.matters(&e.path()) => new.push(e.path()),
                                _ => drop(self.take(&d, &e.file_name())),
                            }
                        }
                    }
                } else if ev.mask & libc::IN_CREATE == 0
                    && let Err(e) = self.take(&dir, name)
                {
                    log::debug!("a thumbnail: {e}");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(uri: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, 2, 2);
        e.set_color(png::ColorType::Grayscale);
        e.add_text_chunk("Thumb::MTime".into(), "1".into()).unwrap();
        e.add_text_chunk("Thumb::URI".into(), uri.into()).unwrap();
        e.write_header().unwrap().write_image_data(&[1, 2, 3, 4]).unwrap();
        out
    }

    #[test]
    fn programs_that_make_thumbnails() {
        for (c, expected) in [
            ("/usr/bin/glycin-thumbnailer\0-i\0file:///x\0", true),
            ("/usr/bin/gdk-pixbuf-thumbnailer\0-s\0large\0", true),
            ("ffmpegthumbnailer\0-i\0x\0", true),
            ("gnome-thumbnail-font\0", true),
            ("/usr/lib/x86_64-linux-gnu/tumbler-1/tumblerd\0", true),
            ("/usr/bin/python3\0/usr/bin/some-thumbnailer\0x\0", true),
            ("/usr/lib/kf6/kioworker\0/usr/lib/plugins/kf6/kio/thumbnail.so\0thumbnail\0", true),
            ("/usr/lib/kf6/kioworker\0/usr/lib/plugins/kf6/kio/file.so\0file\0", false),
            ("/usr/bin/nautilus\0--gapplication-service\0", false),
            ("loupe\0/media/u/CryptPad/CryptDrive/thumbnail.png\0", false),
            ("cp\0thumbnail.so\0/home\0", false),
            ("bash\0", false),
            ("", false),
        ] {
            assert_eq!(makes_thumbnails(c.as_bytes()), expected, "{c}");
        }
    }

    #[test]
    fn only_the_drives_thumbnails_are_moved() {
        let base = std::env::temp_dir().join(format!("cpm-thumbs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let store = Store {
            cache: base.join("cache"),
            memory: base.join("memory"),
            below: crate::traces::addresses(Path::new("/media/u/My Drive")),
            viewer: Some(base.join("qimgv/thumbnails")),
            names: None,
        };
        let large = store.cache.join("large");
        std::fs::create_dir_all(&large).unwrap();
        let (ours, other) = (png("file:///media/u/My%20Drive/a%C3%A9.jpg"), png("file:///home/u/b.jpg"));
        // (Deleted files are shown in the desktop's trash, at another address)
        let trashed = png("trash:///%5Cmedia%5Cu%5CMy%20Drive%5C.Trash-1000%5Cfiles%5Ca.jpg");
        std::fs::write(large.join("old.png"), &ours).unwrap();
        std::fs::write(large.join("trashed.png"), &trashed).unwrap();
        std::fs::write(large.join("other.png"), &other).unwrap();
        store.clear(Some(SystemTime::now() + std::time::Duration::from_secs(60)), false);
        assert!(large.join("old.png").exists(), "older than asked");
        store.clear(None, false);
        assert!(!large.join("trashed.png").exists());
        assert!(!large.join("old.png").exists() && large.join("other.png").exists());

        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| store.watch(&stop).unwrap());
            std::thread::sleep(std::time::Duration::from_millis(200));
            // As desktops do it: written under another name, then renamed
            for (name, data) in [("new.png", &ours), ("mine.png", &other)] {
                std::fs::write(large.join("tmp"), data).unwrap();
                std::fs::rename(large.join("tmp"), large.join(name)).unwrap();
            }
            // And in a folder that appears only now
            let huge = store.cache.join("xx-large");
            std::fs::create_dir(&huge).unwrap();
            std::fs::write(huge.join("x.png"), &ours).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(400));
            // Or if there were none at all until now
            std::fs::rename(&store.cache, base.join("elsewhere")).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!store.cache.exists(), "it's not for us to create");
            let fail = store.cache.join("fail/some-program");
            std::fs::create_dir_all(&fail).unwrap();
            std::fs::write(fail.join("y.png"), &ours).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(400));
            assert!(std::fs::read_link(fail.join("y.png")).unwrap().starts_with(&store.memory));
            std::fs::remove_dir_all(&store.cache).unwrap();
            std::fs::rename(base.join("elsewhere"), &store.cache).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            stop.store(true, Ordering::Relaxed);
        });
        for p in [large.join("new.png"), store.cache.join("xx-large/x.png")] {
            assert!(std::fs::read_link(&p).unwrap().starts_with(&store.memory), "{}", p.display());
            assert_eq!(std::fs::read(&p).unwrap(), ours, "still there to be shown");
        }
        assert!(large.join("mine.png").symlink_metadata().unwrap().is_file());
        // They may stay in memory, but nothing on the disk, nor links to
        // what's gone
        std::fs::write(large.join("old.png"), &ours).unwrap();
        std::os::unix::fs::symlink(store.memory.join("large/gone.png"), large.join("gone.png")).unwrap();
        store.clear(None, true);
        assert!(large.join("old.png").symlink_metadata().is_err() && large.join("gone.png").symlink_metadata().is_err());
        assert_eq!(std::fs::read(large.join("new.png")).unwrap(), ours);
        store.clear(None, false);
        assert!(!store.memory.exists() && large.join("new.png").symlink_metadata().is_err());
        assert!(large.join("mine.png").exists() && large.join("other.png").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
