//! Files being written through the mounted drive. They're kept in memory
//! (readable right away) and uploaded shortly after the last program closes
//! them; until then they can be renamed or deleted without touching the
//! server. That's how editors that save to a temporary file and rename it
//! over the original end up replacing the original, as they meant to
//!
//! Larger files are uploaded while they're being written, and only what
//! isn't uploaded yet is kept (see `contents`). Programs rarely change what
//! they wrote before. If one does:
//!
//! * and everything is still in memory, the upload starts over
//! * otherwise it's finished as it is (`settle`), and the change is made to
//!   that stored file, which the next upload reads what's missing from

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use tokio::sync::oneshot;

use crate::contents::{Contents, Need, Original, PAGE, Part, whole};
use crate::drive::BlobRef;

/// Draft inode numbers start here, far above the tree's
pub const FIRST_DRAFT_INO: u64 = 1 << 48;

/// A file is uploaded while it's being written from this size on
pub const STREAM_FROM: u64 = 8 * PAGE;
/// Files up to this size are kept in memory until they're saved
const KEEP: u64 = 32 << 20;
/// After a program changed what it had written before, uploading starts over
/// once it has written this much (twice that the next time, …), and this
/// many times; from then on, only when the file is closed
const STREAM_AGAIN_FROM: u64 = 8 << 20;
const MOST_RESTARTS: u32 = 8;

/// Written but not uploaded yet: this much, and this many closed files.
/// Beyond that programs are slowed down to the speed of the upload, so that
/// the progress they show is that of the copy to the server
const WINDOW: u64 = 2 << 20;
const FEW: usize = 3;

/// Most memory for files waiting to be uploaded, and what it may go down to
/// when the computer is short of it. (Not much is needed, as programs are
/// slowed down anyway)
const MOST_MEMORY: u64 = 256 << 20;
const LEAST_MEMORY: u64 = 48 << 20;

/// Whoever waits for a draft to be saved (`fsync`)
pub type Waiter = oneshot::Sender<anyhow::Result<()>>;

/// A file being written. If the drive already has a file of that name in
/// that folder, it's a new version of it
pub struct Draft {
    pub parent: u64,
    pub name: String,
    contents: Contents,
    /// File handles open for writing, and for reading only
    pub open: u32,
    reading: u32,
    /// Changed since the last upload
    pub dirty: bool,
    /// Bumped whenever the contents change, so an upload can tell whether
    /// it saved the latest state
    pub version: u64,
    /// The version that was uploaded, and is being added to the drive
    pub stored: u64,
    pub mtime: SystemTime,
    /// Failed uploads in a row
    pub failures: u32,
    /// Writing or uploading it failed for good: never uploaded
    pub broken: bool,
    /// Only kept here, never uploaded (the file manager's trash records, or
    /// things it moved to its trash before they were saved)
    pub local: bool,
    /// Save it even while it's open
    pub wanted: Vec<Waiter>,
    /// It's all written, going by the file it's a copy of: save it even
    /// while it's open
    pub complete: bool,
    /// The file on this computer it's a copy of
    pub original: Option<Arc<Original>>,
    /// Stored files that only this draft uses, if any
    pub leftovers: Vec<String>,

    /// Where the program has got to
    written: u64,
    /// The upload that's going on (counted), or the last one
    upload: u64,
    uploading: bool,
    /// Pages it has taken, and bytes the server has
    taken: u64,
    sent: u64,
    /// What was written before was changed: so many times
    restarts: u32,
    /// Finish the upload as it is, to change something in it
    settle: bool,
}

/// The next thing to upload
pub enum Next {
    Page(Arc<Vec<u8>>),
    /// Page `i` (so long), of which the first bytes are in a stored file
    Stored { i: u64, len: usize, blob: BlobRef, valid: usize },
    /// Page `i`, which is gone from memory, from the original
    Original { i: u64, len: usize, original: Arc<Original>, print: [u8; 16] },
    /// A page is needed again that's nowhere any more
    Lost,
    /// Nothing more yet
    Wait,
    /// That was all; the version it is
    End(u64),
    /// This upload isn't wanted any more
    Over,
}

