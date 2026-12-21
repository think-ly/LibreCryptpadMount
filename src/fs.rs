//! FUSE view of the drive tree. Slow operations (network) are answered from
//! tokio tasks so browsing never blocks on a download. Changes (new folders,
//! renames, moves, deletes) are sent to the background service, which
//! applies them to the drive the way the web client does (see `edit`)

use std::collections::HashMap;
use std::ffi::OsStr;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, SystemTime};

use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, consts,
};
use tokio::sync::{mpsc, oneshot};

use crate::blob::{BlobStore, Size};
use crate::contents::{Need, Original, PAGE, Part};
use crate::config::MountAs;
use crate::drafts::{Draft, Drafts, Unsaved};
use crate::drive::{BlobRef, Kind, MAX_NAME, Node, Origin, ROOT_INO, Space, Touch, TrashDir, Tree};
use crate::edit::{self, Change, Errno};
use crate::saver::Saver;

const TTL: Duration = Duration::from_secs(2);
/// For sizes that aren't exact yet: asked for again every time
const NO_TTL: Duration = Duration::ZERO;
/// Every request from the kernel is answered within this time (an error at
/// worst), so programs reading the drive never hang on a slow network
const OP_TIMEOUT: Duration = Duration::from_secs(120);
/// The handles of files being written: for writing, and for reading them
/// meanwhile (others count up from there)
const WRITING: u64 = 0;
const WATCHING: u64 = 1;
const BLKSIZE: u32 = 128 * 1024;
/// Most folders inside each other
const DEEPEST: usize = 100;
/// A written file is uploaded this long after it's closed, so a rename
/// that follows (editors saving via a temporary file) comes first
const UPLOAD_AFTER_CLOSE: Duration = Duration::from_secs(1);
/// fsync waits at most this long for the upload
const FSYNC_TIMEOUT: Duration = Duration::from_secs(600);

pub struct Shared {
    /// Itself, for work that goes on in the background
    pub me: Weak<Shared>,
    pub tree: RwLock<Arc<Tree>>,
    pub blobs: BlobStore,
    pub rt: tokio::runtime::Handle,
    /// Where changes go (the background service's main loop)
    pub edits: mpsc::UnboundedSender<EditRequest>,
    /// Files being written (see `drafts`)
    pub drafts: Mutex<Drafts>,
    /// Saves them
    pub saver: Saver,
    /// Largest file the server accepts
    pub max_file: u64,
    /// The account's storage, once known: bytes used, and the limit
    pub storage: Mutex<Option<(u64, u64)>>,
    /// Tells open file manager windows about remote changes
    pub announcer: Arc<crate::announce::Announcer>,
}

impl Shared {
    pub fn drafts(&self) -> std::sync::MutexGuard<'_, Drafts> {
        self.drafts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Written files not uploaded yet
    pub fn unsaved(&self) -> Unsaved {
        self.drafts().unsaved()
    }

    pub fn tree(&self) -> Arc<Tree> {
        self.tree.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn storage(&self) -> std::sync::MutexGuard<'_, Option<(u64, u64)>> {
        self.storage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forget a draft
    pub fn drop_draft(&self, ino: u64) {
        let leftovers = self.drafts().remove(ino).map(|d| d.leftovers).unwrap_or_default();
        self.tidy_up(leftovers);
        self.saver.wrote();
        self.saver.made_room();
    }

    /// A draft that was taken away is needed after all
    fn put_back(&self, ino: u64, draft: Draft) {
        let due = self.drafts().put_back(ino, draft);
        if due {
            self.saver.schedule_soon(ino);
        }
    }

    /// Delete stored files only a draft used, in the background
    fn tidy_up(&self, channels: Vec<String>) {
        let Some(shared) = self.me.upgrade().filter(|_| !channels.is_empty()) else { return };
        self.rt.spawn(async move { crate::saver::discard(&shared, channels).await });
    }

    /// The contents of draft `ino`, from `offset` on
    async fn read_draft(&self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        let mut out = Vec::new();
        let mut at = offset;
        loop {
            // Page by page
            let part = self.drafts().get(ino).map(|d| {
                let c = d.contents();
                let end = (offset + size as u64).min(c.len());
                let n = ((at / PAGE + 1) * PAGE).min(end).saturating_sub(at) as usize;
                c.read(at, n).ok_or_else(|| (c.part(at / PAGE), n))
            });
            let Some(part) = part else {
                // Saved just now: it's an ordinary file
                let blob = match self.tree().nodes.get(&ino).map(|n| &n.kind) {
                    Some(Kind::Blob(b)) => b.clone(),
                    _ => {
                        log::warn!("read failed: a file that was being written is gone");
                        return Err(libc::EIO);
                    }
                };
                let rest = self.blobs.read(&blob, at, (offset + size as u64 - at) as u32).await;
                out.extend(rest.map_err(|e| {
                    log::warn!("read failed: {e:#}");
                    libc::EIO
                })?);
                return Ok(out);
            };
            let data = match part {
                Ok(data) if data.is_empty() => return Ok(out),
                Ok(data) => data,
                Err((Part::Stored(blob, valid), n)) => {
                    let mut page = crate::saver::stored_page(self, &blob, at / PAGE, valid).await.map_err(|e| {
                        log::warn!("read failed: {e:#}");
                        libc::EIO
                    })?;
                    let start = (at % PAGE) as usize;
                    page.resize(page.len().max(start + n), 0);
                    page[start..start + n].to_vec()
                }
                // Uploaded, but it can't be read back before all of it is
                Err((Part::Gone(print), n)) => {
                    let i = at / PAGE;
                    let (original, len, open) = {
                        let drafts = self.drafts();
                        let Some(d) = drafts.get(ino) else { continue };
                        (d.original.clone(), d.contents().page_len(i), d.open > 0)
                    };
                    let page = original.map(|o| tokio::task::spawn_blocking(move || o.page(i, len, print)));
                    let page = match page {
                        Some(p) => p.await.ok().flatten(),
                        None => None,
                    };
                    match page {
                        Some(p) => {
                            let start = (at % PAGE) as usize;
                            p[start..start + n].to_vec()
                        }
                        // (Nobody knows when a program that's still writing
                        // will be done)
                        None if open => return Err(libc::EBUSY),
                        None => {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            continue;
                        }
                    }
                }
                Err(_) => continue,
            };
            at += data.len() as u64;
            out.extend(data);
        }
    }

    /// Make a change to bytes `from..to` of draft `ino`, once what's needed
    /// for that is in memory. False if it isn't a draft any more: it was
    /// saved in the meantime
    async fn change_draft(&self, ino: u64, from: u64, to: u64, change: impl FnOnce(&mut Drafts)) -> Result<bool, i32> {
        loop {
            let need = {
                let mut drafts = self.drafts();
                if drafts.get(ino).is_none() {
                    return Ok(false);
                }
                let need = drafts.need(ino, from, to);
                if matches!(need, Need::Nothing) {
                    change(&mut drafts);
                    return Ok(true);
                }
                need
            };
            match need {
                Need::Nothing => {}
                Need::Gone => crate::saver::settle(self, ino).await?,
                Need::Pages(pages, blob) => {
                    for (i, len) in pages {
                        let page = crate::saver::stored_page(self, &blob, i, len).await.map_err(|e| {
                            log::warn!("couldn't read a file to change it: {e:#}");
                            libc::EIO
                        })?;
                        self.drafts().provide(ino, i, page);
                    }
                }
            }
        }
    }

    /// Make a file longer or shorter: as a draft, if it isn't one yet
    async fn resize(&self, ino: u64, size: u64) -> Result<(), i32> {
        loop {
            let len = self.drafts().get(ino).map(Draft::len);
            let Some(len) = len else {
                let blob = match self.tree().nodes.get(&ino).map(|n| &n.kind) {
                    Some(Kind::Blob(b)) => b.clone(),
                    _ => return Err(libc::ENOENT),
                };
                let info = self.blobs.info(&blob).await.map_err(|e| {
                    log::warn!("couldn't open a file for changing: {e:#}");
                    libc::EIO
                })?;
                // (Another program may have been quicker)
                if self.drafts().get(ino).is_none() {
                    CryptFs::start_replacement(self, ino, Some((blob, info.plain_size)), 0)?;
                }
                continue;
            };
            let from = size.min(len);
            let change = |d: &mut Drafts| {
                if size != len {
                    d.resize(ino, size);
                }
            };
            if self.change_draft(ino, from, from, change).await? {
                return Ok(());
            }
        }
    }

    /// Draft `ino` was changed: upload it if it's time
    fn changed(&self, ino: u64) {
        self.saver.wrote();
        let due = self.drafts().get(ino).is_some_and(|d| d.due());
        if due {
            self.saver.schedule_soon(ino);
        }
    }

    /// Replace the tree; returns the one before
    pub fn set_tree(&self, tree: Arc<Tree>) -> Arc<Tree> {
        std::mem::replace(&mut *self.tree.write().unwrap_or_else(PoisonError::into_inner), tree)
    }

    /// Change the tree in place
    pub fn change_tree(&self, change: impl FnOnce(&mut Tree)) {
        let mut tree = self.tree.write().unwrap_or_else(PoisonError::into_inner);
        // Whoever is looking something up is done in no time (nobody can
        // start now). Otherwise the whole tree would be copied, which still
        // works but is slow for a big drive
        for _ in 0..100 {
            if Arc::strong_count(&tree) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_micros(20));
        }
        change(Arc::make_mut(&mut tree));
    }
}

/// A change for the background service to make
pub struct EditRequest {
    pub space: Space,
    pub change: Change,
    /// What it does to the mounted tree
    pub touches: Vec<Touch>,
    /// Moved to the trash by the file manager as `name` (trash key, name)
    pub trash_name: Option<(String, String)>,
    /// Told once the mounted tree includes the change
    pub accepted: Option<oneshot::Sender<anyhow::Result<()>>>,
    /// Told once the server has it
    pub committed: Option<oneshot::Sender<anyhow::Result<()>>>,
    /// Only if this is (still) so
    pub provided: Option<DraftAt>,
}

/// A draft's place and contents
#[derive(Debug, Clone, PartialEq)]
pub struct DraftAt {
    pub ino: u64,
    pub version: u64,
    pub parent: u64,
    pub name: String,
}

impl DraftAt {
    pub fn holds(&self, drafts: &Drafts) -> bool {
        let is = |d: &Draft| d.version == self.version && d.parent == self.parent && d.name == self.name;
        drafts.get(self.ino).is_some_and(is)
    }
}

/// The `errno` for a failed change
pub fn errno_of(e: &anyhow::Error) -> i32 {
    e.downcast_ref::<Errno>().map(|e| e.0).unwrap_or(libc::EIO)
}

/// The title to store for an entry renamed to `name`: documents and links
/// are shown as `Title (app).html` / `Title (link).html`
fn title_from_name(name: &str, app: Option<&str>, link: bool) -> String {
    let suffix = match (app, link) {
        (_, true) => Some(" (link).html".to_string()),
        (Some(a), _) => Some(format!(" ({a}).html")),
        _ => None,
    };
    match suffix.and_then(|s| name.strip_suffix(&s)) {
        Some(t) if !t.trim().is_empty() => t.to_string(),
        _ => name.to_string(),
    }
}

/// Names file managers use for their trash folder on removable drives:
/// refused, so they offer to delete for good instead (which here moves
/// things to CryptPad's own trash)
fn is_trash_dir(name: &str) -> bool {
    name == ".Trash" || name.starts_with(".Trash-")
}

