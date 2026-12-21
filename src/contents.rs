//! What's in a file being written. It can be larger than the computer's
//! memory: it's kept in pages, as big as the pieces it's encrypted in, and
//! only those still needed here are in memory. The others are
//!
//! * on the server, as (part of) a stored file this one started from, or
//! * gone: uploaded already. If the file is a copy of one on this computer,
//!   they can be read there again should the upload have to start over (see
//!   `Original`)
//! * never written: zeros

use std::collections::BTreeMap;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::crypto::PLAIN_CHUNK;
use crate::drive::BlobRef;

pub const PAGE: u64 = PLAIN_CHUNK;

/// Enough to tell whether a page read again is what it was
type Print = [u8; 16];
const NO_PRINT: Print = [0; 16];

fn print(page: &[u8]) -> Print {
    let mut p: Print = NO_PRINT;
    p.copy_from_slice(&Sha256::digest(page)[..16]);
    // (Never taken for "not gone")
    p[0] |= 1;
    p
}

/// Where a page is
#[derive(Clone)]
#[cfg_attr(test, derive(Debug))]
pub enum Part {
    Here(Arc<Vec<u8>>),
    /// In this stored file (the first so many bytes; the rest is zeros)
    Stored(BlobRef, usize),
    /// Let go of; its fingerprint
    Gone(Print),
    Zeros,
}

/// What has to happen before some bytes can be changed
#[cfg_attr(test, derive(Debug, PartialEq))]
pub enum Need {
    Nothing,
    /// These pages must be here (see `provide`), and so much of them
    Pages(Vec<(u64, usize)>, BlobRef),
    /// Some of it is gone
    Gone,
}

#[derive(Default)]
pub struct Contents {
    len: u64,
    /// (A page may be shorter than it should be: the rest is zeros)
    pages: BTreeMap<u64, Arc<Vec<u8>>>,
    /// The first this many bytes are in a stored file, unless they're in
    /// `pages` or gone
    stored: Option<(BlobRef, u64)>,
    /// Fingerprints of the pages that are gone
    gone: Vec<Print>,
    any_gone: bool,
    /// Memory the pages take
    memory: u64,
}

impl From<Vec<u8>> for Contents {
    fn from(data: Vec<u8>) -> Self {
        let mut c = Contents::default();
        c.write(0, &data);
        c
    }
}