/// What became of an upload that went through
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// It's the file, as it is now
    Current,
    /// The file has changed, and is based on what was uploaded
    Base,
    Useless,
}

/// Whether a program has to wait before it writes more
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Hold {
    No,
    /// For the upload to catch up
    Pace,
    /// For memory
    Memory,
    /// There's no memory left, and nothing is going to make room
    Full,
}

impl Draft {
    pub fn new(parent: u64, name: String, data: Vec<u8>) -> Self {
        Self::with(parent, name, data.into())
    }

    fn with(parent: u64, name: String, contents: Contents) -> Self {
        Draft {
            parent,
            name,
            written: contents.len(),
            contents,
            open: 0,
            reading: 0,
            dirty: false,
            version: 0,
            stored: 0,
            mtime: SystemTime::now(),
            failures: 0,
            broken: false,
            local: false,
            wanted: Vec::new(),
            complete: false,
            original: None,
            leftovers: Vec::new(),
            upload: 0,
            uploading: false,
            taken: 0,
            sent: 0,
            restarts: 0,
            settle: false,
        }
    }

    /// For changing a stored file
    pub fn of_stored(parent: u64, name: String, blob: BlobRef, len: u64) -> Self {
        // (Any part of it may be changed next)
        Draft { restarts: 1, ..Self::with(parent, name, Contents::stored(blob, len)) }
    }

    pub fn opened(&mut self, write: bool) {
        *(if write { &mut self.open } else { &mut self.reading }) += 1;
    }

    pub fn closed(&mut self, write: bool) {
        let n = if write { &mut self.open } else { &mut self.reading };
        *n = n.saturating_sub(1);
    }

    pub fn in_use(&self) -> bool {
        self.open + self.reading > 0
    }

    pub fn contents(&self) -> &Contents {
        &self.contents
    }

    pub fn len(&self) -> u64 {
        self.contents.len()
    }

    /// The size it'll have, as far as that's known
    pub fn size(&self) -> u64 {
        self.len().max(self.original.as_ref().map_or(0, |o| o.size))
    }

    /// Written, but not on the server
    pub fn unsent(&self) -> u64 {
        match self.stored == self.version && self.dirty {
            true => 0,
            // (Space that's only been reserved doesn't count)
            false => self.len().min(self.written).saturating_sub(self.sent),
        }
    }

    /// Bytes the server has
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// A program waits to change what's gone
    pub fn settle_wanted(&self) -> bool {
        self.settle
    }

    pub fn uploading(&self) -> bool {
        self.uploading
    }

    /// Everything the original has is written
    pub fn all_written(&self) -> bool {
        self.original.as_ref().is_some_and(|o| o.size == self.len())
    }

    /// Scratch files of editors and office suites (lock files, swap files,
    /// temporary outputs): kept here only, never uploaded
    pub fn is_scratch(&self) -> bool {
        self.local || is_scratch_name(&self.name)
    }

    /// GNOME writes a file that replaces another one under such a name, and
    /// renames it at the end
    fn is_replacement(&self) -> bool {
        !self.local && is_replacement_name(&self.name)
    }

    /// What it's called, or going to be
    pub fn shown_name(&self) -> &str {
        match &self.original {
            Some(o) if self.is_scratch() => &o.name,
            _ => &self.name,
        }
    }

    /// Has contents the server doesn't have yet (and should)
    pub fn unsaved(&self) -> bool {
        self.dirty && !self.broken && !self.is_scratch()
    }

    /// Can be uploaded to its end
    fn finished(&self) -> bool {
        (self.open == 0 && !self.is_scratch()) || !self.wanted.is_empty() || self.complete || self.settle
    }