/// A planned change: where, what, and what it does to the tree
type Plan = (Space, Change, Vec<Touch>);

/// An open file that's only read
struct Reading {
    ino: u64,
    /// More than its start was read
    deep: bool,
}

/// A folder's contents as they were when a program started listing them
type Listing = Arc<Vec<(u64, FileType, Arc<str>)>>;

pub struct CryptFs {
    shared: Arc<Shared>,
    uid: u32,
    gid: u32,
    next_handle: u64,
    reading: HashMap<u64, Reading>,
    /// How many times each file is open for reading
    open: HashMap<u64, u32>,
    listings: HashMap<u64, Listing>,
    /// The stored file whose contents the kernel may still have in its
    /// cache for an inode (they never change, so it can keep them)
    cached: HashMap<u64, Arc<str>>,
    /// The file opened last, and the folder it's in
    last_opened: (u64, u64),
}

impl CryptFs {
    pub fn new(shared: Arc<Shared>) -> Self {
        // SAFETY: getuid/getgid cannot fail
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        CryptFs {
            shared,
            uid,
            gid,
            next_handle: 1,
            reading: HashMap::new(),
            open: HashMap::new(),
            listings: HashMap::new(),
            cached: HashMap::new(),
            last_opened: (0, 0),
        }
    }

    fn tree(&self) -> Arc<Tree> {
        self.shared.tree()
    }

    fn handle(&mut self) -> u64 {
        self.next_handle += 1;
        self.next_handle
    }

    fn draft_attr(&self, ino: u64, d: &Draft) -> FileAttr {
        Self::attr_of(self.uid, self.gid, ino, d)
    }

