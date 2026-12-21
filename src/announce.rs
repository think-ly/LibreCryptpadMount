//! Telling open file manager windows about changes made elsewhere (in a
//! browser, on another computer)
//!
//! File managers watch folders with inotify, which only reports what is done
//! through this computer's kernel; a FUSE filesystem has no way to report a
//! change by itself (the kernel's FUSE "delete" notice doesn't reach inotify
//! either). So when the drive changes remotely, a thread of ours does the
//! matching operation on the mounted drive: `unlink`/`rmdir` of a name that
//! is gone, `mknod`/`mkdir` of one that appeared, a timestamp update on a
//! file whose contents changed. The kernel then tells every watcher, like it
//! would for a USB disk.
//!
//! The filesystem recognises that thread (FUSE gives the thread id of every
//! request) and only acknowledges its requests: they never change anything.
//! Its `unlink` and `rmdir` succeed only for names registered here as gone,
//! so even a mistake can't delete anything

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};

use crate::drive::{Children, Kind, Origin, ROOT_INO, Tree};

/// A remote change, as the file manager should see it
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// `name` (a folder if `dir`) is no longer in directory `parent`
    Removed { path: String, parent: u64, name: String, ino: u64, dir: bool },
    /// `name` appeared in directory `parent`
    Added { path: String, parent: u64, name: String, dir: bool },
    /// The file's contents or details changed
    Changed { path: String },
}

fn is_dir(tree: &Tree, ino: u64) -> bool {
    matches!(tree.nodes.get(&ino).map(|n| &n.kind), Some(Kind::Dir(_)))
}

/// What a file manager showing `old` needs to be told to show `new`. Only
/// the topmost of removed or added folders is reported (the rest goes with
/// it)
pub fn diff(old: &Tree, new: &Tree) -> Vec<Change> {
    let empty = Children::new();
    fn children(t: &Tree, ino: u64) -> Option<&Children> {
        match t.nodes.get(&ino).map(|n| &n.kind) {
            Some(Kind::Dir(c)) => Some(c),
            _ => None,
        }
    }
    let (mut removed, mut added, mut changed) = (Vec::new(), Vec::new(), Vec::new());
    // Folders in both, with their path (names are only joined to paths for
    // what's reported)
    let mut stack = vec![(ROOT_INO, ROOT_INO, String::new())];
    while let Some((old_dir, new_dir, dir_path)) = stack.pop() {
        let before = children(old, old_dir).unwrap_or(&empty);
        let after = children(new, new_dir).unwrap_or(&empty);
        let path = |name: &str| format!("{dir_path}/{name}");
        for (name, ino) in before {
            let dir = is_dir(old, *ino);
            // A name whose kind changed (file ↔ folder) is removed and added
            if after.get(name).is_none_or(|a| is_dir(new, *a) != dir) {
                removed.push(Change::Removed {
                    path: path(name),
                    parent: old_dir,
                    name: name.to_string(),
                    ino: *ino,
                    dir,
                });
            }
        }
        for (name, ino) in after {
            let Some(node) = new.nodes.get(ino) else { continue };
            let dir = matches!(node.kind, Kind::Dir(_));
            let was = before.get(name).filter(|b| is_dir(old, **b) == dir);
            let Some(was) = was else {
                added.push(Change::Added {
                    path: path(name),
                    parent: new_dir,
                    name: name.to_string(),
                    dir,
                });
                continue;
            };
            if dir {
                stack.push((*was, *ino, path(name)));
                continue;
            }
            // Trash records are generated, with "now" as the date of things
            // CryptPad keeps no date for: not worth announcing
            if matches!(new.origins.get(ino), Some(Origin::TrashInfo)) {
                continue;
            }
            let Some(a) = old.nodes.get(was) else { continue };
            let different = match (&a.kind, &node.kind) {
                (Kind::Blob(x), Kind::Blob(y)) => x.url != y.url,
                (Kind::Text(x), Kind::Text(y)) => x != y,
                _ => true,
            };
            if different || a.mtime != node.mtime {
                changed.push(Change::Changed { path: path(name) });
            }
        }
    }
    removed.extend(added);
    removed.extend(changed);
    removed
}

#[derive(Default)]
pub struct Announcer {
    /// Thread id of the announcing thread (0 before it starts)
    tid: AtomicU32,
    /// Names gone remotely, until announced: (parent, name) → (inode, is a
    /// folder)
    gone: Mutex<HashMap<(u64, String), (u64, bool)>>,
    /// Names that appeared remotely, until announced
    new: Mutex<HashSet<(u64, String)>>,
    queue: Mutex<Option<mpsc::Sender<Vec<Change>>>>,
}

impl Announcer {
    /// Start announcing changes on the drive mounted at `mount_point`
    pub fn start(self: &std::sync::Arc<Self>, mount_point: &Path) {
        let (tx, rx) = mpsc::channel::<Vec<Change>>();
        *self.queue.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
        let me = self.clone();
        let root = mount_point.to_path_buf();
        let started = std::thread::Builder::new().name("announce".into()).spawn(move || {
            // SAFETY: plain syscall with no arguments
            me.tid.store(unsafe { libc::gettid() } as u32, Ordering::SeqCst);
            while let Ok(changes) = rx.recv() {
                for c in changes {
                    me.announce(&root, c);
                }
            }
        });
        if let Err(e) = started {
            log::warn!("open folders won't refresh by themselves: {e}");
        }
    }