    /// Worth uploading while it's being written
    fn streams(&self) -> bool {
        self.open > 0
            && (!self.is_scratch() || self.is_replacement())
            && match self.restarts {
                0 => self.written >= STREAM_FROM,
                n => n < MOST_RESTARTS && self.contents.memory() >= (STREAM_AGAIN_FROM << n).min(KEEP),
            }
    }

    /// Should be uploaded (or that should start)
    pub fn due(&self) -> bool {
        self.dirty
            && !self.broken
            && !self.local
            && !self.uploading
            && self.stored != self.version
            // (What's gone is about to be in the file that was just stored,
            // see `rebase`)
            && (self.stored == 0 || !self.contents.any_gone())
            && (self.finished() || self.streams())
    }

    pub fn touch(&mut self) {
        self.dirty = true;
        self.complete = false;
        self.version = number();
        self.mtime = SystemTime::now();
    }

    /// The upload going on (if any) is of no use any more
    fn start_over(&mut self) {
        self.upload = number();
        self.uploading = false;
        (self.taken, self.sent) = (0, 0);
    }

    /// Bytes from `from` on are about to change
    fn going_back(&mut self, from: u64) {
        if from < self.taken * PAGE {
            self.restarts += 1;
            self.start_over();
        }
    }

    /// The stored file `blob` holds its first `len` bytes
    fn based_on(&mut self, blob: BlobRef, len: u64) {
        self.contents.now_stored(blob, len);
        self.start_over();
        self.stored = 0;
        self.settle = false;
        self.restarts = self.restarts.max(1);
    }
}

/// Versions and uploads are numbered across all drafts: one may take
/// another's place, inode and all, while that's still on its way
fn number() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// What GLib's temporary files start with
const REPLACEMENT: &str = ".goutputstream-";

pub fn is_replacement_name(name: &str) -> bool {
    name.starts_with(REPLACEMENT)
}

pub fn is_scratch_name(name: &str) -> bool {
    name.starts_with(".~lock.")
        || name.starts_with(REPLACEMENT)
        || name.starts_with(".#")
        || name.starts_with("~$")
        || (name.starts_with('.')
            && name.len() > 4
            && name.rsplit_once('.').is_some_and(|(_, ext)| ext.len() == 3 && ext.starts_with("sw")))
}

/// What's still to be saved
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Unsaved {
    pub files: usize,
    /// Bytes not uploaded yet (of the whole files, as far as their size is
    /// known), and in all
    pub bytes: u64,
    #[serde(default)]
    pub total: u64,
    /// Some of the files' names
    pub names: Vec<String>,
}

#[derive(Default)]
pub struct Drafts {
    map: HashMap<u64, Draft>,
    /// Folder → name → draft
    names: HashMap<u64, HashMap<String, u64>>,
    next: u64,
    /// Memory the contents take up
    bytes: u64,
}

impl Drafts {
    pub fn get(&self, ino: u64) -> Option<&Draft> {
        self.map.get(&ino)
    }

    /// (Names, places and contents are changed with the methods below)
    pub fn get_mut(&mut self, ino: u64) -> Option<&mut Draft> {
        self.map.get_mut(&ino)
    }

    /// The draft shown as `name` in directory `parent`
    pub fn find(&self, parent: u64, name: &str) -> Option<u64> {
        self.names.get(&parent)?.get(name).copied()
    }

    /// Drafts in directory `parent`
    pub fn within(&self, parent: u64) -> impl Iterator<Item = (u64, &str)> {
        self.names.get(&parent).into_iter().flatten().map(|(name, ino)| (*ino, name.as_str()))
    }

    fn unlist(&mut self, ino: u64) {
        let Some(d) = self.map.get(&ino) else { return };
        if let Some(names) = self.names.get_mut(&d.parent) {
            if names.get(&d.name) == Some(&ino) {
                names.remove(&d.name);
            }
            if names.is_empty() {
                self.names.remove(&d.parent);
            }
        }
    }