    fn attr_of(uid: u32, gid: u32, ino: u64, d: &Draft) -> FileAttr {
        let size = d.len();
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: d.mtime,
            mtime: d.mtime,
            ctime: d.mtime,
            crtime: d.mtime,
            kind: FileType::RegularFile,
            perm: 0o600,
            nlink: 1,
            uid,
            gid,
            rdev: 0,
            blksize: BLKSIZE,
            flags: 0,
        }
    }

    /// A draft's attributes, if `ino` is one
    fn draft_attr_of(&self, ino: u64) -> Option<FileAttr> {
        let drafts = self.shared.drafts();
        drafts.get(ino).map(|d| self.draft_attr(ino, d))
    }

    /// A draft for a new version of file `ino`: an empty one, or to change
    /// what's `stored` (which is read as needed)
    fn start_replacement(shared: &Shared, ino: u64, stored: Option<(BlobRef, u64)>, open: u32) -> Result<(), i32> {
        let (parent, name) = shared.tree().place_of(ino).ok_or(libc::ENOENT)?;
        let mut d = match stored {
            Some((blob, len)) => Draft::of_stored(parent, name.to_string(), blob, len),
            None => {
                let mut d = Draft::new(parent, name.to_string(), Vec::new());
                d.touch();
                d
            }
        };
        d.open = open;
        shared.drafts().insert(Some(ino), d);
        Ok(())
    }

    /// Run network work off the FUSE thread, giving up after `OP_TIMEOUT`;
    /// `fallback` answers if it times out
    fn spawn<F, T>(&self, work: F, fallback: T, done: impl FnOnce(T) + Send + 'static)
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        self.shared.rt.spawn(async move {
            match tokio::time::timeout(OP_TIMEOUT, work).await {
                Ok(v) => done(v),
                Err(_) => {
                    log::warn!("a request took longer than {OP_TIMEOUT:?}; giving up");
                    done(fallback)
                }
            }
        });
    }

    /// Whether a request comes from our own announcing thread (see
    /// `announce`): those are only acknowledged, never acted on
    fn ours(&self, req: &Request<'_>) -> bool {
        self.shared.announcer.is_ours(req.pid())
    }

    /// What a name gone remotely looked like, so the kernel lets the
    /// announcing thread remove it
    fn gone_attr(&self, ino: u64, dir: bool) -> FileAttr {
        let kind = if dir { Kind::Dir(Default::default()) } else { Kind::Text(Default::default()) };
        let node = Node::new(kind, SystemTime::now());
        let mut a = Self::attr(self.uid, self.gid, ino, &node, 0);
        a.perm = if dir { 0o700 } else { 0o600 };
        a
    }

    /// Our `unlink`/`rmdir` of a name gone remotely: nothing to do but say
    /// yes. Any other name is refused, so this never removes anything
    fn announce_gone(&self, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        match name.to_str().is_some_and(|n| self.shared.announcer.take_gone(parent, n)) {
            true => reply.ok(),
            false => reply.error(libc::ENOENT),
        }
    }

    /// Our `mknod`/`mkdir` of a name that appeared remotely: answer with
    /// what is there
    fn announce_new(&self, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(n) = name.to_str().filter(|n| self.shared.announcer.take_new(parent, n)) else {
            return reply.error(libc::EEXIST);
        };
        let ino = match self.tree().nodes.get(&parent).map(|p| &p.kind) {
            Some(Kind::Dir(c)) => c.get(n).copied(),
            _ => None,
        };
        let Some(ino) = ino else {
            return reply.error(libc::ENOENT);
        };
        self.with_attr(ino, move |r| match r {
            Ok((a, ttl)) => reply.entry(&ttl, &a, 0),
            Err(e) => reply.error(e),
        });
    }

    fn attr(uid: u32, gid: u32, ino: u64, node: &Node, size: u64) -> FileAttr {
        let (kind, perm, nlink) = match node.kind {
            Kind::Dir(_) => (FileType::Directory, 0o700, 2),
            Kind::Blob(_) => (FileType::RegularFile, 0o600, 1),
            // Documents' launchers can't be edited as files
            Kind::Text(_) => (FileType::RegularFile, 0o400, 1),
        };
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: node.mtime,
            mtime: node.mtime,
            ctime: node.mtime,
            crtime: node.mtime,
            kind,
            perm,
            nlink,
            uid,
            gid,
            rdev: 0,
            blksize: BLKSIZE,
            flags: 0,
        }
    }

    /// Send a change to the background service; `done` gets the outcome, as
    /// soon as the mounted tree includes it
    fn edit(&self, plan: Plan, done: impl FnOnce(Result<(), i32>) + Send + 'static) {
        self.edit_full(plan, None, None, done);
    }

    fn edit_full(
        &self,
        (space, change, touches): Plan,
        trash_name: Option<(String, String)>,
        committed: Option<oneshot::Sender<anyhow::Result<()>>>,
        done: impl FnOnce(Result<(), i32>) + Send + 'static,
    ) {
        let (tx, rx) = oneshot::channel();
        let req = EditRequest {
            space,
            change,
            touches,
            trash_name,
            accepted: Some(tx),
            committed,
            provided: None,
        };
        if self.shared.edits.send(req).is_err() {
            return done(Err(libc::EIO));
        }
        self.spawn(
            async move { rx.await.unwrap_or_else(|_| Err(anyhow::anyhow!("dropped"))) },
            Err(anyhow::anyhow!("timed out")),
            move |r| {
                done(r.map_err(|e| {
                    log::warn!("change failed: {e:#}");
                    errno_of(&e)
                }))
            },
        );
    }

    /// The child `name` of directory `parent`: its inode and origin
    fn child(&self, parent: u64, name: &OsStr) -> Result<(u64, Origin, bool), i32> {
        let tree = self.tree();
        let children = tree.children(parent).ok_or(libc::ENOTDIR)?;
        let ino = *name.to_str().and_then(|n| children.get(n)).ok_or(libc::ENOENT)?;
        let origin = tree.origins.get(&ino).cloned().ok_or(libc::EPERM)?;
        let is_dir = matches!(tree.nodes.get(&ino).map(|n| &n.kind), Some(Kind::Dir(_)));
        Ok((ino, origin, is_dir))
    }

    /// The space and folder path of directory `ino`
    fn folder_of(&self, ino: u64) -> Result<(Space, Vec<String>), i32> {
        self.tree()
            .origins
            .get(&ino)
            .and_then(Origin::folder)
            .ok_or(libc::ENOTDIR)
    }

    /// The same, if things can be changed there
    fn writable_folder_of(&self, ino: u64) -> Result<(Space, Vec<String>), i32> {
        let (space, path) = self.folder_of(ino)?;
        match &space {
            Space::Shared(id) if self.tree().view_only.contains(id) => Err(libc::EROFS),
            _ => Ok((space, path)),
        }
    }

    /// Delete something in the trash for good, then release its files'
    /// storage (unpin), as emptying the trash in the web client does
    fn purge(&self, ino: u64, (key, idx, fingerprint): (String, usize, String), done: impl FnOnce(Result<(), i32>) + Send + 'static) {
        let released = Arc::new(Mutex::new(Vec::new()));
        let shared = self.shared.clone();
        let channels = released.clone();
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        self.shared.rt.spawn(async move {
            // Only once the drive really doesn't refer to them any more
            if matches!(rx.await, Ok(Ok(()))) {
                let channels = std::mem::take(&mut *channels.lock().unwrap_or_else(PoisonError::into_inner));
                if !channels.is_empty() {
                    crate::saver::release(&shared, channels).await;
                }
            }
        });
        let plan = (Space::Main, edit::purge(key, idx, fingerprint, released), vec![Touch::Untrashed { ino }]);
        self.edit_full(plan, None, Some(tx), done);
    }

    /// The trash's `files` and `info`
    #[cfg(test)]
    fn trash_dirs_for_test(&self) -> (u64, u64) {
        let find = |d| *self.tree().origins.iter().find(|(_, o)| matches!(o, Origin::TrashDir(t) if *t == d)).unwrap().0;
        (find(TrashDir::Files), find(TrashDir::Info))
    }

    fn trash_dir(&self, ino: u64) -> Option<TrashDir> {
        match self.tree().origins.get(&ino) {
            Some(Origin::TrashDir(t)) => Some(*t),
            _ => None,
        }
    }

    /// Deleting a file, document or folder: into CryptPad's trash, or for
    /// good in a shared folder (which has none)
    fn plan_remove(&self, ino: u64, origin: Origin) -> Result<Plan, i32> {
        let (space, parent, key) = match origin {
            Origin::Folder { space, path } => {
                let mut path = path.to_vec();
                let key = path.pop().ok_or(libc::EBUSY)?;
                (space, path, key)
            }
            Origin::Entry { space, parent, key, .. } => (space, parent.to_vec(), key),
            // Removes the shared folder from the user's drive (into the trash)
            Origin::SharedRoot { parent, key, .. } => (Space::Main, parent, key),
            _ => return Err(libc::EPERM),
        };
        let mut touches = vec![Touch::Gone { ino }];
        if space == Space::Main {
            touches.push(Touch::Trashed { key: key.clone() });
        }
        Ok((space.clone(), edit::remove(space, parent, key), touches))
    }

    /// The file manager moving something to its trash (`.Trash-<uid>/files`):
    /// into CryptPad's trash, as `newname` there. Shared folders have no
    /// trash, so the file manager offers to delete for good instead
    fn plan_trash(&self, parent: u64, name: &OsStr, newparent: u64, newname: &str) -> Result<(Plan, String), i32> {
        let (ino, origin, _) = self.child(parent, name)?;
        let key = match &origin {
            Origin::Folder { space: Space::Main, path } => path.last().ok_or(libc::EBUSY)?.clone(),
            Origin::Entry { space: Space::Main, key, .. } | Origin::SharedRoot { key, .. } => key.clone(),
            Origin::Folder { space: Space::Shared(_), .. } | Origin::Entry { space: Space::Shared(_), .. } => {
                return Err(libc::EXDEV);
            }
            _ if newname.is_empty() => return Err(libc::EINVAL),
            _ => return Err(libc::EPERM),
        };
        let (space, change, mut touches) = self.plan_remove(ino, origin)?;
        // It keeps its inode there (after leaving its folder)
        let moved = Touch::Moved { ino, parent: newparent, name: newname.to_string() };
        touches.insert(1, moved);
        Ok(((space, change, touches), key))
    }

    fn move_to_trash(
        &self,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: String,
        done: impl FnOnce(Result<(), i32>) + Send + 'static,
    ) {
        match self.plan_trash(parent, name, newparent, &newname) {
            Ok((plan, key)) => self.edit_full(plan, Some((key, newname)), None, done),
            Err(e) => done(Err(e)),
        }
    }

    /// Save draft `ino` now, before others and even if it's open; `done`
    /// hears how that went
    fn saved(&self, ino: u64, done: impl FnOnce(Result<(), i32>) + Send + 'static) {
        let (tx, rx) = oneshot::channel();
        match self.shared.drafts().get_mut(ino).filter(|d| d.unsaved()) {
            Some(_) if self.shared.saver.uploader().is_none() => return done(Err(libc::ENETDOWN)),
            Some(d) => d.wanted.push(tx),
            None => return done(Ok(())),
        }
        self.shared.saver.schedule_first(ino);
        self.shared.rt.spawn(async move {
            match tokio::time::timeout(FSYNC_TIMEOUT, rx).await {
                // (No answer: it was deleted)
                Ok(Ok(Ok(())) | Err(_)) => done(Ok(())),
                Ok(Ok(Err(e))) => {
                    log::warn!("couldn't save a file right away: {e:#}");
                    done(Err(errno_of(&e)))
                }
                Err(_) => done(Err(libc::ETIMEDOUT)),
            }
        });
    }

    /// Restoring from the trash (the file manager's Restore or Undo): back
    /// into folder `newparent` as `newname`
    fn plan_restore(&self, ino: u64, origin: Origin, name: &OsStr, newparent: u64, newname: &str) -> Result<Plan, i32> {
        let Origin::TrashItem { key, idx, fingerprint, entry } = origin else {
            return Err(libc::EPERM);
        };
        let (space, to) = self.folder_of(newparent)?;
        if space != Space::Main {
            return Err(libc::EXDEV);
        }
        if self.child(newparent, OsStr::new(newname)).is_ok() {
            return Err(libc::EEXIST);
        }
        let is_folder = entry.is_none();
        let id = entry.as_ref().map(|(id, ..)| id.clone());
        let touches = vec![
            Touch::Untrashed { ino },
            Touch::Moved { ino, parent: newparent, name: newname.to_string() },
            Touch::At { parent: newparent, key: if is_folder { newname.to_string() } else { key.clone() }, id },
        ];
        let mut changes = vec![edit::restore(key, idx, fingerprint, to, newname.to_string(), is_folder)];
        if let Some((id, app, link)) = entry
            && name.to_str() != Some(newname)
        {
            changes.push(edit::rename_entry(Space::Main, id, link, title_from_name(newname, app.as_deref(), link)));
        }
        Ok((Space::Main, edit::all(changes), touches))
    }

    /// Renames of files that are only being written so far: done here,
    /// without the server. `None` if it isn't one. (If the drive has a file
    /// of the new name, the draft becomes its next version)
    fn rename_draft(&self, parent: u64, name: &OsStr, newparent: u64, newname: &OsStr, flags: u32) -> Option<Result<(), i32>> {
        let (name, newname) = (name.to_str()?, newname.to_str()?);
        let source = self.shared.drafts().find(parent, name)?;
        // The drive has a file there, of which this is the next version: the
        // usual rename, and the draft moves along
        let name_os = OsStr::new(name);
        let known = || matches!(self.child(parent, name_os), Ok((_, o, _)) if !matches!(o, Origin::TrashInfo));
        if known() {
            return None;
        }
        if flags & libc::RENAME_EXCHANGE != 0 {
            return Some(Err(libc::EINVAL));
        }
        if is_trash_dir(newname) {
            return Some(Err(libc::EPERM));
        }
        // Drive folders, and the trash folders: for the file manager's
        // records there, and files deleted before they were saved (those
        // stay in memory only, and can be restored until it's unmounted)
        let trash = self.trash_dir(newparent);
        if trash == Some(TrashDir::Expunged) {
            self.shared.drop_draft(source);
            return Some(Ok(()));
        }
        if trash.is_none()
            && let Err(e) = self.writable_folder_of(newparent)
        {
            return Some(Err(e));
        }
        let target = self.shared.drafts().find(newparent, newname);
        if target == Some(source) {
            return Some(Ok(()));
        }
        let there = self.child(newparent, OsStr::new(newname));
        if (target.is_some() || there.is_ok()) && flags & libc::RENAME_NOREPLACE != 0 {
            return Some(Err(libc::EEXIST));
        }
        match there {
            Ok((_, _, true)) => return Some(Err(libc::EISDIR)),
            Ok((_, Origin::Entry { app: None, link: false, .. } | Origin::TrashInfo, _)) | Err(_) => {}
            Ok(_) => return Some(Err(libc::EACCES)),
        }
        let upload = {
            let mut drafts = self.shared.drafts();
            // Added to the drive just now (see `daemon::accept`)
            if known() {
                return None;
            }
            if let Some(t) = target {
                let replaced = drafts.remove(t);
                self.shared.tidy_up(replaced.map(|d| d.leftovers).unwrap_or_default());
            }
            drafts.rename(source, newparent, newname);
            let d = drafts.get_mut(source)?;
            d.local = trash.is_some();
            d.mtime = SystemTime::now();
            d.due()
        };
        if upload {
            self.shared.saver.schedule(source, UPLOAD_AFTER_CLOSE);
        }
        Some(Ok(()))
    }

    /// The change a rename amounts to (`None`: nothing to do)
    fn plan_rename(
        &self,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
    ) -> Result<Option<Plan>, i32> {
        if flags & libc::RENAME_EXCHANGE != 0 {
            return Err(libc::EINVAL);
        }
        let newname = newname.to_str().ok_or(libc::EINVAL)?.to_string();
        if is_trash_dir(&newname) {
            return Err(libc::EPERM);
        }
        if newname.len() > MAX_NAME {
            return Err(libc::ENAMETOOLONG);
        }
        let (ino, origin, is_dir) = self.child(parent, name)?;
        self.writable_folder_of(parent)?;
        let (space, to) = self.writable_folder_of(newparent)?;
        // Nothing is rearranged inside the trash
        let in_trash = |s: &Space| matches!(s, Space::Trash { .. });
        let from_trash = match &origin {
            Origin::Folder { space: s, .. } | Origin::Entry { space: s, .. } => in_trash(s),
            Origin::TrashDir(_) | Origin::TrashItem { .. } | Origin::TrashInfo => true,
            Origin::SharedRoot { .. } => false,
        };
        if from_trash || in_trash(&space) {
            return Err(libc::EPERM);
        }
        let mut changes: Vec<Change> = Vec::new();
        let mut touches: Vec<Touch> = Vec::new();

        // Something already has the new name: replaced, as rename(2) does
        // (into the trash), if it's the same kind; an empty folder only
        if let Ok((old_ino, old, old_is_dir)) = self.child(newparent, OsStr::new(&newname)) {
            if old_ino == ino {
                return Ok(None);
            }
            if flags & libc::RENAME_NOREPLACE != 0 {
                return Err(libc::EEXIST);
            }
            match (is_dir, old_is_dir) {
                (true, false) => return Err(libc::ENOTDIR),
                (false, true) => return Err(libc::EISDIR),
                _ => {}
            }
            if old_is_dir && !self.is_empty(old_ino) {
                return Err(libc::ENOTEMPTY);
            }
            match &old {
                Origin::Folder { space: s, .. } | Origin::Entry { space: s, .. } if *s == space => {}
                _ => return Err(libc::EPERM),
            }
            let (_, change, t) = self.plan_remove(old_ino, old)?;
            changes.push(change);
            touches.extend(t);
        }
        touches.push(Touch::Gone { ino });
        touches.push(Touch::Moved { ino, parent: newparent, name: newname.clone() });

        match origin {
            Origin::TrashDir(_) | Origin::TrashItem { .. } | Origin::TrashInfo => return Err(libc::EPERM),
            Origin::Folder { space: s, path } => {
                if s != space {
                    return Err(libc::EXDEV);
                }
                // A folder can't go inside itself
                if to.starts_with(&path) {
                    return Err(libc::EINVAL);
                }
                let mut path = path.to_vec();
                let key = path.pop().ok_or(libc::EBUSY)?;
                touches.push(Touch::At { parent: newparent, key: newname.clone(), id: None });
                changes.push(edit::move_to(s, path, key, to, newname, true));
            }
            Origin::SharedRoot { parent: from, key, id } => {
                // Shared folders can be moved around the user's drive (not
                // into another shared folder); renaming them isn't supported
                if space != Space::Main {
                    return Err(libc::EXDEV);
                }
                if name.to_str() != Some(newname.as_str()) {
                    return Err(libc::EPERM);
                }
                touches.push(Touch::At { parent: newparent, key: key.clone(), id: Some(id) });
                changes.push(edit::move_to(Space::Main, from, key.clone(), to, key, false));
            }
            Origin::Entry { space: s, parent: from, key, id, app, link } => {
                if s != space {
                    return Err(libc::EXDEV);
                }
                touches.push(Touch::At { parent: newparent, key: key.clone(), id: Some(id.clone()) });
                if *from != to {
                    changes.push(edit::move_to(s.clone(), from.to_vec(), key.clone(), to, key, false));
                }
                if name.to_str() != Some(newname.as_str()) {
                    changes.push(edit::rename_entry(s, id, link, title_from_name(&newname, app.as_deref(), link)));
                }
            }
        }
        Ok(Some((space, edit::all(changes), touches)))
    }

    /// Nothing in the folder, nor about to be
    fn is_empty(&self, ino: u64) -> bool {
        self.tree().children(ino).is_none_or(|c| c.is_empty()) && self.shared.drafts().within(ino).next().is_none()
    }

    /// Attributes of something in the tree, with the size if that's known
    /// without asking the server; and how long they're good for
    fn attr_now(&self, ino: u64, node: &Node) -> (FileAttr, Duration, Size) {
        let size = match &node.kind {
            Kind::Dir(_) => Size::Exact(0),
            Kind::Text(t) => Size::Exact(t.len() as u64),
            Kind::Blob(b) => self.shared.blobs.size(b),
        };
        let (n, ttl) = match size {
            Size::Exact(n) => (n, TTL),
            Size::Estimate(n) => (n, NO_TTL),
            Size::Unknown => (0, NO_TTL),
        };
        (Self::attr(self.uid, self.gid, ino, node, n), ttl, size)
    }

    /// Answer with the attributes of `ino` and how long they're good for,
    /// fetching a file's size if needed
    fn with_attr(&self, ino: u64, done: impl FnOnce(Result<(FileAttr, Duration), i32>) + Send + 'static) {
        if let Some(a) = self.draft_attr_of(ino) {
            return done(Ok((a, TTL)));
        }
        let tree = self.tree();
        let Some(node) = tree.nodes.get(&ino) else {
            return done(Err(libc::ENOENT));
        };
        let (attr, ttl, size) = self.attr_now(ino, node);
        // Once a file is open, its size must be right
        let exact = self.open.contains_key(&ino);
        let Kind::Blob(b) = &node.kind else {
            return done(Ok((attr, ttl)));
        };
        if matches!(size, Size::Exact(_)) || (!exact && size != Size::Unknown) {
            return done(Ok((attr, ttl)));
        }
        let (shared, b) = (self.shared.clone(), b.clone());
        let work = async move {
            match exact {
                true => shared.blobs.info(&b).await.map(|i| Size::Exact(i.plain_size)),
                false => shared.blobs.listed_size(&b).await,
            }
        };
        self.spawn(work, Err(anyhow::anyhow!("timed out")), move |r| {
            let (size, ttl) = match r {
                Ok(Size::Exact(n)) => (n, TTL),
                Ok(Size::Estimate(n)) => (n, NO_TTL),
                Ok(Size::Unknown) => (attr.size, NO_TTL),
                Err(e) => {
                    log::warn!("cannot stat a file: {e:#}");
                    // Still show the file; reading it will report the error
                    (attr.size, TTL)
                }
            };
            done(Ok((FileAttr { size, blocks: size.div_ceil(512), ..attr }, ttl)))
        });
    }

    /// Everything in folder `ino`, as listed
    fn list(&self, ino: u64) -> Option<Listing> {
        let tree = self.tree();
        let children = tree.children(ino)?;
        let up = tree.nodes.get(&ino).map(|n| n.parent).unwrap_or(ROOT_INO);
        let mut out = Vec::with_capacity(children.len() + 2);
        out.push((ino, FileType::Directory, ".".into()));
        out.push((up, FileType::Directory, "..".into()));
        let drafts = self.shared.drafts();
        for (name, child) in children {
            let ft = match tree.nodes.get(child).map(|n| &n.kind) {
                Some(Kind::Dir(_)) => FileType::Directory,
                _ => FileType::RegularFile,
            };
            // (A draft of that name is what's shown)
            out.push((drafts.find(ino, name).unwrap_or(*child), ft, name.clone()));
        }
        for (dino, name) in drafts.within(ino) {
            if !children.contains_key(name) {
                out.push((dino, FileType::RegularFile, name.into()));
            }
        }
        Some(Arc::new(out))
    }

    /// The listing a program is going through; made when it starts
    fn listing(&mut self, ino: u64, fh: u64, offset: i64) -> Result<Listing, i32> {
        if offset <= 0 || !self.listings.contains_key(&fh) {
            let l = self.list(ino).ok_or(libc::ENOTDIR)?;
            self.listings.insert(fh, l);
        }
        self.listings.get(&fh).cloned().ok_or(libc::EBADF)
    }

    /// If a folder's files are being opened one after the other (a copy, or
    /// thumbnails being made), start getting the next ones
    fn open_ahead(&mut self, ino: u64) {
        let tree = self.tree();
        let Some(dir) = tree.nodes.get(&ino).map(|n| n.parent) else { return };
        let (last, last_dir) = std::mem::replace(&mut self.last_opened, (ino, dir));
        if last_dir != dir || last == ino || !self.shared.blobs.reading_whole_files() {
            return;
        }
        let Some(children) = tree.children(dir) else { return };
        let blob = |i: &u64| match tree.nodes.get(i).map(|n| &n.kind) {
            Some(Kind::Blob(b)) => Some((*i, b)),
            _ => None,
        };
        // Programs go by name, or by inode
        let by_name: Vec<_> = children.values().filter_map(blob).collect();
        let next = |files: &[(u64, &BlobRef)]| -> Option<Vec<BlobRef>> {
            let at = files.iter().position(|(i, _)| *i == ino)?;
            (at > 0 && files[at - 1].0 == last)
                .then(|| files[at + 1..].iter().take(crate::blob::max_downloads()).map(|(_, b)| (*b).clone()).collect())
        };
        let files = next(&by_name).or_else(|| {
            let mut by_inode = by_name;
            by_inode.sort_unstable_by_key(|(i, _)| *i);
            next(&by_inode)
        });
        for b in files.into_iter().flatten() {
            let blobs = self.shared.blobs.clone();
            self.shared.rt.spawn(async move {
                if let Err(e) = blobs.info(&b).await {
                    log::debug!("opening ahead: {e:#}");
                }
            });
        }
    }

    /// The file that thread `pid` copies to one called `name` here, if
    /// that's what it does
    fn original(&self, pid: u32, parent: u64, name: &str) -> Option<Original> {
        // (GNOME opens the file it's about to replace first)
        if crate::drafts::is_replacement_name(name) {
            let (ino, dir) = self.last_opened;
            let tree = self.tree();
            let (_, name) = tree.place_of(ino).filter(|_| dir == parent)?;
            return Original::find(pid, &name);
        }
        Original::find(pid, name)
    }

    /// Whether the drive can take a copy of `o`. (Better said now than
    /// after copying for an hour)
    fn fits(&self, o: &Original, name: &str) -> Result<(), i32> {
        if o.name != name {
            return Ok(());
        }
        if o.size > self.shared.max_file {
            self.tell_too_large(name);
            return Err(libc::EFBIG);
        }
        let free = self.shared.storage().map(|(used, limit)| limit.saturating_sub(used));
        match free.is_some_and(|f| o.size >= f) {
            true => Err(libc::ENOSPC),
            false => Ok(()),
        }
    }

    /// The server doesn't take files this large
    fn tell_too_large(&self, name: &str) {
        let max = crate::daemon::size_text(self.shared.max_file);
        let (what, why) = (
            format!("{name} is too large for your CryptDrive"),
            format!("The server takes files of up to {max}. Whoever runs it can raise that (maxUploadSize)."),
        );
        log::warn!("a file is too large for the server");
        self.shared.rt.spawn(async move { crate::daemon::notify(&what, &why).await });
    }

    /// Go on once the uploads have caught up (see `saver::pace`)
    fn when_paced(&self, ino: u64, done: impl FnOnce(bool) + Send + 'static) {
        let hold = self.shared.drafts().hold(ino, false);
        if hold == crate::drafts::Hold::No {
            return done(true);
        }
        let shared = self.shared.clone();
        self.shared.rt.spawn(async move { done(crate::saver::pace(&shared, ino).await) });
    }

    /// Make a file longer or shorter, whether it's a draft or stored
    fn resize(&self, ino: u64, size: u64, reply: ReplyAttr) {
        let shared = self.shared.clone();
        let (uid, gid) = (self.uid, self.gid);
        self.shared.rt.spawn(async move {
            if let Err(e) = shared.resize(ino, size).await {
                return reply.error(e);
            }
            let attr = shared.drafts().get(ino).map(|d| (Self::attr_of(uid, gid, ino, d), d.in_use(), d.dirty));
            let Some((attr, in_use, dirty)) = attr else { return reply.error(libc::ENOENT) };
            match (in_use, dirty) {
                (true, _) => shared.changed(ino),
                (false, true) => shared.saver.schedule(ino, UPLOAD_AFTER_CLOSE),
                // (It was that long already)
                (false, false) => shared.drop_draft(ino),
            }
            reply.attr(&TTL, &attr);
        });
    }

    /// A draft was changed and closed: to be saved
    fn closed(&self, ino: u64) {
        self.shared.saver.schedule(ino, UPLOAD_AFTER_CLOSE);
    }
}

