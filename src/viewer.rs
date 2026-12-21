//! qimgv, an image viewer that stores thumbnails its own way
//!
//! It makes them itself, so it can't be kept from that without keeping it
//! from showing the pictures. They're in a folder of its own, and don't say
//! what they're of: only their names do, in a way. Each is the MD5 sum of the
//! path, the size, and an "s" for square ones (`generateIdString` in its
//! source). So for the files we know, we can tell which are theirs.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use md5::{Digest, Md5};

use crate::drive::{Kind, ROOT_INO, Tree};

/// One of its settings, if it was ever changed
fn setting(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(dirs::config_dir()?.join("qimgv/qimgv.conf")).ok()?;
    setting_in(&text, key)
}

fn setting_in(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(|v| v.trim().to_string())
}

/// Where its thumbnails are (or would be)
pub fn thumbnails() -> Option<PathBuf> {
    let custom = setting("cacheDir").map(PathBuf::from).filter(|p| p.is_absolute());
    Some(custom.or_else(|| Some(dirs::cache_dir()?.join("qimgv")))?.join("thumbnails"))
}

/// It's installed, and set to store thumbnails (as it is unless changed)
pub fn stores_thumbnails() -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let installed = std::env::split_paths(&path).any(|d| d.join("qimgv").is_file());
    installed && setting("thumbnailCache").as_deref() != Some("false")
}

/// What to say about that when "Disable thumbnail caching" is turned on, with
/// `**` around what stands out
pub const ADVICE: &str = "**On qimgv, please also disable its own thumbnails:**\n\
     Settings (press P) > Advanced > untick \"Use thumbnail cache (recommended)\"";

type Name = [u8; 16];

/// What its thumbnail of the file at `path` is called
fn name_of(path: &str, size: u32, square: bool) -> Name {
    Md5::digest(format!("{path}{size}{}", if square { "s" } else { "" })).into()
}

/// The size it was made for: the longer side of the picture
fn size_of(thumbnail: &Path) -> Option<u32> {
    let mut head = [0; 24];
    std::fs::File::open(thumbnail).ok()?.read_exact(&mut head).ok()?;
    head.starts_with(b"\x89PNG\r\n\x1a\n").then_some(())?;
    let side = |at: usize| Some(u32::from_be_bytes(head[at..at + 4].try_into().ok()?));
    Some(side(16)?.max(side(20)?))
}

/// The names that thumbnails of the drive's files have
pub struct Names {
    /// Where the drive is mounted, and was with earlier versions
    places: Vec<PathBuf>,
    now: Box<dyn Fn() -> Arc<Tree> + Send>,
    /// Those of `tree`, by size. (Not holding on to it: changing the drive
    /// would mean copying it)
    tree: Weak<Tree>,
    names: HashMap<u32, HashSet<Name>>,
}

impl Names {
    pub fn new(places: Vec<PathBuf>, now: Box<dyn Fn() -> Arc<Tree> + Send>) -> Names {
        Names { places, now, tree: Weak::new(), names: HashMap::new() }
    }

    /// Whether that's a thumbnail of one of the drive's files
    pub fn has(&mut self, thumbnail: &Path) -> bool {
        let name = thumbnail.file_stem().and_then(|n| n.to_str()).and_then(|n| hex::decode(n).ok());
        let Some(name) = name.and_then(|n| Name::try_from(n).ok()) else { return false };
        let Some(size) = size_of(thumbnail) else { return false };
        let tree = (self.now)();
        if self.tree.as_ptr() != Arc::as_ptr(&tree) {
            self.tree = Arc::downgrade(&tree);
            self.names.clear();
        }
        let places = &self.places;
        let names = self.names.entry(size).or_insert_with(|| {
            let mut out = HashSet::new();
            for place in places {
                each_file(&tree, ROOT_INO, &mut place.display().to_string(), &mut |path| {
                    out.extend([false, true].map(|square| name_of(path, size, square)));
                });
            }
            out
        });
        names.contains(&name)
    }
}

/// The paths of all files below `dir`, which is at `path`
fn each_file(tree: &Tree, dir: u64, path: &mut String, found: &mut impl FnMut(&str)) {
    let Some(children) = tree.children(dir) else { return };
    let len = path.len();
    for (name, ino) in children {
        path.push('/');
        path.push_str(name);
        match tree.nodes.get(ino).map(|n| &n.kind) {
            Some(Kind::Dir(_)) => each_file(tree, *ino, path, found),
            Some(_) => found(path),
            None => {}
        }
        path.truncate(len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_like_qimgvs() {
        // From `md5sum`
        assert_eq!(hex::encode(name_of("/media/u/a b.jpg", 280, false)), "e1c7b0296ea556ac1a42f856b684b70e");
        assert_eq!(hex::encode(name_of("/media/u/a b.jpg", 280, true)), "0f5cdcaa577e945c6c68deea36188528");
    }

    #[test]
    fn settings_are_read() {
        let text = "[General]\ncacheDir=/tmp/x\nthumbnailCache=false\nthumbnailCacheX=1\n";
        assert_eq!(setting_in(text, "thumbnailCache").as_deref(), Some("false"));
        assert_eq!(setting_in(text, "cacheDir").as_deref(), Some("/tmp/x"));
        assert_eq!(setting_in(text, "other"), None);
    }
}