    /// Start a draft. `ino` is the existing file's inode for a new version,
    /// else a fresh one is given
    pub fn insert(&mut self, ino: Option<u64>, draft: Draft) -> u64 {
        let ino = ino.unwrap_or_else(|| {
            self.next += 1;
            FIRST_DRAFT_INO + self.next
        });
        self.remove(ino);
        self.bytes += draft.contents.memory();
        self.names.entry(draft.parent).or_default().insert(draft.name.clone(), ino);
        self.map.insert(ino, draft);
        ino
    }

    pub fn remove(&mut self, ino: u64) -> Option<Draft> {
        self.unlist(ino);
        let d = self.map.remove(&ino)?;
        self.bytes -= d.contents.memory();
        Some(d)
    }

    /// Put back a draft that was removed, unless there's a new one. Whether
    /// it's to be uploaded now (what was going on with it before isn't)
    pub fn put_back(&mut self, ino: u64, mut draft: Draft) -> bool {
        if self.map.contains_key(&ino) || self.find(draft.parent, &draft.name).is_some() {
            return false;
        }
        draft.start_over();
        draft.stored = 0;
        let due = draft.due();
        self.insert(Some(ino), draft);
        due
    }

    pub fn rename(&mut self, ino: u64, parent: u64, name: &str) {
        self.unlist(ino);
        if let Some(d) = self.map.get_mut(&ino) {
            d.parent = parent;
            d.name = name.to_string();
            self.names.entry(parent).or_default().insert(name.to_string(), ino);
        }
    }

    /// Change a draft, keeping track of the memory it takes
    fn change<R>(&mut self, ino: u64, change: impl FnOnce(&mut Draft) -> R) -> Option<R> {
        let d = self.map.get_mut(&ino)?;
        let before = d.contents.memory();
        let r = change(d);
        self.bytes = self.bytes - before + d.contents.memory();
        Some(r)
    }

    /// What has to be done before bytes `from..to` can be written (or the
    /// file be cut or made longer there). `Need::Gone`: see `settle`
    pub fn need(&self, ino: u64, from: u64, to: u64) -> Need {
        let Some(d) = self.map.get(&ino) else { return Need::Nothing };
        if d.contents.any_gone() && from < d.taken * PAGE {
            return Need::Gone;
        }
        d.contents.need(from, to)
    }

    /// Finish the upload as it is: what's gone can be read there then
    pub fn settle(&mut self, ino: u64) {
        if let Some(d) = self.map.get_mut(&ino) {
            d.settle = true;
        }
    }

    pub fn provide(&mut self, ino: u64, page: u64, data: Vec<u8>) {
        self.change(ino, |d| d.contents.provide(page, data));
    }

    pub fn write(&mut self, ino: u64, offset: u64, data: &[u8]) {
        self.change(ino, |d| {
            d.going_back(offset);
            d.contents.write(offset, data);
            d.written = d.written.max(offset + data.len() as u64);
            d.touch();
        });
    }

    pub fn resize(&mut self, ino: u64, len: u64) {
        self.change(ino, |d| {
            // (A shorter last page may have been taken)
            d.going_back(len.min(d.len()));
            d.contents.resize(len);
            d.written = d.written.min(len);
            d.touch();
        });
    }

    /// Start again from nothing. Returns stored files that aren't needed
    /// any more
    #[must_use]
    pub fn clear(&mut self, ino: u64) -> Vec<String> {
        self.change(ino, |d| {
            d.contents = Contents::default();
            d.written = 0;
            d.restarts = 0;
            d.settle = false;
            d.start_over();
            d.touch();
            std::mem::take(&mut d.leftovers)
        })
        .unwrap_or_default()
    }