impl Contents {
    /// What a stored file holds
    pub fn stored(blob: BlobRef, len: u64) -> Self {
        Contents { len, stored: Some((blob, len)), ..Default::default() }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn memory(&self) -> u64 {
        self.memory
    }

    pub fn any_gone(&self) -> bool {
        self.any_gone
    }

    /// Pages in all
    pub fn pages(&self) -> u64 {
        self.len.div_ceil(PAGE)
    }

    /// How long page `i` is
    pub fn page_len(&self, i: u64) -> usize {
        self.len.saturating_sub(i * PAGE).min(PAGE) as usize
    }

    pub fn part(&self, i: u64) -> Part {
        if let Some(p) = self.pages.get(&i) {
            return Part::Here(p.clone());
        }
        match self.gone.get(i as usize) {
            Some(p) if *p != NO_PRINT => return Part::Gone(*p),
            _ => {}
        }
        match &self.stored {
            Some((b, len)) if i * PAGE < *len => Part::Stored(b.clone(), (len - i * PAGE).min(PAGE) as usize),
            _ => Part::Zeros,
        }
    }

    /// Whether bytes `from..to` can be changed right away
    pub fn need(&self, from: u64, to: u64) -> Need {
        let mut pages = Vec::new();
        let mut blob = None;
        for i in from / PAGE..to.div_ceil(PAGE) {
            match self.part(i) {
                Part::Here(_) | Part::Zeros => {}
                Part::Gone(_) => return Need::Gone,
                Part::Stored(b, len) => {
                    // (No need for what's overwritten entirely)
                    let end = ((i + 1) * PAGE).min(self.len);
                    if from > i * PAGE || to < end {
                        pages.push((i, len));
                        blob = Some(b);
                    }
                }
            }
        }
        match blob {
            Some(b) => Need::Pages(pages, b),
            None => Need::Nothing,
        }
    }

    /// A page from the stored file
    pub fn provide(&mut self, i: u64, mut data: Vec<u8>) {
        if let Part::Stored(_, len) = self.part(i) {
            data.truncate(len);
            self.memory += data.len() as u64;
            self.pages.insert(i, Arc::new(data));
        }
    }

    /// (What `need` says must have been done)
    pub fn write(&mut self, offset: u64, data: &[u8]) {
        let mut at = 0;
        while at < data.len() {
            let pos = offset + at as u64;
            let (i, start) = (pos / PAGE, (pos % PAGE) as usize);
            let n = (PAGE as usize - start).min(data.len() - at);
            let page = self.pages.entry(i).or_default();
            let before = page.len();
            // (Copied first if it's being uploaded right now)
            let page = Arc::make_mut(page);
            if page.len() < start {
                page.resize(start, 0);
            }
            let over = (page.len() - start).min(n);
            page[start..start + over].copy_from_slice(&data[at..at + over]);
            if page.len() + n - over > PAGE as usize / 2 {
                page.reserve_exact(PAGE as usize - page.len());
            }
            page.extend_from_slice(&data[at + over..at + n]);
            self.memory += (page.len() - before) as u64;
            at += n;
        }
        if !data.is_empty() {
            self.len = self.len.max(offset + data.len() as u64);
        }
    }

    /// Cut off or add zeros. (The page the new end is in must be here, or
    /// stored)
    pub fn resize(&mut self, len: u64) {
        if len < self.len {
            let first = len.div_ceil(PAGE);
            for (_, p) in self.pages.split_off(&first) {
                self.memory -= p.len() as u64;
            }
            let rest = (len % PAGE) as usize;
            if rest > 0
                && let Some(p) = self.pages.get_mut(&(len / PAGE))
                && p.len() > rest
            {
                self.memory -= (p.len() - rest) as u64;
                Arc::make_mut(p).truncate(rest);
            }
            if let Some((_, n)) = &mut self.stored {
                *n = (*n).min(len);
            }
            self.gone.truncate(first as usize);
            self.any_gone = self.gone.iter().any(|p| *p != NO_PRINT);
        }
        self.len = len;
    }

    /// Let go of the pages in memory before page `end`: they're uploaded.
    /// The first one is kept (programs look at the start of a file to see
    /// what it is), and the last (more is added to it)
    pub fn let_go(&mut self, end: u64) {
        let end = end.min(self.pages().saturating_sub(1));
        if end <= 1 {
            return;
        }
        let going: Vec<u64> = self.pages.range(1..end).map(|(i, _)| *i).collect();
        for i in going {
            let Some(p) = self.pages.remove(&i) else { continue };
            self.memory -= p.len() as u64;
            if self.gone.len() <= i as usize {
                self.gone.resize(i as usize + 1, NO_PRINT);
            }
            self.gone[i as usize] = print(&whole(p, PAGE as usize));
            self.any_gone = true;
        }
    }

    /// Everything that's gone (and what isn't in memory) can be read from
    /// this stored file now, which holds the first `len` bytes
    pub fn now_stored(&mut self, blob: BlobRef, len: u64) {
        self.stored = Some((blob, len.min(self.len)));
        self.gone = Vec::new();
        self.any_gone = false;
    }

    /// Bytes `from..`, at most `size`, if they're all here
    pub fn read(&self, from: u64, size: usize) -> Option<Vec<u8>> {
        let to = (from + size as u64).min(self.len);
        let mut out = Vec::with_capacity(to.saturating_sub(from) as usize);
        let mut at = from;
        while at < to {
            let (i, start) = (at / PAGE, (at % PAGE) as usize);
            let n = ((i + 1) * PAGE).min(to) - at;
            let want = out.len() + n as usize;
            match self.part(i) {
                Part::Here(p) => out.extend_from_slice(&p[start.min(p.len())..(start + n as usize).min(p.len())]),
                Part::Zeros => {}
                Part::Stored(..) | Part::Gone(_) => return None,
            }
            out.resize(want, 0);
            at += n;
        }
        Some(out)
    }
}

/// `page` as long as it should be
pub fn whole(page: Arc<Vec<u8>>, len: usize) -> Arc<Vec<u8>> {
    if page.len() == len {
        return page;
    }
    let mut p = page.to_vec();
    p.resize(len, 0);
    Arc::new(p)
}

/// The file on this computer that another program is copying to the drive.
/// Knowing it gives us the size the copy will have, and somewhere to read
/// it again if the server loses an upload halfway
pub struct Original {
    file: std::fs::File,
    pub name: String,
    pub size: u64,
    changed: (i64, i64),
}

impl Original {
    fn open(path: &Path, name: String) -> Option<Original> {
        // (Opening the link gives a handle of our own, wherever the file
        // moves; it doesn't wait for anything)
        let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
        let m = file.metadata().ok()?;
        m.is_file().then(|| Original { file, name, size: m.len(), changed: (m.mtime(), m.mtime_nsec()) })
    }