impl Filesystem for CryptFs {
    fn init(&mut self, _req: &Request<'_>, config: &mut KernelConfig) -> Result<(), libc::c_int> {
        // Attributes come with listings (so `ls -l` isn't a request per
        // file), and cached contents go when a file's date or size changes
        for c in [consts::FUSE_DO_READDIRPLUS, consts::FUSE_AUTO_INVAL_DATA, consts::FUSE_PARALLEL_DIROPS] {
            if config.add_capabilities(c).is_err() {
                log::debug!("the kernel doesn't offer FUSE capability {c:#x}");
            }
        }
        Ok(())
    }

    fn lookup(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        if self.ours(req) {
            match name.to_str().and_then(|n| self.shared.announcer.lookup(parent, n)) {
                Some(Some((ino, dir))) => return reply.entry(&TTL, &self.gone_attr(ino, dir), 0),
                Some(None) => return reply.error(libc::ENOENT),
                None => {}
            }
        }
        let Some(name) = name.to_str() else {
            return reply.error(libc::ENOENT);
        };
        let draft = {
            let drafts = self.shared.drafts();
            let ino = drafts.find(parent, name);
            ino.and_then(|i| drafts.get(i).map(|d| self.draft_attr(i, d)))
        };
        if let Some(a) = draft {
            return reply.entry(&TTL, &a, 0);
        }
        let child = {
            let tree = self.tree();
            match tree.children(parent) {
                Some(c) => c.get(name).copied(),
                None if tree.nodes.contains_key(&parent) => return reply.error(libc::ENOTDIR),
                None => None,
            }
        };
        let Some(ino) = child else {
            return reply.error(libc::ENOENT);
        };
        self.with_attr(ino, move |r| match r {
            Ok((a, ttl)) => reply.entry(&ttl, &a, 0),
            Err(e) => reply.error(e),
        });
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        self.with_attr(ino, move |r| match r {
            Ok((a, ttl)) => reply.attr(&ttl, &a),
            Err(e) => reply.error(e),
        });
    }

    fn open(&mut self, req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let write = flags & libc::O_ACCMODE != libc::O_RDONLY;
        // "Disable thumbnail caching" (before anything is downloaded for it)
        if !write && crate::thumbs::turned_away(req.pid()) {
            log::debug!("turned away a program that makes thumbnails");
            return reply.error(libc::EACCES);
        }
        let trunc = flags & libc::O_TRUNC != 0;
        // Already being written
        {
            let mut drafts = self.shared.drafts();
            if let Some(d) = drafts.get_mut(ino) {
                d.opened(write);
                if write && trunc && d.len() > 0 {
                    let leftovers = drafts.clear(ino);
                    drop(drafts);
                    self.shared.tidy_up(leftovers);
                    self.shared.saver.wrote();
                }
                return reply.opened(if write { WRITING } else { WATCHING }, 0);
            }
        }
        let tree = self.tree();
        let blob = match tree.nodes.get(&ino).map(|n| &n.kind) {
            Some(Kind::Dir(_)) => return reply.error(libc::EISDIR),
            None => return reply.error(libc::ENOENT),
            Some(Kind::Text(_)) if write => return reply.error(libc::EACCES),
            Some(Kind::Text(_)) => None,
            Some(Kind::Blob(b)) => Some(b.clone()),
        };
        drop(tree);
        if !write {
            let fh = self.handle();
            self.reading.insert(fh, Reading { ino, deep: false });
            *self.open.entry(ino).or_default() += 1;
            let mut flags = 0;
            if let Some(b) = blob {
                // Stored files never change: what the kernel has is good as
                // long as this is the same one
                if self.cached.insert(ino, b.url.clone()).is_some_and(|before| before == b.url) {
                    flags = consts::FOPEN_KEEP_CACHE;
                }
                if !matches!(self.shared.blobs.size(&b), Size::Exact(_)) {
                    // The exact size (and the start of the file) will be
                    // needed right away
                    let blobs = self.shared.blobs.clone();
                    self.shared.rt.spawn(async move {
                        if let Err(e) = blobs.info(&b).await {
                            log::debug!("opening a file: {e:#}");
                        }
                    });
                }
                self.open_ahead(ino);
            }
            return reply.opened(fh, flags);
        }
        let parent = match self.tree().place_of(ino) {
            Some((parent, _)) => parent,
            None => return reply.error(libc::ENOENT),
        };
        if let Err(e) = self.writable_folder_of(parent) {
            return reply.error(e);
        }
        let Some(blob) = blob else { return reply.error(libc::EACCES) };
        if trunc {
            return match Self::start_replacement(&self.shared, ino, None, 1) {
                Ok(()) => reply.opened(WRITING, 0),
                Err(e) => reply.error(e),
            };
        }
        // Changing an existing file: what's needed of it is read when it is
        let shared = self.shared.clone();
        let max = self.shared.max_file;
        let work = async move {
            let info = shared.blobs.info(&blob).await?;
            match info.plain_size > max {
                true => Err(anyhow::Error::from(Errno(libc::EFBIG))),
                false => Ok((blob, info.plain_size)),
            }
        };
        let shared = self.shared.clone();
        self.spawn(work, Err(anyhow::anyhow!("timed out")), move |r| {
            let stored = match r {
                Ok(stored) => stored,
                Err(e) => {
                    log::warn!("couldn't open a file for changing: {e:#}");
                    return reply.error(errno_of(&e));
                }
            };
            // Another program may have been quicker
            if let Some(d) = shared.drafts().get_mut(ino) {
                d.opened(true);
                return reply.opened(WRITING, 0);
            }
            match Self::start_replacement(&shared, ino, Some(stored), 1) {
                Ok(()) => reply.opened(WRITING, 0),
                Err(e) => reply.error(e),
            }
        });
    }