    /// Memory taken up
    #[cfg(test)]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Start uploading a draft: the number of the upload
    pub fn begin(&mut self, ino: u64) -> Option<u64> {
        let d = self.map.get_mut(&ino).filter(|d| d.due())?;
        d.start_over();
        d.uploading = true;
        Some(d.upload)
    }

    fn during(&mut self, ino: u64, upload: u64) -> Option<&mut Draft> {
        self.map.get_mut(&ino).filter(|d| d.upload == upload && d.uploading && !d.broken)
    }

    /// The next page for an upload
    pub fn next(&mut self, ino: u64, upload: u64) -> Next {
        let Some(d) = self.during(ino, upload) else { return Next::Over };
        let (i, finished, all) = (d.taken, d.finished(), d.len());
        let there = if finished { all } else { all.min(d.written) };
        if (i + 1) * PAGE > there && !(finished && i * PAGE < all) {
            return if finished { Next::End(d.version) } else { Next::Wait };
        }
        d.taken += 1;
        let len = d.contents.page_len(i);
        match d.contents.part(i) {
            Part::Here(p) => Next::Page(whole(p, len)),
            Part::Zeros => Next::Page(Arc::new(vec![0; len])),
            Part::Stored(blob, valid) => Next::Stored { i, len, blob, valid },
            Part::Gone(print) => match &d.original {
                Some(o) => Next::Original { i, len, original: o.clone(), print },
                None => Next::Lost,
            },
        }
    }

    /// The server has the first `bytes` of it now
    pub fn sent(&mut self, ino: u64, upload: u64, bytes: u64) {
        if self.during(ino, upload).is_none() {
            return;
        }
        self.change(ino, |d| {
            d.sent = bytes.min(d.len()).min(d.taken * PAGE);
            if d.len() > KEEP {
                d.contents.let_go(d.sent / PAGE);
            }
        });
    }

    /// An upload ended without result
    pub fn stopped(&mut self, ino: u64, upload: u64) {
        if let Some(d) = self.during(ino, upload) {
            d.start_over();
        }
    }

    /// An upload went through: `blob` holds the first `len` bytes of what
    /// was version `version`
    pub fn uploaded(&mut self, ino: u64, upload: u64, version: u64, blob: BlobRef, len: u64) -> Outcome {
        let Some(d) = self.during(ino, upload) else { return Outcome::Useless };
        if d.version == version && !d.settle {
            d.uploading = false;
            d.stored = version;
            return Outcome::Current;
        }
        if !d.contents.any_gone() && !d.settle {
            d.start_over();
            return Outcome::Useless;
        }
        d.based_on(blob, len);
        Outcome::Base
    }

    /// The file was uploaded (and perhaps saved), but has changed, or may
    /// still: whether `blob` is needed for what's gone from memory
    pub fn rebase(&mut self, ino: u64, blob: BlobRef, len: u64) -> bool {
        match self.map.get_mut(&ino) {
            Some(d) if d.contents.any_gone() || d.settle => {
                d.based_on(blob, len);
                true
            }
            _ => false,
        }
    }

    /// Whether the program writing draft `ino` should wait. `busy`:
    /// something else is being uploaded and will be for a while, so there's
    /// no point in waiting for that
    pub fn hold(&self, ino: u64, busy: bool) -> Hold {
        self.hold_at(ino, busy, || crate::memory::share(self.bytes, LEAST_MEMORY, MOST_MEMORY))
    }