    /// The file that thread `pid` is about to copy to one called `name`:
    /// one that it has open for reading, not read yet, and of that name; or
    /// nearly ("film (copy).mp4", "film.mp4.part"); or the only one. (If
    /// that's wrong, not much is: what's read there is checked)
    pub fn find(pid: u32, name: &str) -> Option<Original> {
        let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        let mut found: Vec<(u8, PathBuf, String)> = Vec::new();
        for fd in fds.flatten() {
            // (0 to 2 are where a shell puts `<` and `>`: a program in
            // between may change anything)
            let number: i32 = fd.file_name().to_str()?.parse().ok()?;
            if number < 3 {
                continue;
            }
            let Ok(target) = std::fs::read_link(fd.path()) else { continue };
            let Some(from) = target.file_name().and_then(|n| n.to_str()).filter(|_| target.is_absolute()) else { continue };
            let info = std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{number}")).unwrap_or_default();
            let field = |k: &str| info.lines().find_map(|l| l.strip_prefix(k)).map(str::trim);
            let unread = field("pos:") == Some("0");
            let reading = field("flags:").and_then(|f| i32::from_str_radix(f, 8).ok()).is_some_and(|f| f & libc::O_ACCMODE == libc::O_RDONLY);
            // (Not even looked at if it's on our own drive, which couldn't
            // answer now, or another that may be slow to)
            let near = || field("mnt_id:").is_some_and(|id| on_this_computer(id, &mounts));
            let file = || std::fs::metadata(fd.path()).is_ok_and(|m| m.is_file() && m.len() > 0);
            if unread && reading && near() && file() {
                let alike = if from == name { 2 } else { nearly(from, name).into() };
                found.push((alike, fd.path(), from.to_string()));
            }
        }
        found.sort_by_key(|f| std::cmp::Reverse(f.0));
        let alone = found.len() == 1;
        let (alike, path, name) = found.into_iter().next()?;
        if alike == 0 && !alone {
            return None;
        }
        Original::open(&path, name)
    }

    /// Page `i`, if it's still what it was
    pub fn page(&self, i: u64, len: usize, before: Print) -> Option<Vec<u8>> {
        let mut data = vec![0; len];
        self.file.read_exact_at(&mut data, i * PAGE).ok()?;
        (print(&data) == before).then_some(data)
    }