    fn create(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, _mode: u32, _umask: u32, flags: i32, reply: ReplyCreate) {
        let Some(name) = name.to_str().map(str::to_string) else {
            return reply.error(libc::EINVAL);
        };
        if name.len() > MAX_NAME {
            return reply.error(libc::ENAMETOOLONG);
        }
        if is_trash_dir(&name) {
            return reply.error(libc::EPERM);
        }
        // The file manager's records of what's in the trash: kept in memory
        // (the drive shows its own records for everything in the trash)
        let local = match self.trash_dir(parent) {
            Some(TrashDir::Info | TrashDir::Root) => true,
            Some(TrashDir::Files | TrashDir::Expunged) => return reply.error(libc::EPERM),
            None => match self.writable_folder_of(parent) {
                Ok((Space::Trash { .. }, _)) => return reply.error(libc::EPERM),
                Ok(_) => false,
                Err(e) => return reply.error(e),
            },
        };
        let excl = flags & libc::O_EXCL != 0;
        let write = flags & libc::O_ACCMODE != libc::O_RDONLY;
        let existing = self.shared.drafts().find(parent, &name);
        let original = self.original(req.pid(), parent, &name).filter(|_| !local);
        if let Some(o) = &original
            && let Err(e) = self.fits(o, &name)
        {
            return reply.error(e);
        }
        let ino = if let Some(ino) = existing {
            if excl {
                return reply.error(libc::EEXIST);
            }
            let leftovers = self.shared.drafts().clear(ino);
            self.shared.tidy_up(leftovers);
            self.shared.saver.wrote();
            let mut drafts = self.shared.drafts();
            let Some(d) = drafts.get_mut(ino) else { return reply.error(libc::ENOENT) };
            d.opened(write);
            ino
        } else {
            match self.child(parent, OsStr::new(&name)) {
                Ok((_, _, true)) => return reply.error(libc::EISDIR),
                Ok(_) if excl => return reply.error(libc::EEXIST),
                Ok((ino, Origin::Entry { app: None, link: false, .. }, false)) => {
                    if let Err(e) = Self::start_replacement(&self.shared, ino, None, 0) {
                        return reply.error(e);
                    }
                    if let Some(d) = self.shared.drafts().get_mut(ino) {
                        d.opened(write);
                    }
                    ino
                }
                // Not a generated record of the same name (the file manager's
                // own takes its place)
                Ok((_, o, _)) if !matches!(o, Origin::TrashInfo) => return reply.error(libc::EACCES),
                Ok(_) | Err(_) => {
                    let mut d = Draft::new(parent, name, Vec::new());
                    d.opened(write);
                    d.local = local;
                    d.touch();
                    self.shared.drafts().insert(None, d)
                }
            }
        };
        if let Some(d) = self.shared.drafts().get_mut(ino) {
            d.original = original.map(Arc::new);
        }
        let Some(a) = self.draft_attr_of(ino) else { return reply.error(libc::EIO) };
        // (Files being copied before it come first)
        let shared = self.shared.clone();
        self.when_paced(ino, move |_| match shared.drafts().get(ino) {
            Some(_) => reply.created(&TTL, &a, 0, if write { WRITING } else { WATCHING }, 0),
            None => reply.error(libc::EIO),
        });
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        let offset = offset.max(0) as u64;
        let end = offset + data.len() as u64;
        let ready = {
            let mut drafts = self.shared.drafts();
            let Some(d) = drafts.get_mut(ino) else {
                return reply.error(libc::EBADF);
            };
            if d.broken {
                return reply.error(libc::EIO);
            }
            if end > self.shared.max_file {
                // Half a file is never uploaded
                d.broken = true;
                self.tell_too_large(d.shown_name());
                return reply.error(libc::EFBIG);
            }
            let ready = matches!(drafts.need(ino, offset, end), Need::Nothing);
            if ready {
                drafts.write(ino, offset, data);
            }
            ready
        };
        let written = data.len() as u32;
        if !ready {
            // Something that isn't in memory is changed
            let (shared, data) = (self.shared.clone(), data.to_vec());
            self.shared.rt.spawn(async move {
                match shared.change_draft(ino, offset, end, |d| d.write(ino, offset, &data)).await {
                    Ok(true) => {
                        shared.changed(ino);
                        reply.written(written);
                    }
                    Ok(false) => reply.error(libc::EBADF),
                    Err(e) => reply.error(e),
                }
            });
            return;
        }
        self.shared.changed(ino);
        // Written, but answered only once the upload has caught up: copying
        // goes on at the speed files are uploaded
        let shared = self.shared.clone();
        self.when_paced(ino, move |room| {
            if room {
                return reply.written(written);
            }
            reply.error(libc::ENOSPC);
            let (name, before) = {
                let mut drafts = shared.drafts();
                let Some(d) = drafts.get_mut(ino) else { return };
                d.broken = true;
                (d.shown_name().to_string(), drafts.uploading_name())
            };
            let what = format!("{name} couldn't be copied to your CryptDrive");
            let why = match before {
                Some(b) => format!("It's too large to keep in memory until {b} is uploaded: CryptPad takes one file at a time. Try again after that."),
                None => "There's no memory left to keep it in until it's uploaded.".to_string(),
            };
            log::warn!("no memory left for a file waiting to be uploaded");
            shared.rt.spawn(async move { crate::daemon::notify(&what, &why).await });
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        // (When announcing a remote change, the answer is the details as
        // they are)
        if let Some(size) = size.filter(|_| !self.ours(req)) {
            if size > self.shared.max_file {
                return reply.error(libc::EFBIG);
            }
            let draft = self.shared.drafts().get(ino).map(|d| (d.open, d.len()));
            if let Some((_, len)) = draft {
                if size == len {
                } else if size == 0 {
                    let leftovers = self.shared.drafts().clear(ino);
                    self.shared.tidy_up(leftovers);
                    self.shared.changed(ino);
                } else {
                    return self.resize(ino, size, reply);
                }
            } else {
                // Emptying a file (`O_TRUNC`, `truncate -s 0`): a new, empty
                // version
                let parent = match self.tree().nodes.get(&ino) {
                    Some(Node { kind: Kind::Blob(_), parent, .. }) => *parent,
                    _ => return reply.error(libc::EACCES),
                };
                if let Err(e) = self.writable_folder_of(parent) {
                    return reply.error(e);
                }
                if size != 0 {
                    return self.resize(ino, size, reply);
                }
                if let Err(e) = Self::start_replacement(&self.shared, ino, None, 0) {
                    return reply.error(e);
                }
            }
            if draft.is_none_or(|(open, _)| open == 0) {
                self.closed(ino);
            }
        }
        // Permissions and times can't be stored; they're accepted as is
        self.with_attr(ino, move |r| match r {
            Ok((a, ttl)) => reply.attr(&ttl, &a),
            Err(e) => reply.error(e),
        });
    }

    /// Closing a file (or one of several handles to it): the program hears
    /// when what it has written is on the server, so that a copy is over
    /// when the file manager says so
    fn flush(&mut self, _req: &Request<'_>, ino: u64, fh: u64, _lock_owner: u64, reply: ReplyEmpty) {
        let waits = |d: &Draft| d.unsaved() && (d.uploading() || d.all_written());
        if fh != WRITING || !self.shared.drafts().get(ino).is_some_and(waits) {
            return reply.ok();
        }
        let shared = self.shared.clone();
        self.shared.rt.spawn(async move {
            match crate::saver::closing(&shared, ino).await {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        });
    }

    /// Reserving space: the file gets that long, with nothing in it yet
    fn fallocate(&mut self, _req: &Request<'_>, ino: u64, _fh: u64, offset: i64, length: i64, mode: i32, reply: ReplyEmpty) {
        let size = offset.max(0) as u64 + length.max(0) as u64;
        let Some(len) = self.shared.drafts().get(ino).map(|d| d.len()) else { return reply.error(libc::EBADF) };
        match mode {
            _ if size > self.shared.max_file => return reply.error(libc::EFBIG),
            0 if size > len => {
                let shared = self.shared.clone();
                self.shared.rt.spawn(async move {
                    match shared.change_draft(ino, len, len, |d| d.resize(ino, size)).await {
                        Ok(_) => {
                            shared.changed(ino);
                            reply.ok()
                        }
                        Err(e) => reply.error(e),
                    }
                });
                return;
            }
            0 | libc::FALLOC_FL_KEEP_SIZE => {}
            _ => return reply.error(libc::EOPNOTSUPP),
        }
        reply.ok();
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        // (Opened before the file was written, perhaps: then it isn't one of
        // the draft's)
        if let Some(r) = self.reading.remove(&fh) {
            if let Some(n) = self.open.get_mut(&r.ino) {
                *n -= 1;
                if *n == 0 {
                    self.open.remove(&r.ino);
                }
            }
            if !r.deep {
                self.shared.blobs.only_peeked();
            }
            return reply.ok();
        }
        let mut upload = false;
        {
            let mut drafts = self.shared.drafts();
            let drop_it = match drafts.get_mut(ino) {
                Some(d) => {
                    d.closed(flags & libc::O_ACCMODE != libc::O_RDONLY);
                    upload = d.open == 0 && d.due();
                    // Nothing to keep: opened for changing but not changed,
                    // or the rest couldn't be written
                    !d.in_use() && (!d.dirty || d.broken)
                }
                None => false,
            };
            drop(drafts);
            if drop_it {
                self.shared.drop_draft(ino);
            }
            // (It may be uploading already: then that's all there is)
            self.shared.saver.wrote();
        }
        if upload {
            self.closed(ino);
        }
        reply.ok();
    }

    /// Save now (and report whether that worked)
    fn fsync(&mut self, _req: &Request<'_>, ino: u64, _fh: u64, _datasync: bool, reply: ReplyEmpty) {
        // Not all of a large file yet: finishing the upload now would mean
        // starting again after it. What's there is sent
        let partly = |d: &Draft| d.open > 0 && d.uploading() && !d.all_written();
        if self.shared.drafts().get(ino).is_some_and(partly) {
            let shared = self.shared.clone();
            self.shared.rt.spawn(async move {
                match crate::saver::closing(&shared, ino).await {
                    Ok(()) => reply.ok(),
                    Err(e) => reply.error(e),
                }
            });
            return;
        }
        self.saved(ino, move |r| match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        });
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock: Option<u64>,
        reply: ReplyData,
    ) {
        let offset = offset.max(0) as u64;
        let part = |data: &[u8], reply: ReplyData| {
            let start = (offset as usize).min(data.len());
            let end = (start + size as usize).min(data.len());
            reply.data(&data[start..end]);
        };
        let draft = self.shared.drafts().get(ino).map(|d| d.contents().read(offset, size as usize));
        match draft {
            Some(Some(data)) => return reply.data(&data),
            // (Not all of it is in memory)
            Some(None) => {
                let shared = self.shared.clone();
                let work = async move { shared.read_draft(ino, offset, size).await };
                return self.spawn(work, Err(libc::EIO), move |r| match r {
                    Ok(d) => reply.data(&d),
                    Err(e) => reply.error(e),
                });
            }
            None => {}
        }
        if let Some(r) = self.reading.get_mut(&fh) {
            r.deep |= offset > 0 || size > 16 * 1024;
        }
        let tree = self.tree();
        match tree.nodes.get(&ino).map(|n| &n.kind) {
            Some(Kind::Text(t)) => part(t, reply),
            Some(Kind::Blob(b)) => {
                let b = b.clone();
                let shared = self.shared.clone();
                let work = async move { shared.blobs.read(&b, offset, size).await };
                self.spawn(work, Err(anyhow::anyhow!("timed out")), move |r| match r {
                    Ok(d) => reply.data(&d),
                    Err(e) => {
                        log::warn!("read failed: {e:#}");
                        reply.error(libc::EIO)
                    }
                });
            }
            Some(Kind::Dir(_)) => reply.error(libc::EISDIR),
            None => reply.error(libc::ENOENT),
        }
    }

    fn opendir(&mut self, _req: &Request<'_>, _ino: u64, _flags: i32, reply: ReplyOpen) {
        let fh = self.handle();
        reply.opened(fh, 0);
    }

    fn releasedir(&mut self, _req: &Request<'_>, _ino: u64, fh: u64, _flags: i32, reply: ReplyEmpty) {
        self.listings.remove(&fh);
        reply.ok();
    }

    fn readdir(&mut self, _req: &Request<'_>, ino: u64, fh: u64, offset: i64, mut reply: ReplyDirectory) {
        let listing = match self.listing(ino, fh, offset) {
            Ok(l) => l,
            Err(e) => return reply.error(e),
        };
        for (i, (ino, ft, name)) in listing.iter().enumerate().skip(offset.max(0) as usize) {
            if reply.add(*ino, (i + 1) as i64, *ft, &**name) {
                break;
            }
        }
        reply.ok();
    }

    fn readdirplus(&mut self, _req: &Request<'_>, ino: u64, fh: u64, offset: i64, mut reply: ReplyDirectoryPlus) {
        let listing = match self.listing(ino, fh, offset) {
            Ok(l) => l,
            Err(e) => return reply.error(e),
        };
        let tree = self.tree();
        let drafts = self.shared.drafts();
        for (i, (ino, ft, name)) in listing.iter().enumerate().skip(offset.max(0) as usize) {
            let (attr, ttl) = match (drafts.get(*ino), tree.nodes.get(ino)) {
                (Some(d), _) => (self.draft_attr(*ino, d), TTL),
                // (Sizes that aren't known yet are waited for only if
                // somebody asks for them)
                (None, Some(node)) => {
                    let (a, ttl, _) = self.attr_now(*ino, node);
                    (a, ttl)
                }
                // Gone since: the kernel finds out when it's looked up
                (None, None) => {
                    let mut a = self.gone_attr(*ino, *ft == FileType::Directory);
                    a.ino = *ino;
                    (a, NO_TTL)
                }
            };
            if reply.add(*ino, (i + 1) as i64, &**name, &ttl, &attr, 0) {
                break;
            }
        }
        reply.ok();
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        let files = self.tree().nodes.len() as u64;
        // What's left of the account's storage, so programs say so before
        // copying too much; plenty if the server didn't tell
        let (used, limit) = self.shared.storage().unwrap_or((0, 1 << 40));
        let used = used + self.shared.drafts().unsaved().total;
        let blocks = |bytes: u64| bytes / BLKSIZE as u64;
        let free = blocks(limit.saturating_sub(used));
        reply.statfs(blocks(limit), free, free, files, u32::MAX as u64, BLKSIZE, MAX_NAME as u32, BLKSIZE);
    }

    fn access(&mut self, _req: &Request<'_>, ino: u64, mask: i32, reply: ReplyEmpty) {
        if self.shared.drafts().get(ino).is_some() {
            return reply.ok();
        }
        let tree = self.tree();
        let Some(node) = tree.nodes.get(&ino) else {
            return reply.error(libc::ENOENT);
        };
        // Documents' launchers can't be changed as files
        if mask & libc::W_OK != 0 && matches!(node.kind, Kind::Text(_)) {
            return reply.error(libc::EACCES);
        }
        reply.ok()
    }

    /// Only for announcing a file that appeared remotely; files are made
    /// with `create`
    fn mknod(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, _mode: u32, _umask: u32, _rdev: u32, reply: ReplyEntry) {
        if self.ours(req) {
            return self.announce_new(parent, name, reply);
        }
        reply.error(libc::EPERM)
    }

    fn mkdir(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, _mode: u32, _umask: u32, reply: ReplyEntry) {
        if self.ours(req) {
            return self.announce_new(parent, name, reply);
        }
        let Some(name) = name.to_str().map(str::to_string) else {
            return reply.error(libc::EINVAL);
        };
        if name.len() > MAX_NAME {
            return reply.error(libc::ENAMETOOLONG);
        }
        if self.child(parent, OsStr::new(&name)).is_ok() || self.shared.drafts().find(parent, &name).is_some() {
            return reply.error(libc::EEXIST);
        }
        if is_trash_dir(&name) || self.trash_dir(parent).is_some() {
            return reply.error(libc::EPERM);
        }
        let (space, path) = match self.writable_folder_of(parent) {
            Ok((Space::Trash { .. }, _)) => return reply.error(libc::EPERM),
            // (JSON readers, in browsers too, only follow so far)
            Ok((_, path)) if path.len() >= DEEPEST => return reply.error(libc::ENAMETOOLONG),
            Ok(f) => f,
            Err(e) => return reply.error(e),
        };
        let shared = self.shared.clone();
        let (uid, gid) = (self.uid, self.gid);
        let change = edit::mkdir(space.clone(), path, name.clone());
        let touches = vec![Touch::At { parent, key: name.clone(), id: None }];
        self.edit((space, change, touches), move |r| {
            if let Err(e) = r {
                return reply.error(e);
            }
            // The tree has it by now
            let tree = shared.tree();
            let ino = tree.children(parent).and_then(|c| {
                c.get(name.as_str()).copied().or_else(|| {
                    c.values().copied().find(|i| {
                        matches!(tree.origins.get(i), Some(Origin::Folder { path, .. }) if path.last() == Some(&name))
                    })
                })
            });
            match ino.and_then(|i| tree.nodes.get(&i).map(|n| (i, n))) {
                Some((i, n)) => reply.entry(&TTL, &Self::attr(uid, gid, i, n, 0), 0),
                None => reply.error(libc::EIO),
            }
        });
    }

    fn rmdir(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if self.ours(req) {
            return self.announce_gone(parent, name, reply);
        }
        let (ino, origin, is_dir) = match self.child(parent, name) {
            Ok(c) => c,
            Err(e) => return reply.error(e),
        };
        if !is_dir {
            return reply.error(libc::ENOTDIR);
        }
        if !self.is_empty(ino) {
            return reply.error(libc::ENOTEMPTY);
        }
        // A deleted folder, deleted for good (emptying the trash)
        if let Origin::TrashItem { key, idx, fingerprint, entry: None } = origin {
            return self.purge(ino, (key, idx, fingerprint), move |r| match r {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            });
        }
        if let Err(e) = self.writable_folder_of(parent) {
            return reply.error(e);
        }
        match self.plan_remove(ino, origin) {
            Ok(plan) => self.edit(plan, move |r| match r {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if self.ours(req) {
            return self.announce_gone(parent, name, reply);
        }
        // A file being written: forget that (and, if the drive has a file of
        // that name already, delete that too, below)
        let draft = name.to_str().and_then(|n| self.shared.drafts().find(parent, n));
        let aside = draft.and_then(|ino| Some((ino, self.shared.drafts().remove(ino)?)));
        self.shared.saver.wrote();
        self.shared.saver.made_room();
        let shared = self.shared.clone();
        // It's only gone if the drive's file is, too
        let settle = move |ok: bool| match aside {
            Some((_, d)) if ok => shared.tidy_up(d.leftovers),
            Some((ino, d)) => shared.put_back(ino, d),
            None => {}
        };
        let (ino, origin) = match self.child(parent, name) {
            Ok((_, _, true)) => return reply.error(libc::EISDIR),
            Ok((ino, origin, _)) => (ino, origin),
            Err(_) if draft.is_some() => {
                settle(true);
                return reply.ok();
            }
            Err(e) => return reply.error(e),
        };
        match origin {
            // The file manager forgetting its record of something it
            // restored or deleted for good: these are generated, nothing to do
            Origin::TrashInfo => return reply.ok(),
            // Deleted for good (emptying the trash)
            Origin::TrashItem { key, idx, fingerprint, entry: Some(_) } => {
                return self.purge(ino, (key, idx, fingerprint), move |r| match r {
                    Ok(()) => reply.ok(),
                    Err(e) => reply.error(e),
                });
            }
            _ => {}
        }
        let plan = self.writable_folder_of(parent).and_then(|_| self.plan_remove(ino, origin));
        match plan {
            Ok(plan) => self.edit(plan, move |r| {
                settle(r.is_ok());
                match r {
                    Ok(()) => reply.ok(),
                    Err(e) => reply.error(e),
                }
            }),
            Err(e) => {
                settle(false);
                reply.error(e)
            }
        }
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        let Some(new) = newname.to_str().map(str::to_string) else {
            return reply.error(libc::EINVAL);
        };
        let done = move |r: Result<(), i32>| match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        };
        if new.len() > MAX_NAME {
            return done(Err(libc::ENAMETOOLONG));
        }
        if let Some(r) = self.rename_draft(parent, name, newparent, newname, flags) {
            return done(r);
        }
        let draft = name.to_str().and_then(|n| self.shared.drafts().find(parent, n));
        let to = self.trash_dir(newparent);
        // Into the file manager's trash: CryptPad's trash
        if to == Some(TrashDir::Files) {
            return match draft {
                None => self.move_to_trash(parent, name, newparent, new, done),
                // The newest version goes to the trash, so that's saved first
                Some(ino) => {
                    let (shared, name) = (self.shared.clone(), name.to_os_string());
                    self.saved(ino, move |r| {
                        if let Err(e @ (libc::ENETDOWN | libc::ETIMEDOUT)) = r {
                            return done(Err(e));
                        }
                        // (If it couldn't be saved, the version before it goes)
                        shared.drafts().remove(ino);
                        CryptFs::new(shared).move_to_trash(parent, &name, newparent, new, done)
                    })
                }
            };
        }
        match self.child(parent, name) {
            // GNOME's trash service deleting for good: moved to `expunged`
            Ok((ino, Origin::TrashItem { key, idx, fingerprint, .. }, _)) if to == Some(TrashDir::Expunged) => {
                return self.purge(ino, (key, idx, fingerprint), done);
            }
            // Out of the trash: restored
            Ok((ino, origin @ Origin::TrashItem { .. }, _)) => {
                return match self.plan_restore(ino, origin, name, newparent, &new) {
                    Ok(plan) => self.edit(plan, done),
                    Err(e) => done(Err(e)),
                };
            }
            _ => {}
        }
        // Over a file that's being written: that one goes
        let target = self.shared.drafts().find(newparent, &new).filter(|t| Some(*t) != draft);
        if target.is_some() && flags & libc::RENAME_NOREPLACE != 0 {
            return done(Err(libc::EEXIST));
        }
        match self.plan_rename(parent, name, newparent, newname, flags) {
            Ok(None) => done(Ok(())),
            Ok(Some(plan)) => {
                let aside = {
                    let mut drafts = self.shared.drafts();
                    let aside = target.and_then(|t| Some((t, drafts.remove(t)?)));
                    if let Some(d) = draft {
                        drafts.rename(d, newparent, &new);
                    }
                    aside
                };
                let (shared, old) = (self.shared.clone(), name.to_string_lossy().into_owned());
                self.edit(plan, move |r| {
                    match (r, aside) {
                        (Ok(()), Some((_, d))) => shared.tidy_up(d.leftovers),
                        (Ok(()), None) => {}
                        // It stays as it was (eg the connection is down)
                        (Err(_), aside) => {
                            if let Some(d) = draft {
                                shared.drafts().rename(d, parent, &old);
                            }
                            if let Some((t, d)) = aside {
                                shared.put_back(t, d);
                            }
                        }
                    }
                    done(r)
                })
            }
            Err(e) => done(Err(e)),
        }
    }
}

/// A helper process that unmounts the drive if this process dies without
/// doing so (crash, kill), so no dead mount is left behind. Its stdin is a
/// pipe from this process: a clean shutdown writes "done" before closing
/// it; if it closes without that, this process died
///
/// (fusermount's own `auto_unmount` would need `user_allow_other` in
/// /etc/fuse.conf.) Started before mounting, so it never holds the FUSE
/// connection open itself
pub struct MountWatcher(Option<std::process::Child>);

const WATCHER_DONE: &[u8] = b"done";
/// How long the helper waits for its dead parent to finish exiting
const PARENT_EXIT_WAIT: Duration = Duration::from_secs(10);

impl MountWatcher {
    pub fn start(mountpoint: &Path) -> Self {
        match crate::own_file() {
            Ok(exe) => Self::start_with(&exe, mountpoint),
            Err(e) => {
                log::warn!("couldn't start the unmount helper: {e}");
                Self(None)
            }
        }
    }

    fn start_with(exe: &Path, mountpoint: &Path) -> Self {
        let child = {
            std::process::Command::new(exe)
                .arg("--watch-mount")
                .arg(mountpoint)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
        };
        match child {
            Ok(c) => Self(Some(c)),
            Err(e) => {
                log::warn!("couldn't start the unmount helper: {e}");
                Self(None)
            }
        }
    }
}

impl Drop for MountWatcher {
    /// Called after the session has unmounted: the helper finds the mount
    /// gone (or dead, and cleans it up) and exits
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            if let Some(mut stdin) = c.stdin.take() {
                use std::io::Write;
                let _ = stdin.write_all(WATCHER_DONE);
            }
            // It stays a little longer, to clear up after other programs
            std::thread::spawn(move || c.wait());
        }
    }
}

/// Whether `path` is a FUSE mount whose process has gone away
pub fn is_dead_mount(path: &Path) -> bool {
    std::fs::metadata(path).is_err_and(|e| e.raw_os_error() == Some(libc::ENOTCONN))
}

/// Source of our mounts in the mount table
const FS_NAME: &str = "cryptpad";

/// The kind of file system our mounts say they are. GNOME (GLib's
/// `is_remote_fs_type`) and KDE (`KMountPoint::probablySlow`) know network
/// disks by a fixed list of kinds; of the FUSE ones, that's just sshfs
fn subtype(mount_as: MountAs) -> &'static str {
    match mount_as {
        MountAs::Local => "cryptpad",
        MountAs::Network => "sshfs",
    }
}

/// Whether one of our drives is mounted at `path` (live or dead), read from
/// the mount table so the drive itself is never touched
pub fn is_cryptpad_mount(path: &Path) -> bool {
    let Ok(table) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    table.lines().any(|line| {
        let Some((left, right)) = line.split_once(" - ") else {
            return false;
        };
        let mut right = right.split(' ');
        let (fs_type, source) = (right.next(), right.next());
        let ours = source == Some(FS_NAME) && fs_type.is_some_and(|t| t.starts_with("fuse."));
        let mount_point = left.split(' ').nth(4).map(unescape_mountinfo);
        ours && mount_point.is_some_and(|m| Path::new(&m) == path)
    })
}

/// Mount points in /proc/self/mountinfo have spaces, tabs, newlines and
/// backslashes written as octal escapes, eg `\040`
fn unescape_mountinfo(s: &str) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = b.get(i + 1..i + 4).filter(|d| d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match (b[i], octal) {
            (b'\\', Some(d)) => {
                out.push((d[0] - b'0') * 64 + (d[1] - b'0') * 8 + (d[2] - b'0'));
                i += 4;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    std::ffi::OsString::from_vec(out)
}

/// Lazily unmount a dead mount (`fusermount3 -u -z`)
pub fn unmount_dead(path: &Path) {
    for bin in ["fusermount3", "fusermount"] {
        let ok = std::process::Command::new(bin)
            .args(["-u", "-z"])
            .arg(path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            log::info!("cleaned up the mount at {}", path.display());
            return;
        }
    }
}

/// `--watch-mount PATH`: the helper's side; see `MountWatcher`
pub fn watch_mount(path: &Path) -> anyhow::Result<()> {
    // Outlive the service when the session is ending, to clean up after it
    // SAFETY: setting signal dispositions to "ignore" before anything else runs
    unsafe {
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(sig, libc::SIG_IGN);
        }
    }
    // SAFETY: plain syscall with no arguments
    let parent = unsafe { libc::getppid() };
    let mut said = Vec::new();
    let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut said);
    if said == WATCHER_DONE {
        crate::traces::clear_after_unmount(path);
        return Ok(());
    }
    // The parent died. Its pipe can close a moment before the kernel drops
    // its FUSE connection, so wait until it has fully exited (this process
    // is then given a new parent) before checking the mount
    let deadline = std::time::Instant::now() + PARENT_EXIT_WAIT;
    // SAFETY: plain syscall with no arguments
    while unsafe { libc::getppid() } == parent && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if is_dead_mount(path) {
        unmount_dead(path);
        crate::media::lock(path);
    }
    crate::traces::clear_after_unmount(path);
    Ok(())
}

pub fn mount(shared: Arc<Shared>, mountpoint: &Path, mount_as: MountAs) -> anyhow::Result<fuser::BackgroundSession> {
    use fuser::MountOption::*;
    let opts = [
        FSName(FS_NAME.into()),
        Subtype(subtype(mount_as).into()),
        NoExec,
        NoSuid,
        NoDev,
        NoAtime,
    ];
    fuser::spawn_mount2(CryptFs::new(shared), mountpoint, &opts)
        .map_err(|e| anyhow::anyhow!("could not mount at {}: {e}", mountpoint.display()))
}

#[cfg(test)]
mod tests {
    //! End-to-end: CryptPad-format encrypted blob served over HTTP (with
    //! Range support), mounted through FUSE, read back with std::fs
    use super::*;
    use crate::crypto::{PLAIN_CHUNK, blob_nonce};
    use crypto_secretbox::XSalsa20Poly1305;
    use crypto_secretbox::aead::{Aead, KeyInit};
    use crate::drive::Children;
    use std::io::{Read, Seek, SeekFrom};
    use std::time::UNIX_EPOCH;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Encrypt like `FileCrypto.encrypt`
    pub fn encrypt_blob(plain: &[u8], key: &[u8; 32]) -> Vec<u8> {
        let c = XSalsa20Poly1305::new(key.into());
        let meta = br#"{"name":"test.bin","type":"application/octet-stream"}"#;
        let mbox = c.encrypt(&blob_nonce(0).into(), &meta[..]).unwrap();
        let mut out = (mbox.len() as u16).to_be_bytes().to_vec();
        out.extend(mbox);
        for (i, ch) in plain.chunks(PLAIN_CHUNK as usize).enumerate() {
            out.extend(c.encrypt(&blob_nonce(i as u64 + 1).into(), ch).unwrap());
        }
        out
    }