    fn hold_at(&self, ino: u64, busy: bool, limit: impl FnOnce() -> u64) -> Hold {
        let Some(d) = self.map.get(&ino) else { return Hold::No };
        // (What an upload holds in memory is limited, see `sent`; and if it
        // had to wait for the others' memory, they'd wait for each other)
        if d.uploading {
            return if d.unsent() > WINDOW { Hold::Pace } else { Hold::No };
        }
        if self.bytes > limit() {
            return match self.map.values().any(|d| d.uploading || d.due() || d.unsent() == 0 && d.unsaved()) {
                true => Hold::Memory,
                false => Hold::Full,
            };
        }
        if busy || d.is_scratch() && !d.is_replacement() {
            return Hold::No;
        }
        let (mut files, mut bytes) = (0, 0);
        // (Not those that are only uploaded once they're closed)
        let coming = |d: &&Draft| d.unsaved() && d.stored != d.version && (d.open == 0 || d.uploading || d.streams());
        for d in self.map.values().filter(coming) {
            files += usize::from(d.open == 0);
            bytes += d.unsent();
        }
        match files > FEW || bytes > WINDOW {
            true => Hold::Pace,
            false => Hold::No,
        }
    }

    /// What's being uploaded now
    pub fn uploading_name(&self) -> Option<String> {
        self.map.values().find(|d| d.uploading).map(|d| d.shown_name().to_string())
    }

    /// Make room: what's not uploaded yet can be read again from the
    /// original
    pub fn shed(&mut self, ino: u64) -> bool {
        self.change(ino, |d| {
            if d.original.as_ref().is_some_and(|o| o.untouched()) {
                d.contents.let_go(u64::MAX);
                return true;
            }
            false
        })
        .unwrap_or(false)
    }

    /// Drafts still waiting to be uploaded (not scratch files, nor ones
    /// that failed to write and so are never uploaded)
    pub fn unsaved(&self) -> Unsaved {
        let mut u = Unsaved::default();
        for d in self.map.values().filter(|d| d.unsaved() || d.is_replacement() && d.uploading) {
            u.files += 1;
            u.total += d.size();
            u.bytes += match d.stored == d.version {
                true => 0,
                false => d.size().saturating_sub(d.sent),
            };
            // (What's going on now comes first)
            if d.uploading {
                u.names.insert(0, d.shown_name().to_string());
                u.names.truncate(3);
            } else if u.names.len() < 3 {
                u.names.push(d.shown_name().to_string());
            }
        }
        u
    }
}