    /// Stop (before unmounting)
    pub fn stop(&self) {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).take();
    }

    pub fn send(&self, changes: Vec<Change>) {
        if changes.is_empty() {
            return;
        }
        if let Some(q) = self.queue.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = q.send(changes);
        }
    }

    /// Whether a filesystem request comes from the announcing thread
    pub fn is_ours(&self, pid: u32) -> bool {
        let tid = self.tid.load(Ordering::SeqCst);
        tid != 0 && pid == tid
    }

    /// For our lookups: `Some(Some(..))` for a name gone remotely (its old
    /// inode and kind, so the kernel lets us remove it), `Some(None)` for a
    /// name still to announce as new (so the kernel lets us create it)
    pub fn lookup(&self, parent: u64, name: &str) -> Option<Option<(u64, bool)>> {
        let key = (parent, name.to_string());
        if let Some(g) = self.gone.lock().unwrap_or_else(PoisonError::into_inner).get(&key) {
            return Some(Some(*g));
        }
        self.new.lock().unwrap_or_else(PoisonError::into_inner).contains(&key).then_some(None)
    }

    /// For our `unlink`/`rmdir`: whether `name` is gone remotely
    pub fn take_gone(&self, parent: u64, name: &str) -> bool {
        self.gone.lock().unwrap_or_else(PoisonError::into_inner).remove(&(parent, name.to_string())).is_some()
    }

    /// For our `mknod`/`mkdir`: whether `name` is new remotely
    pub fn take_new(&self, parent: u64, name: &str) -> bool {
        self.new.lock().unwrap_or_else(PoisonError::into_inner).remove(&(parent, name.to_string()))
    }

    fn announce(&self, root: &Path, change: Change) {
        let full = |p: &str| -> Option<CString> {
            let path: PathBuf = root.join(p.trim_start_matches('/'));
            CString::new(path.as_os_str().as_bytes()).ok()
        };
        // SAFETY (all below): plain syscalls on a NUL-terminated path
        match change {
            Change::Removed { path, parent, name, ino, dir } => {
                let Some(c) = full(&path) else { return };
                let key = (parent, name);
                self.gone.lock().unwrap_or_else(PoisonError::into_inner).insert(key.clone(), (ino, dir));
                unsafe {
                    if dir {
                        libc::rmdir(c.as_ptr());
                    } else {
                        libc::unlink(c.as_ptr());
                    }
                }
                self.gone.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
            }
            Change::Added { path, parent, name, dir } => {
                let Some(c) = full(&path) else { return };
                let key = (parent, name);
                self.new.lock().unwrap_or_else(PoisonError::into_inner).insert(key.clone());
                unsafe {
                    if dir {
                        libc::mkdir(c.as_ptr(), 0o700);
                    } else {
                        libc::mknod(c.as_ptr(), libc::S_IFREG | 0o600, 0);
                    }
                }
                self.new.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
            }
            Change::Changed { path } => {
                let Some(c) = full(&path) else { return };
                let times = [
                    libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
                    libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW },
                ];
                unsafe {
                    libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::Node;
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    fn tree(entries: &[(u64, u64, &str, Option<&str>)]) -> Tree {
        // (ino, parent, name, Some(text) for a file / None for a folder)
        let mut t = Tree::default();
        let dir = || Node::new(Kind::Dir(Children::new()), UNIX_EPOCH);
        t.nodes.insert(ROOT_INO, dir());
        for (ino, _, _, text) in entries {
            let node = match text {
                Some(s) => Node::new(Kind::Text(Arc::new(s.as_bytes().to_vec())), UNIX_EPOCH),
                None => dir(),
            };
            t.nodes.insert(*ino, node);
        }
        for (ino, parent, name, _) in entries {
            if let Some(Node { kind: Kind::Dir(c), .. }) = t.nodes.get_mut(parent) {
                c.insert((*name).into(), *ino);
            }
        }
        t
    }

    #[test]
    fn changes_between_trees() {
        let old = tree(&[(2, 1, "Work", None), (3, 2, "a.txt", Some("a")), (4, 1, "b.txt", Some("b")), (5, 1, "c.txt", Some("c"))]);
        let mut new = tree(&[(4, 1, "b.txt", Some("B")), (5, 1, "c.txt", Some("c")), (6, 1, "New", None), (7, 6, "x.txt", Some("x"))]);
        let changes = diff(&old, &new);
        assert_eq!(
            changes,
            [
                // The folder only, not what was in it
                Change::Removed { path: "/Work".into(), parent: 1, name: "Work".into(), ino: 2, dir: true },
                Change::Added { path: "/New".into(), parent: 1, name: "New".into(), dir: true },
                Change::Changed { path: "/b.txt".into() },
            ]
        );
        // Nothing changed
        assert!(diff(&new, &new.clone()).is_empty());
        // A newer timestamp alone counts too
        let before = new.clone();
        new.nodes.get_mut(&5).unwrap().mtime = UNIX_EPOCH + Duration::from_secs(1);
        assert_eq!(diff(&before, &new), [Change::Changed { path: "/c.txt".into() }]);
    }

    #[test]
    fn only_registered_names_can_be_removed() {
        let a = Announcer::default();
        assert!(!a.is_ours(0), "no thread yet: nobody is ours");
        assert_eq!(a.lookup(1, "x"), None);
        a.gone.lock().unwrap().insert((1, "x".into()), (9, false));
        assert_eq!(a.lookup(1, "x"), Some(Some((9, false))));
        assert!(!a.take_gone(1, "y"));
        assert!(a.take_gone(1, "x"));
        assert!(!a.take_gone(1, "x"), "only once");
    }
}