    /// Nobody has changed it since
    pub fn untouched(&self) -> bool {
        self.file.metadata().is_ok_and(|m| m.len() == self.size && (m.mtime(), m.mtime_nsec()) == self.changed)
    }
}

/// Whether mount `id` (of `/proc/self/mountinfo`) is of a disk, rather than
/// of something a program or a server provides
fn on_this_computer(id: &str, mounts: &str) -> bool {
    let line = mounts.lines().find(|l| l.split(' ').next() == Some(id));
    let kind = line.and_then(|l| l.split_once(" - ")).and_then(|(_, rest)| rest.split(' ').next());
    kind.is_some_and(|k| k != "fuse" && !["fuse.", "nfs", "cifs", "smb", "9p", "ceph", "afs"].iter().any(|n| k.starts_with(n)))
}

/// Whether `copy` looks like the name of a copy of `from`
fn nearly(from: &str, copy: &str) -> bool {
    let stem = from.rsplit_once('.').map_or(from, |(s, _)| s);
    let stem = if stem.is_empty() { from } else { stem };
    copy.strip_prefix('.').filter(|_| !from.starts_with('.')).unwrap_or(copy).starts_with(stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob() -> BlobRef {
        BlobRef { url: "x".into(), key: [0; 32], meta_guess: 0 }
    }

    /// However it's written, it reads like an ordinary file
    #[test]
    fn like_a_plain_file() {
        let mut x = 12345u64;
        let mut random = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for _ in 0..20 {
            let mut plain: Vec<u8> = Vec::new();
            let mut c = Contents::default();
            for _ in 0..60 {
                if random(5) == 0 {
                    let n = random(5 * PAGE) as usize;
                    plain.resize(n, 0);
                    c.resize(n as u64);
                } else {
                    let (at, n) = (random(4 * PAGE) as usize, random(2 * PAGE) as usize);
                    let data: Vec<u8> = (0..n).map(|_| random(256) as u8).collect();
                    if n > 0 && plain.len() < at + n {
                        plain.resize(at + n, 0);
                    }
                    plain[at.min(at + n)..at + n].copy_from_slice(&data);
                    c.write(at as u64, &data);
                }
                assert_eq!(c.len(), plain.len() as u64);
                assert!(c.read(0, 10 << 20).unwrap() == plain);
                let at = random(5 * PAGE);
                let part = &plain[(at as usize).min(plain.len())..(at as usize + 5000).min(plain.len())];
                assert!(c.read(at, 5000).unwrap() == part);
                assert_eq!(c.memory(), c.pages.values().map(|p| p.len() as u64).sum::<u64>());
            }
        }
    }

    #[test]
    fn pages_come_and_go() {
        let mut c = Contents::from(vec![7; 5 * PAGE as usize + 10]);
        c.let_go(5);
        assert_eq!((c.memory(), c.any_gone()), (PAGE + 10, true));
        assert!(c.read(0, 1000).is_some() && c.read(PAGE, 1).is_none());
        assert_eq!(c.need(0, PAGE), Need::Nothing);
        assert_eq!(c.need(PAGE - 1, PAGE + 1), Need::Gone);
        let Part::Gone(p) = c.part(1) else { panic!() };
        assert!(p == print(&vec![7; PAGE as usize]));
        // All of it is stored now
        c.now_stored(blob(), 5 * PAGE + 10);
        assert!(!c.any_gone());
        assert_eq!(c.need(PAGE + 5, 3 * PAGE), Need::Pages(vec![(1, PAGE as usize)], blob()));
        c.provide(1, vec![7; PAGE as usize]);
        c.write(PAGE + 5, &vec![8; 2 * PAGE as usize - 5]);
        assert_eq!(c.read(PAGE, PAGE as usize * 2).unwrap()[..6], [7, 7, 7, 7, 7, 8]);
        // Cut in the middle of a stored page, then longer again: zeros
        c.resize(4 * PAGE + 100);
        c.resize(6 * PAGE);
        assert_eq!(c.need(4 * PAGE + 50, 4 * PAGE + 60), Need::Pages(vec![(4, 100)], blob()));
        c.provide(4, vec![7; PAGE as usize]);
        let page = c.read(4 * PAGE, PAGE as usize).unwrap();
        assert!(page[..100].iter().all(|b| *b == 7) && page[100..].iter().all(|b| *b == 0));
        assert!(matches!(c.part(5), Part::Zeros));
        // Large files that are only zeros take no memory
        let mut c = Contents::default();
        c.resize(80_000_000_000);
        assert_eq!((c.memory(), c.read(79_999_999_990, 100).unwrap().len()), (0, 10));
    }

    #[test]
    fn names_of_copies() {
        for (from, copy) in [
            ("film.mp4", "film.mp4"),
            ("film.mp4", "film (copy).mp4"),
            ("film.mp4", "film.mp4.part"),
            ("film.mp4", ".film.mp4.Xy12ab"),
            (".hidden", ".hidden (copy)"),
        ] {
            assert!(nearly(from, copy), "{from} {copy}");
        }
        assert!(!nearly("film.mp4", "notes.txt") && !nearly("libc.so.6", "film.mp4"));
    }

    #[test]
    fn mounts_on_this_computer() {
        let mounts = "29 1 252:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
            291 29 0:9 / /media/a\\040b rw shared:2 - fuse.cryptpad cryptpad rw\n\
            30 29 8:1 / /mnt rw - fuseblk /dev/sdb1 rw\n31 29 0:50 / /nas rw - nfs4 nas:/ rw";
        let near: Vec<bool> = ["29", "291", "30", "31", "9"].iter().map(|i| on_this_computer(i, mounts)).collect();
        assert_eq!(near, [true, false, true, false, false]);
    }

    #[test]
    fn the_original_is_found() {
        let dir = std::env::temp_dir().join(format!("cpm-original-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("film one.mp4");
        std::fs::write(&path, vec![5; 300_000]).unwrap();
        let pid = std::process::id();
        // (Other tests, in this same process, may have files open)
        assert!(Original::find(pid, "film one.mp4").is_none_or(|o| o.name != "film one.mp4"));
        let open = std::fs::File::open(&path).unwrap();
        let o = Original::find(pid, "film one (copy).mp4").unwrap();
        assert_eq!((o.size, o.name.as_str(), o.untouched()), (300_000, "film one.mp4", true));
        let right = print(&vec![5; PAGE as usize]);
        drop(open);
        std::fs::remove_file(&path).unwrap();
        assert!(o.page(1, PAGE as usize, right).is_some() && o.page(1, PAGE as usize, NO_PRINT).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