/// A MIME type from the file name, for CryptPad's previews
pub fn mime_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(url: &str) -> BlobRef {
        BlobRef { url: url.into(), key: [0; 32], meta_guess: 0 }
    }

    fn written(d: &mut Drafts, name: &str, data: &[u8]) -> u64 {
        let mut new = Draft::new(1, name.into(), Vec::new());
        new.open = 1;
        new.touch();
        let ino = d.insert(None, new);
        d.write(ino, 0, data);
        ino
    }

    /// Take what there is to upload; how many pages that was
    fn take(d: &mut Drafts, ino: u64, upload: u64) -> (u64, Next) {
        for n in 0.. {
            match d.next(ino, upload) {
                Next::Page(_) | Next::Stored { .. } | Next::Original { .. } => {}
                end => return (n, end),
            }
        }
        unreachable!()
    }

    #[test]
    fn names_and_memory_are_kept_track_of() {
        let mut d = Drafts::default();
        let a = d.insert(None, Draft::new(1, "a".into(), vec![0; 10]));
        let b = d.insert(None, Draft::new(1, "b".into(), vec![0; 5]));
        assert_eq!((d.find(1, "a"), d.find(1, "b"), d.bytes()), (Some(a), Some(b), 15));
        d.write(a, 10, &[1; 90]);
        assert_eq!(d.bytes(), 105);
        // `b` takes the place of `a`, as after "mv b a"
        d.remove(a);
        d.rename(b, 1, "a");
        assert_eq!((d.find(1, "a"), d.find(1, "b"), d.bytes()), (Some(b), None, 5));
        d.rename(b, 2, "c");
        assert_eq!(d.within(1).count(), 0);
        assert_eq!(d.within(2).collect::<Vec<_>>(), [(b, "c")]);
        assert_eq!(d.unsaved().files, 0);
        d.get_mut(b).unwrap().touch();
        assert_eq!(d.unsaved(), Unsaved { files: 1, bytes: 5, total: 5, names: vec!["c".into()] });
        d.remove(b);
        assert_eq!((d.bytes(), d.unsaved().files), (0, 0));
    }

    /// Small files are uploaded once they're closed, larger ones while
    /// they're written; a change to what's taken starts that over
    #[test]
    fn uploads_follow_the_writer() {
        let mut d = Drafts::default();
        let a = written(&mut d, "a", &[1, 2, 3]);
        assert!(!d.get(a).unwrap().due() && d.begin(a).is_none());
        d.get_mut(a).unwrap().open = 0;
        let up = d.begin(a).unwrap();
        assert!(matches!(d.next(a, up), Next::Page(p) if p[..] == [1, 2, 3]));
        d.write(a, 0, &[9]);
        assert!(matches!(d.next(a, up), Next::Over));
        let up = d.begin(a).unwrap();
        assert!(matches!(d.next(a, up), Next::Page(p) if p[..] == [9, 2, 3]));
        let Next::End(v) = d.next(a, up) else { panic!() };
        assert_eq!(d.uploaded(a, up, v, blob("a"), 3), Outcome::Current);

        let b = written(&mut d, "b", &vec![5; STREAM_FROM as usize + 10]);
        let up = d.begin(b).unwrap();
        assert!(matches!(take(&mut d, b, up), (8, Next::Wait)));
        d.sent(b, up, STREAM_FROM);
        assert_eq!(d.get(b).unwrap().unsent(), 10);
        // More at the end: that goes on
        d.write(b, STREAM_FROM + 10, &vec![6; PAGE as usize]);
        assert!(matches!(take(&mut d, b, up), (1, Next::Wait)));
        // It's all in memory, so a change to its start isn't a problem
        assert_eq!(d.need(b, 0, 1), Need::Nothing);
        d.write(b, 0, &[0]);
        assert!(matches!(d.next(b, up), Next::Over) && !d.get(b).unwrap().due());
        d.get_mut(b).unwrap().open = 0;
        let up = d.begin(b).unwrap();
        assert!(matches!(take(&mut d, b, up), (10, Next::End(_))));
        // Deleted meanwhile
        d.remove(b);
        assert!(matches!(d.next(b, up), Next::Over));
    }

    /// Taken away for a change that then couldn't be made
    #[test]
    fn put_back() {
        let mut d = Drafts::default();
        let a = written(&mut d, "a", b"new");
        d.get_mut(a).unwrap().open = 0;
        let up = d.begin(a).unwrap();
        let (_, Next::End(v)) = take(&mut d, a, up) else { panic!() };
        assert_eq!(d.uploaded(a, up, v, blob("a"), 3), Outcome::Current);
        let aside = d.remove(a).unwrap();
        assert!(d.put_back(a, aside));
        assert_eq!((d.find(1, "a"), d.unsaved().files, d.bytes()), (Some(a), 1, 3));
        // Not over a newer one
        let aside = d.remove(a).unwrap();
        written(&mut d, "a", b"newer");
        assert!(!d.put_back(a, aside));
        assert_eq!(d.bytes(), 5);
    }

    /// Files larger than what's kept in memory, and changes to what's gone
    #[test]
    fn large_files_are_let_go_of() {
        let mut d = Drafts::default();
        let piece = vec![3; 8 * PAGE as usize];
        let a = written(&mut d, "a", &piece);
        let up = d.begin(a).unwrap();
        let mut len = piece.len() as u64;
        while len < 400 << 20 {
            let (_, Next::Wait) = take(&mut d, a, up) else { panic!() };
            d.sent(a, up, len);
            d.write(a, len, &piece);
            len += piece.len() as u64;
            assert!(d.bytes() <= KEEP + 2 * piece.len() as u64);
        }
        assert!(d.bytes() < 4 << 20, "{}", d.bytes());
        // Appending goes on; the header has to wait
        assert_eq!(d.need(a, len, len + 10), Need::Nothing);
        assert_eq!(d.need(a, 0, 10), Need::Gone);
        d.settle(a);
        let (_, Next::End(v)) = take(&mut d, a, up) else { panic!() };
        assert_eq!(d.uploaded(a, up, v, blob("first"), len), Outcome::Base);
        assert_eq!(d.need(a, PAGE, PAGE + 10), Need::Pages(vec![(1, PAGE as usize)], blob("first")));
        assert_eq!(d.need(a, 0, 10), Need::Nothing);
        d.write(a, 0, &[1; 10]);
        // From there it's uploaded again, once it's closed
        assert!(!d.get(a).unwrap().due());
        d.get_mut(a).unwrap().open = 0;
        let up = d.begin(a).unwrap();
        assert!(matches!(d.next(a, up), Next::Page(p) if p[..11] == [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 3]));
        assert!(matches!(d.next(a, up), Next::Stored { i: 1, valid, .. } if valid == PAGE as usize));
        let (n, Next::End(v)) = take(&mut d, a, up) else { panic!() };
        assert_eq!(n, len.div_ceil(PAGE) - 2);
        assert_eq!(d.uploaded(a, up, v, blob("second"), len), Outcome::Current);

        // One that can't be read anywhere any more
        let b = written(&mut d, "b", &vec![3; 2 * KEEP as usize]);
        let up = d.begin(b).unwrap();
        take(&mut d, b, up);
        d.sent(b, up, 2 * KEEP);
        d.stopped(b, up);
        let up = d.begin(b).unwrap();
        assert!(matches!(take(&mut d, b, up), (1, Next::Lost)));
    }

    /// Programs copying files are slowed down to the speed of the upload
    #[test]
    fn writers_wait() {
        let limit: u64 = 64 << 20;
        let mut d = Drafts::default();
        let a = written(&mut d, "a", &vec![1; 3 << 20]);
        let up = d.begin(a).unwrap();
        assert_eq!(d.hold_at(a, false, || limit), Hold::Pace);
        take(&mut d, a, up);
        d.sent(a, up, 2 << 20);
        assert_eq!(d.hold_at(a, false, || limit), Hold::No);
        // Others wait as well, unless it's going to take long
        let b = written(&mut d, "b", &vec![1; 2 << 20]);
        assert_eq!((d.hold_at(b, false, || limit), d.hold_at(b, true, || limit)), (Hold::Pace, Hold::No));
        assert_eq!(d.hold_at(b, true, || 1 << 20), Hold::Memory);
        // Scratch files are never uploaded, so waiting doesn't help them
        let mut d = Drafts::default();
        let c = written(&mut d, ".x.swp", &vec![1; 2 << 20]);
        assert_eq!((d.hold_at(c, false, || limit), d.hold_at(c, false, || 1 << 20)), (Hold::No, Hold::Full));
        // A few closed files, then the next has to wait
        let mut d = Drafts::default();
        for i in 0..6 {
            let f = written(&mut d, &format!("f{i}"), b"x");
            assert_eq!(d.hold_at(f, false, || limit), if i <= 3 { Hold::No } else { Hold::Pace }, "{i}");
            d.get_mut(f).unwrap().open = 0;
        }
    }

    #[test]
    fn scratch_names() {
        for n in [".~lock.report.odt#", ".goutputstream-ABC123", ".notes.txt.swp", ".#emacs", "~$doc.docx"] {
            assert!(is_scratch_name(n), "{n}");
        }
        for n in ["report.odt", ".hidden", "swap.sw", ".config", "notes.txt"] {
            assert!(!is_scratch_name(n), "{n}");
        }
        assert_eq!(mime_type("Photo.JPG"), "image/jpeg");
        assert_eq!(mime_type("noext"), "application/octet-stream");
    }
}