    /// Minimal HTTP/1.1 server with Range support
    async fn serve(data: Arc<Vec<u8>>, honour_range: bool) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let data = data.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                    let range = req
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes="))
                        .map(|r| {
                            let (a, b) = r.trim().split_once('-').unwrap();
                            (
                                a.parse::<usize>().unwrap(),
                                b.parse::<usize>().unwrap().min(data.len() - 1),
                            )
                        });
                    let (head, body) = match range.filter(|_| honour_range) {
                        Some((a, b)) => (
                            format!(
                                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes {a}-{b}/{}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                data.len(),
                                b - a + 1
                            ),
                            data[a..=b].to_vec(),
                        ),
                        None => (
                            format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                data.len()
                            ),
                            data.to_vec(),
                        ),
                    };
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}/blob/ab/abcd")
    }

    #[test]
    fn mountinfo_escapes() {
        assert_eq!(unescape_mountinfo(r"/home/a/My\040Drive"), "/home/a/My Drive");
        assert_eq!(unescape_mountinfo(r"/x\134y\0"), r"/x\y\0");
        assert!(!is_cryptpad_mount(Path::new("/")));
    }

    fn sample(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn blob_ranges_with_and_without_server_range_support() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let key = [7u8; 32];
        let plain = sample(3 * PLAIN_CHUNK as usize + 12345);
        let enc = Arc::new(encrypt_blob(&plain, &key));
        for honour in [true, false] {
            let url = rt.block_on(serve(enc.clone(), honour));
            let store = BlobStore::new(reqwest::Client::new());
            let b = BlobRef { url: url.into(), key, meta_guess: 70 };
            let info = rt.block_on(store.info(&b)).unwrap();
            assert_eq!(info.plain_size, plain.len() as u64);
            for (off, len) in [
                (0u64, 10u32),
                (131070, 10),
                (200_000, 300_000),
                (plain.len() as u64 - 5, 100),
            ] {
                let got = rt.block_on(store.read(&b, off, len)).unwrap();
                let end = (off as usize + len as usize).min(plain.len());
                assert_eq!(got, plain[off as usize..end], "honour={honour} off={off}");
            }
            // wrong key must fail, not return garbage
            let bad = BlobRef {
                url: b.url.clone(),
                key: [8u8; 32],
                meta_guess: 70,
            };
            let store2 = BlobStore::new(reqwest::Client::new());
            assert!(rt.block_on(store2.info(&bad)).is_err());
        }
    }

    /// Following changes one by one gives exactly the tree that building it
    /// from the document does, whatever is done in whatever order
    #[test]
    fn touched_trees_match_rebuilt_ones() {
        use crate::sync::tests::{Random, loaded};
        fn same(a: &Tree, b: &Tree, what: &str) {
            let kinds = |t: &Tree| -> std::collections::BTreeMap<u64, String> {
                let show = |i: &u64, n: &Node| match &n.kind {
                    Kind::Dir(c) => format!("{:?} in {} {:?}", c, n.parent, t.origins.get(i)),
                    Kind::Blob(b) => format!("{} in {} {:?}", b.url, n.parent, t.origins.get(i)),
                    Kind::Text(_) if matches!(t.origins.get(i), Some(Origin::TrashInfo)) => format!("record in {}", n.parent),
                    Kind::Text(x) => format!("{x:?} in {} {:?}", n.parent, t.origins.get(i)),
                };
                t.nodes.iter().map(|(i, n)| (*i, show(i, n))).collect()
            };
            let (ka, kb) = (kinds(a), kinds(b));
            for (i, k) in &ka {
                assert_eq!(Some(k), kb.get(i), "{what}: inode {i}");
            }
            assert_eq!(ka.len(), kb.len(), "{what}");
            assert_eq!(a.origins.len(), b.origins.len(), "{what}");
            assert_eq!(a.numbered, b.numbered, "{what}");
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut total = 0;
        for seed in 1..100u64 {
            let mut r = Random(seed * 104_729);
            let mut doc = crate::stress::document(4, 5);
            // Some folders inside folders, a document, a link, and things
            // in the trash already
            doc["drive"]["root"]["folder 000001"]["deep"] = serde_json::json!({"deeper": {}});
            doc["drive"]["root"]["pad"] = serde_json::json!(77);
            doc["drive"]["filesData"]["77"] = serde_json::json!({"href": "/pad/#/2/pad/edit/AAAAAAAAAAAAAAAAAAAAAAAA/", "title": "Notes"});
            let mut sync = loaded(&doc);
            let (tx, mut rx) = mpsc::unbounded_channel();
            let tree = sync.build_tree().unwrap();
            let shared = Arc::new(Shared {
                tree: RwLock::new(Arc::new(tree)),
                blobs: BlobStore::new(reqwest::Client::new()),
                rt: rt.handle().clone(),
                edits: tx,
                drafts: Default::default(),
                saver: Default::default(),
                storage: Default::default(),
                max_file: 1 << 30,
            me: Default::default(),
                announcer: Default::default(),
            });
            let fs = CryptFs::new(shared.clone());
            let mut done = 0;
            for step in 0..400 {
                let tree = fs.tree();
                // Anything that has a name, and any folder
                let mut things = Vec::new();
                let mut dirs = vec![ROOT_INO];
                for (p, n) in &tree.nodes {
                    let Kind::Dir(c) = &n.kind else { continue };
                    for (name, i) in c {
                        things.push((*p, name.clone(), *i));
                        if matches!(tree.nodes[i].kind, Kind::Dir(_)) {
                            dirs.push(*i);
                        }
                    }
                }
                things.sort();
                dirs.sort();
                drop(tree);
                let (p, name, ino) = things[r.below(things.len())].clone();
                let to = dirs[r.below(dirs.len())];
                // Few names, so they clash
                let new = format!("n{}.txt", r.below(6));
                let Ok((_, origin, is_dir)) = fs.child(p, OsStr::new(&*name)) else { continue };
                let trash = fs.trash_dirs_for_test();
                let mut trash_name = None;
                let op = r.below(7);
                let plan = match op {
                    0 => fs.folder_of(to).ok().filter(|(s, _)| !matches!(s, Space::Trash { .. })).filter(|_| fs.child(to, OsStr::new(&new)).is_err()).map(
                        |(space, path)| {
                            let touch = Touch::At { parent: to, key: new.clone(), id: None };
                            (space.clone(), edit::mkdir(space, path, new.clone()), vec![touch])
                        },
                    ),
                    1 | 2 => fs.plan_rename(p, OsStr::new(&*name), to, OsStr::new(&new), 0).ok().flatten(),
                    3 => match fs.trash_dir(p) {
                        None if !matches!(origin, Origin::TrashInfo) => fs.plan_remove(ino, origin).ok(),
                        _ => None,
                    },
                    4 => fs.plan_trash(p, OsStr::new(&*name), trash.0, &new).ok().filter(|_| fs.child(trash.0, OsStr::new(&new)).is_err()).map(
                        |(plan, key)| {
                            trash_name = Some((key, new.clone()));
                            plan
                        },
                    ),
                    5 => fs.plan_restore(ino, origin, OsStr::new(&*name), to, &new).ok(),
                    _ => match origin {
                        Origin::TrashItem { key, idx, fingerprint, .. } => {
                            Some((Space::Main, edit::purge(key, idx, fingerprint, Arc::default()), vec![Touch::Untrashed { ino }]))
                        }
                        _ => None,
                    },
                };
                let Some((space, change, touches)) = plan else { continue };
                let (tx, mut ok) = oneshot::channel();
                let what = format!("seed {seed} step {step} op {op}: {name} (dir: {is_dir}) to {new}: {touches:?}");
                shared
                    .edits
                    .send(EditRequest { space, change, touches, trash_name, accepted: Some(tx), committed: None, provided: None })
                    .unwrap_or_else(|_| panic!());
                crate::daemon::accept(&mut sync, &shared, rx.try_recv().unwrap());
                if ok.try_recv().unwrap().is_err() {
                    continue;
                }
                done += 1;
                if matches!(op, 1 | 2 | 5) {
                    let found = fs.child(to, OsStr::new(&new)).map(|(i, ..)| i);
                    // (Documents keep their ending)
                    assert!(found.is_err() || found == Ok(ino), "{what}: {found:?}");
                    assert!(found.is_ok() || matches!(op, 1 | 2 | 5) && !is_dir, "{what}");
                }
                same(&fs.tree(), &sync.build_tree().unwrap(), &what);
            }
            total += done;
        }
        assert!(total > 5000, "only {total} changes were made");
    }

    /// Needs /dev/fuse and fusermount3: `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn fuse_mount_end_to_end() {
        // Same hardening as main(): mounting must still work
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let key = [9u8; 32];
        let plain = sample(2 * PLAIN_CHUNK as usize + 999);
        let url = rt.block_on(serve(Arc::new(encrypt_blob(&plain, &key)), true));

        let mut nodes = std::collections::HashMap::new();
        let mut root = Children::new();
        root.insert("Folder".into(), 2);
        root.insert("hello (pad).html".into(), 3);
        let mut sub = Children::new();
        sub.insert("video.bin".into(), 4);
        nodes.insert(
            ROOT_INO,
            Node::new(Kind::Dir(root), UNIX_EPOCH),
        );
        nodes.insert(
            2,
            Node::new(Kind::Dir(sub), UNIX_EPOCH),
        );
        nodes.insert(
            3,
            Node::new(Kind::Text(Arc::new(b"<html>hi</html>".to_vec())), UNIX_EPOCH),
        );
        nodes.insert(
            4,
            Node::new(Kind::Blob(BlobRef { url: url.into(), key, meta_guess: 70 }), UNIX_EPOCH),
        );

        let shared = Arc::new(Shared {
            tree: RwLock::new(Arc::new(Tree { nodes, ..Default::default() })),
            blobs: BlobStore::new(reqwest::Client::new()),
            rt: rt.handle().clone(),
            edits: mpsc::unbounded_channel().0,
            drafts: Default::default(),
            saver: Default::default(),
            storage: Default::default(),
            max_file: 1 << 30,
            me: Default::default(),
            announcer: Default::default(),
        });
        let mp = std::env::temp_dir().join(format!("cpm-test-{}", std::process::id()));
        std::fs::create_dir_all(&mp).unwrap();
        let session = mount(shared, &mp, MountAs::Network).unwrap();
        assert!(is_cryptpad_mount(&mp));
        std::thread::sleep(Duration::from_millis(300));

        let mut names: Vec<_> = std::fs::read_dir(&mp)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["Folder", "hello (pad).html"]);
        assert_eq!(
            std::fs::read(mp.join("hello (pad).html")).unwrap(),
            b"<html>hi</html>"
        );
        let f = mp.join("Folder/video.bin");
        assert_eq!(std::fs::metadata(&f).unwrap().len(), plain.len() as u64);
        assert_eq!(std::fs::read(&f).unwrap(), plain);
        let mut fh = std::fs::File::open(&f).unwrap();
        fh.seek(SeekFrom::Start(150_000)).unwrap();
        let mut b = vec![0u8; 1000];
        fh.read_exact(&mut b).unwrap();
        assert_eq!(b, plain[150_000..151_000]);
        assert!(is_cryptpad_mount(&mp));
        // This test tree has no drive behind it, so changes are refused
        assert!(std::fs::write(mp.join("new.txt"), b"x").is_err());
        assert!(std::fs::OpenOptions::new().write(true).open(&f).is_err());

        drop(fh);
        drop(session);
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_dir(&mp);
    }

    /// Mount, then get SIGKILLed: the unmount helper must clean up so no
    /// dead mount is left (`cargo build --release` first, then
    /// `cargo test --release crash -- --ignored`)
    #[test]
    #[ignore]
    fn crash_leaves_no_dead_mount() {
        if let Some(mp) = std::env::var_os("CPM_CRASH_CHILD_MP") {
            // Child: mount an empty tree and wait to be killed
            let rt = tokio::runtime::Runtime::new().unwrap();
            let mut nodes = std::collections::HashMap::new();
            nodes.insert(
                ROOT_INO,
                Node::new(Kind::Dir(Children::new()), UNIX_EPOCH),
            );
            let shared = Arc::new(Shared {
                tree: RwLock::new(Arc::new(Tree { nodes, ..Default::default() })),
                blobs: BlobStore::new(reqwest::Client::new()),
                rt: rt.handle().clone(),
                edits: mpsc::unbounded_channel().0,
                drafts: Default::default(),
                saver: Default::default(),
                storage: Default::default(),
                max_file: 1 << 30,
            me: Default::default(),
                announcer: Default::default(),
            });
            let bin = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target/release/cryptpad-mount");
            assert!(bin.exists(), "run `cargo build --release` first");
            let mp = std::path::PathBuf::from(mp);
            let _w = MountWatcher::start_with(&bin, &mp);
            let _s = mount(shared, &mp, MountAs::Local).unwrap();
            std::thread::sleep(Duration::from_secs(60));
            return;
        }
        let mp = std::env::temp_dir().join(format!("cpm-crash-{}", std::process::id()));
        std::fs::create_dir_all(&mp).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "fs::tests::crash_leaves_no_dead_mount",
                "--ignored",
                "--exact",
                "--nocapture",
            ])
            .env("CPM_CRASH_CHILD_MP", &mp)
            .spawn()
            .unwrap();
        let mounted = || {
            std::fs::read_to_string("/proc/mounts")
                .unwrap()
                .contains(mp.to_str().unwrap())
        };
        let t = std::time::Instant::now();
        while !mounted() && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(mounted(), "child never mounted");
        child.kill().unwrap(); // SIGKILL: no cleanup code runs in the child
        child.wait().unwrap();
        let t = std::time::Instant::now();
        while mounted() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let gone = !mounted() && !is_dead_mount(&mp);
        if !gone {
            unmount_dead(&mp);
        }
        let _ = std::fs::remove_dir(&mp);
        assert!(gone, "a dead mount was left behind");
    }
}
