//! Loading a CryptDrive (and the shared folders it references) and turning
//! it into a read-only file tree

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde_json::{Map, Value};

use crate::chainpad::ChainState;
use crate::crypto::{self, ChannelKeys};
use crate::hash;
use crate::netflux::{self, Client};
use crate::server::ServerInfo;

pub const ROOT_INO: u64 = 1;

/// A realtime channel we follow
pub struct Channel {
    pub keys: ChannelKeys,
    pub chain: ChainState,
    /// Key that signs every message in the channel (from the hash or metadata)
    pub validate_key: Option<String>,
}

impl Channel {
    pub fn new(keys: ChannelKeys) -> Self {
        let validate_key = keys.validate_key.clone();
        Channel {
            keys,
            chain: ChainState::new("{}"),
            validate_key,
        }
    }

    /// Feed one encrypted message. `trusted` = came from the history keeper
    /// (signature already verified server-side, as in the web client)
    pub fn push_encrypted(&mut self, msg: &str, trusted: bool) -> bool {
        let body = netflux::remove_cp(msg);
        let vk = if trusted {
            None
        } else {
            self.validate_key.as_deref()
        };
        if !trusted && vk.is_none() {
            log::warn!("dropping live message: no validate key known for channel");
            return false;
        }
        match crypto::decrypt_channel_message(body, &self.keys.crypt_key, vk) {
            Ok(plain) => self.chain.push(netflux::un_bencode(&plain)),
            Err(e) => {
                log::debug!("could not decrypt a message: {e:#}");
                false
            }
        }
    }
}

/// Join a channel and replay its history
pub async fn load_channel(client: &Client, keys: ChannelKeys) -> Result<Channel> {
    client.join(&keys.channel).await?;
    let hist = client.history(&keys.channel).await?;
    let mut ch = Channel::new(keys);
    if ch.validate_key.is_none() {
        ch.validate_key = hist
            .metadata
            .as_ref()
            .and_then(|m| m.get("validateKey"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
    }
    for m in &hist.messages {
        ch.push_encrypted(m, true);
    }
    Ok(ch)
}

// ---------------------------------------------------------------------------
// Tree
// ---------------------------------------------------------------------------

#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub struct BlobRef {
    pub url: Arc<str>,
    pub key: [u8; 32],
    /// How long the metadata at the start of the file is, going by what the
    /// drive says about it (see `BlobStore::estimate`)
    pub meta_guess: u32,
}

/// What's in a folder: names (shared with `InodeMap`) and inodes
pub type Children = BTreeMap<Arc<str>, u64>;

#[derive(Clone)]
pub enum Kind {
    Dir(Children),
    Blob(BlobRef),
    Text(Arc<Vec<u8>>),
}

#[derive(Clone)]
pub struct Node {
    pub kind: Kind,
    pub mtime: SystemTime,
    /// The folder it's in (set when it's added to the tree)
    pub parent: u64,
}

impl Node {
    pub fn new(kind: Kind, mtime: SystemTime) -> Self {
        Node {
            kind,
            mtime,
            parent: ROOT_INO,
        }
    }
}

/// Which drive document something lives in
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Space {
    /// The user's own CryptDrive (its tree is at `drive.root`)
    Main,
    /// A shared folder, by its id in the user's drive (tree at `root`)
    Shared(String),
    /// Inside a deleted folder in the user's trash: the folder is the
    /// `element` of `drive.trash[key][idx]`
    Trash { key: String, idx: usize },
}

/// The file manager's trash folder on the drive (`.Trash-<uid>`, with
/// `files` and `info` inside), which shows CryptPad's trash
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrashDir {
    Root,
    Files,
    Info,
    /// Where GNOME's trash service moves things to delete them for good
    Expunged,
}

/// Where a file or folder of the mounted tree is in its drive document:
/// paths are the real JSON keys below the tree's `root`, which can differ
/// from the names shown (those are sanitised and made unique)
#[derive(Clone, Debug)]
pub enum Origin {
    Folder {
        space: Space,
        path: Arc<Vec<String>>,
    },
    /// A shared folder as seen in the user's drive: its contents are in
    /// `Space::Shared(id)`, its entry at `parent`/`key` in the main drive
    SharedRoot {
        id: String,
        parent: Vec<String>,
        key: String,
    },
    /// The trash folders themselves
    TrashDir(TrashDir),
    /// Something in CryptPad's trash, shown in `.Trash-<uid>/files`:
    /// `drive.trash[key][idx]`, whose `element` has this `fingerprint`
    /// (positions shift as the trash changes; the fingerprint makes sure
    /// the right one is restored or deleted)
    TrashItem {
        key: String,
        idx: usize,
        fingerprint: String,
        /// A file's id, app (documents) and whether it's a link
        entry: Option<(String, Option<String>, bool)>,
    },
    /// Its `.trashinfo` file (where it was, when it was deleted)
    TrashInfo,
    /// A file, document or link: the entry `key` in folder `parent` holds
    /// `id`, a key of `filesData` (or `static` for links)
    Entry {
        space: Space,
        /// Shared by everything in the folder
        parent: Arc<Vec<String>>,
        key: String,
        id: String,
        /// The app of a document shown as `Title (app).html`
        app: Option<String>,
        link: bool,
    },
}

impl Origin {
    /// The space and folder path that this (folder) node's children live in
    pub fn folder(&self) -> Option<(Space, Vec<String>)> {
        match self {
            Origin::Folder { space, path } => Some((space.clone(), path.to_vec())),
            Origin::SharedRoot { id, .. } => Some((Space::Shared(id.clone()), Vec::new())),
            Origin::TrashItem { key, idx, entry: None, .. } => Some((
                Space::Trash {
                    key: key.clone(),
                    idx: *idx,
                },
                Vec::new(),
            )),
            _ => None,
        }
    }
}

/// See `Tree::item_counts`
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ItemCounts {
    pub drive: usize,
    pub trash: usize,
}

#[derive(Default, Clone)]
pub struct Tree {
    pub nodes: HashMap<u64, Node>,
    pub origins: HashMap<u64, Origin>,
    /// Folders where names had to be numbered (`name (2)`)
    pub numbered: HashSet<u64>,
    /// Shared folders the user can only look at
    pub view_only: HashSet<String>,
}

impl Tree {
    pub fn children(&self, dir: u64) -> Option<&Children> {
        match &self.nodes.get(&dir)?.kind {
            Kind::Dir(c) => Some(c),
            _ => None,
        }
    }

    /// The folder and name something is at
    pub fn place_of(&self, ino: u64) -> Option<(u64, Arc<str>)> {
        let parent = self.nodes.get(&ino)?.parent;
        let name = self.children(parent)?.iter().find(|(_, i)| **i == ino)?.0.clone();
        Some((parent, name))
    }

    /// The files whose contents are stored on the server
    pub fn blobs(&self) -> impl Iterator<Item = &BlobRef> {
        self.nodes.values().filter_map(|n| match &n.kind {
            Kind::Blob(b) => Some(b),
            _ => None,
        })
    }

    /// Files and folders, as a file manager would count them: those in the
    /// drive, and those in its trash (each counted once, wherever it is)
    pub fn item_counts(&self) -> ItemCounts {
        let mut counts = ItemCounts::default();
        for ino in self.nodes.keys().filter(|ino| **ino != ROOT_INO) {
            match self.origins.get(ino) {
                Some(Origin::Folder { space: Space::Trash { .. }, .. } | Origin::Entry { space: Space::Trash { .. }, .. })
                | Some(Origin::TrashItem { .. }) => counts.trash += 1,
                Some(Origin::Folder { .. } | Origin::Entry { .. } | Origin::SharedRoot { .. }) => counts.drive += 1,
                // The trash folders themselves and their records
                Some(Origin::TrashDir(_) | Origin::TrashInfo) | None => {}
            }
        }
        counts
    }
}

/// Keeps inode numbers stable across rebuilds: each name in a folder keeps
/// the number it was first given
#[derive(Default)]
pub struct InodeMap {
    /// Folder → name → inode
    names: HashMap<u64, HashMap<Arc<str>, u64>>,
    /// Inode → where it is (folder and name)
    places: HashMap<u64, (u64, Arc<str>)>,
    /// When each folder was first seen
    seen: HashMap<u64, SystemTime>,
    /// What things in the trash are shown as, by position in `drive.trash`:
    /// the name the file manager gave them (so its Undo finds them), or the
    /// one they got when they were first shown
    pub trash_names: HashMap<(String, usize), String>,
    next: u64,
}

impl InodeMap {
    /// `ino` was renamed or moved to `name` in `new_parent`: it (and
    /// everything inside it) keeps its inode number there, as the kernel
    /// expects after a rename
    pub fn reassign(&mut self, ino: u64, new_parent: u64, name: &str) {
        if ino == ROOT_INO {
            return;
        }
        if let Some((parent, old)) = self.places.remove(&ino)
            && let Some(names) = self.names.get_mut(&parent)
            && names.get(&old) == Some(&ino)
        {
            names.remove(&old);
        }
        self.put(new_parent, sanitize(name).into(), ino);
    }

    fn put(&mut self, parent: u64, name: Arc<str>, ino: u64) {
        if let Some(before) = self.names.entry(parent).or_default().insert(name.clone(), ino) {
            self.places.remove(&before);
        }
        self.places.insert(ino, (parent, name));
    }

    /// The inode of `name` in `parent`, and the name to share
    fn get(&mut self, parent: u64, name: String) -> (u64, Arc<str>) {
        if let Some((n, ino)) = self.names.get(&parent).and_then(|m| m.get_key_value(name.as_str())) {
            return (*ino, n.clone());
        }
        self.next = self.next.max(ROOT_INO) + 1;
        let name: Arc<str> = name.into();
        self.put(parent, name.clone(), self.next);
        (self.next, name)
    }
}

/// Everything the tree builder needs about the user's channels
pub struct DriveData<'a> {
    pub drive: &'a Value,
    /// Shared folder id (as in `sharedFolders`) → its loaded document and keys
    pub shared: &'a HashMap<String, (&'a Value, &'a ChannelKeys)>,
}

/// Identifies a trash element by its contents
pub fn fingerprint(element: &Value) -> String {
    crypto::sha256_hex(element.to_string().as_bytes())
}

/// The name of the trash folder for this user (`.Trash-$uid`)
pub fn trash_dir_name() -> String {
    // SAFETY: plain syscall with no arguments
    format!(".Trash-{}", unsafe { libc::geteuid() })
}

/// `g_uri_escape_string(path, "/", FALSE)`, as in `.trashinfo` files
fn uri_escape(path: &str) -> String {
    path.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Local time as `.trashinfo` writes it (`%Y-%m-%dT%H:%M:%S`)
fn local_time(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as libc::time_t).unwrap_or(0);
    // SAFETY: zeroed tm is a valid out-parameter; localtime_r is reentrant
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Return `drive` sub-object of a user object (or the object itself for shared folders)
pub fn drive_of(v: &Value) -> &Value {
    v.get("drive").filter(|d| d.is_object()).unwrap_or(v)
}

/// Which shared folders a drive references: id → (hash, password)
pub fn shared_folder_refs(drive: &Value) -> Vec<(String, String, Option<String>)> {
    let mut out = Vec::new();
    if let Some(sf) = drive.get("sharedFolders").and_then(|v| v.as_object()) {
        for (id, data) in sf {
            let href = pick_href(data, None);
            let Some(p) = href.as_deref().and_then(hash::parse_href) else {
                continue;
            };
            let pw = data
                .get("password")
                .and_then(|p| p.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            out.push((id.clone(), p.hash, pw));
        }
    }
    out
}

/// `UserObject.getHref`: plaintext edit href, else decrypt it with the shared
/// folder's secondary key, else fall back to the read-only href
fn pick_href(data: &Value, secondary_key: Option<&str>) -> Option<String> {
    let href = data.get("href").and_then(|h| h.as_str());
    if let Some(h) = href {
        if h.contains('#') {
            return Some(h.to_string());
        }
        if let Some(k) = secondary_key
            && let Ok(d) = crypto::decrypt_with_string_key(h, k)
            && d.contains('#')
        {
            return Some(d);
        }
    }
    data.get("roHref")
        .and_then(|h| h.as_str())
        .map(str::to_string)
}

/// Longest name shown, in bytes
pub const MAX_NAME: usize = 240;

pub fn sanitize(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c == '/' || c == '\\' { '_' } else { c })
        .filter(|c| !c.is_control())
        .collect();
    s = s.trim().to_string();
    if s.is_empty() || s == "." || s == ".." {
        s = "_".into();
    }
    // Keep room for " (99)" within the 255 bytes a name may have
    if s.len() > MAX_NAME {
        let mut cut = MAX_NAME;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    s
}

fn ms_to_time(v: Option<&Value>) -> SystemTime {
    v.and_then(|v| v.as_f64())
        .filter(|ms| *ms > 0.0)
        .map(|ms| UNIX_EPOCH + Duration::from_millis(ms as u64))
        .unwrap_or(UNIX_EPOCH)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn launcher(url: &str, title: &str) -> Arc<Vec<u8>> {
    let u = html_escape(url);
    Arc::new(
        format!(
            "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\">\
             <meta name=\"referrer\" content=\"no-referrer\">\
             <meta http-equiv=\"refresh\" content=\"0;url={u}\"><title>{}</title></head>\
             <body><a href=\"{u}\">Open in CryptPad</a></body></html>\n",
            html_escape(title)
        )
        .into_bytes(),
    )
}

/// Length of the metadata box a browser (or this program) puts at the start
/// of a file it uploads: `{"name":…,"type":…,"owners":[…]}` as JSON plus 16
/// bytes. Files uploaded by a browser may hold a thumbnail as well, which
/// the drive doesn't mention
fn metadata_len(data: &Value) -> u32 {
    let json_len = |s: &str| {
        let mut out = String::with_capacity(s.len() + 2);
        crate::jsjson::string_utf8(s, &mut out);
        out.len()
    };
    let text = |k: &str| json_len(data.get(k).and_then(Value::as_str).unwrap_or_default());
    let owners = data.get("owners").and_then(Value::as_array).map(|o| {
        let keys: usize = o.iter().filter_map(Value::as_str).map(json_len).sum();
        keys + o.len().saturating_sub(1) + r#","owners":[]"#.len()
    });
    (r#"{"name":,"type":}"#.len() + text("title") + text("fileType") + owners.unwrap_or(0) + 16) as u32
}

struct Builder<'a> {
    info: &'a ServerInfo,
    now: SystemTime,
    inodes: &'a mut InodeMap,
    tree: Tree,
    /// Names used more than once in a folder: the next number to try
    repeated: HashMap<(u64, String), u32>,
}

impl Builder<'_> {
    /// `name`, or `name (2)` etc. if it's taken in folder `dir`
    fn unique(&mut self, dir: u64, name: String) -> String {
        let Some(Kind::Dir(taken)) = self.tree.nodes.get(&dir).map(|n| &n.kind) else {
            return name;
        };
        if !taken.contains_key(name.as_str()) {
            return name;
        }
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name.as_str(), ""),
        };
        let (stem, ext) = (stem.to_string(), ext.to_string());
        // (In the trash, names are kept once given)
        if !matches!(self.tree.origins.get(&dir), Some(Origin::TrashDir(_))) {
            self.tree.numbered.insert(dir);
        }
        let next = self.repeated.entry((dir, name)).or_insert(2);
        loop {
            let n = format!("{stem} ({next}){ext}");
            *next += 1;
            if !taken.contains_key(n.as_str()) {
                return n;
            }
        }
    }

    /// Add something to folder `dir`; returns its inode and name there
    fn add_child(&mut self, dir: u64, name: &str, node: Node, origin: Origin) -> (u64, Arc<str>) {
        let name = self.unique(dir, sanitize(name));
        let (ino, name) = self.inodes.get(dir, name);
        self.tree.nodes.insert(ino, Node { parent: dir, ..node });
        self.tree.origins.insert(ino, origin);
        if let Some(Kind::Dir(c)) = self.tree.nodes.get_mut(&dir).map(|n| &mut n.kind) {
            c.insert(name.clone(), ino);
        }
        (ino, name)
    }

    fn mkdir(&mut self, dir: u64, name: &str, origin: Origin) -> (u64, Arc<str>) {
        let (ino, name) = self.add_child(
            dir,
            name,
            // CryptPad keeps no dates for folders
            Node::new(Kind::Dir(Children::new()), self.now),
            origin,
        );
        // The date it was first seen, so it doesn't change all the time
        let seen = *self.inodes.seen.entry(ino).or_insert(self.now);
        if let Some(n) = self.tree.nodes.get_mut(&ino) {
            n.mtime = seen;
        }
        (ino, name)
    }

    /// Absolute URL for a drive href, only if it points to our server
    fn absolute(&self, href: &str) -> Option<String> {
        if href.starts_with('/') && !href.starts_with("//") {
            return Some(format!("{}{}", self.info.origin, href));
        }
        if href.starts_with(&format!("{}/", self.info.origin)) {
            return Some(href.to_string());
        }
        None
    }

    fn add_entry(
        &mut self,
        dir: u64,
        data: &Value,
        secondary: Option<&str>,
        origin: Origin,
        name: Option<&str>,
    ) -> Option<(u64, Arc<str>)> {
        let href = pick_href(data, secondary)?;
        let title = data
            .get("filename")
            .or_else(|| data.get("title"))
            .and_then(|t| t.as_str())
            .unwrap_or("Untitled");
        let mtime = ms_to_time(data.get("ctime").or_else(|| data.get("atime")));
        let parsed = hash::parse_href(&href)?;
        if parsed.app == "file" {
            let pw = data
                .get("password")
                .and_then(|p| p.as_str())
                .filter(|s| !s.is_empty());
            match hash::file_secrets(&parsed.hash, pw) {
                Ok(k) => {
                    let url = format!("{}{}", self.info.file_host, hash::blob_path(&k.channel)).into();
                    Some(self.add_child(
                        dir,
                        name.unwrap_or(title),
                        Node::new(
                            Kind::Blob(BlobRef {
                                url,
                                key: k.crypt_key,
                                meta_guess: metadata_len(data),
                            }),
                            mtime,
                        ),
                        origin,
                    ))
                }
                Err(e) => {
                    log::debug!("skipping file with unsupported hash: {e:#}");
                    None
                }
            }
        } else if let Some(url) = self.absolute(&href) {
            let shown = format!("{title} ({}).html", parsed.app);
            let origin = match origin {
                Origin::Entry { space, parent, key, id, link, .. } => Origin::Entry {
                    space,
                    parent,
                    key,
                    id,
                    app: Some(parsed.app.clone()),
                    link,
                },
                Origin::TrashItem { key, idx, fingerprint, entry: Some((id, _, link)) } => Origin::TrashItem {
                    key,
                    idx,
                    fingerprint,
                    entry: Some((id, Some(parsed.app.clone()), link)),
                },
                o => o,
            };
            Some(self.add_child(
                dir,
                name.unwrap_or(&shown),
                Node::new(Kind::Text(launcher(&url, title)), mtime),
                origin,
            ))
        } else {
            None
        }
    }

    /// Everything in `folder` (the JSON object at `at` in `space`), into
    /// directory `dir`
    fn walk(&mut self, folder: &Map<String, Value>, dir: u64, ctx: &FolderCtx, data: &DriveData, space: &Space, at: &Arc<Vec<String>>) {
        for (key, el) in folder {
            self.place(key, el, dir, ctx, data, space, at);
        }
    }

    /// One thing in a folder: `el`, stored there as `key`. Returns its
    /// inode, unless it isn't shown
    #[allow(clippy::too_many_arguments)]
    fn place(
        &mut self,
        key: &str,
        el: &Value,
        dir: u64,
        ctx: &FolderCtx,
        data: &DriveData,
        space: &Space,
        at: &Arc<Vec<String>>,
    ) -> Option<u64> {
        match el {
            // `{metadata: true, ...}` holds folder colour etc.
            Value::Object(o) if o.get("metadata") == Some(&Value::Bool(true)) => None,
            Value::Object(sub) => {
                let mut here = at.to_vec();
                here.push(key.to_string());
                let here = Arc::new(here);
                let origin = Origin::Folder {
                    space: space.clone(),
                    path: here.clone(),
                };
                let (ino, _) = self.mkdir(dir, key, origin);
                self.walk(sub, ino, ctx, data, space, &here);
                Some(ino)
            }
            Value::Number(_) | Value::String(_) => {
                let id = entry_id(el)?;
                // Shared folders only exist at the top level drive (no nesting)
                if ctx.top_level
                    && let Some((doc, keys)) = data.shared.get(&id)
                {
                    if keys.sign_seed.is_none() {
                        self.tree.view_only.insert(id.clone());
                    }
                    let sf_meta = ctx.shared_meta.and_then(|m| m.get(&id));
                    let name = doc
                        .get("metadata")
                        .and_then(|m| m.get("title"))
                        .or_else(|| sf_meta.and_then(|m| m.get("lastTitle")))
                        .and_then(|t| t.as_str())
                        .unwrap_or("Shared folder");
                    let origin = Origin::SharedRoot {
                        id: id.clone(),
                        parent: at.to_vec(),
                        key: key.to_string(),
                    };
                    let (ino, _) = self.mkdir(dir, name, origin);
                    let sf = Space::Shared(id);
                    if let (Some(sub), Some(root)) = (FolderCtx::of(data, &sf), doc.get("root").and_then(|r| r.as_object())) {
                        self.walk(root, ino, &sub, data, &sf, &Arc::default());
                    }
                    return Some(ino);
                }
                let origin = |link| Origin::Entry {
                    space: space.clone(),
                    parent: at.clone(),
                    key: key.to_string(),
                    id: id.clone(),
                    app: None,
                    link,
                };
                let placed = if let Some(fd) = ctx.files.and_then(|f| f.get(&id)) {
                    self.add_entry(dir, fd, ctx.secondary.as_deref(), origin(false), None)
                } else if let Some(st) = ctx.statics.and_then(|s| s.get(&id)) {
                    self.add_static(dir, st, origin(true), None)
                } else {
                    None
                };
                placed.map(|(ino, _)| ino)
            }
            _ => None,
        }
    }

    fn add_static(&mut self, dir: u64, st: &Value, origin: Origin, name: Option<&str>) -> Option<(u64, Arc<str>)> {
        let href = st.get("href").and_then(|h| h.as_str())?;
        if !(href.starts_with("https://") || href.starts_with("http://")) {
            return None;
        }
        let title = st
            .get("name")
            .or_else(|| st.get("title"))
            .and_then(|t| t.as_str())
            .unwrap_or(href);
        let mtime = ms_to_time(st.get("ctime"));
        let shown = format!("{title} (link).html");
        Some(self.add_child(
            dir,
            name.unwrap_or(&shown),
            Node::new(Kind::Text(launcher(href, title)), mtime),
            origin,
        ))
    }

    /// `.Trash-<uid>`: CryptPad's trash, laid out as file managers expect
    /// on a removable drive (`files/` with the deleted things, `info/` with
    /// where each was and when it was deleted)
    fn add_trash(&mut self, data: &DriveData) {
        let (root, _) = self.mkdir(ROOT_INO, &trash_dir_name(), Origin::TrashDir(TrashDir::Root));
        let (files, _) = self.mkdir(root, "files", Origin::TrashDir(TrashDir::Files));
        let (info, _) = self.mkdir(root, "info", Origin::TrashDir(TrashDir::Info));
        self.mkdir(root, "expunged", Origin::TrashDir(TrashDir::Expunged));
        let Some(trash) = data.drive.get("trash").and_then(Value::as_object) else {
            return;
        };
        // Names for positions that no longer exist are dropped
        self.inodes
            .trash_names
            .retain(|(key, idx), _| trash.get(key).and_then(Value::as_array).is_some_and(|l| *idx < l.len()));
        // Those that have a name come first, so it's theirs
        for named in [true, false] {
            for (key, list) in trash {
                for (idx, entry) in list.as_array().into_iter().flatten().enumerate() {
                    if self.inodes.trash_names.contains_key(&(key.clone(), idx)) == named {
                        self.add_trashed(files, info, key, idx, entry, data);
                    }
                }
            }
        }
    }

    /// One thing in the trash: `entry` is `drive.trash[key][idx]`
    fn add_trashed(&mut self, files: u64, info: u64, key: &str, idx: usize, entry: &Value, data: &DriveData) {
        let space = Space::Trash {
            key: key.to_string(),
            idx,
        };
        let Some(ctx) = FolderCtx::of(data, &space) else { return };
        let Some(element) = entry.get("element") else { return };
        let alias = self.inodes.trash_names.get(&(key.to_string(), idx)).cloned();
        let alias = alias.as_deref();
        let fingerprint = fingerprint(element);
        let (placed, original, deleted) = match element {
            Value::Object(o) => {
                let origin = Origin::TrashItem {
                    key: key.to_string(),
                    idx,
                    fingerprint,
                    entry: None,
                };
                let (ino, name) = self.mkdir(files, alias.unwrap_or(key), origin);
                self.walk(o, ino, &ctx, data, &space, &Arc::default());
                (Some((ino, name)), key.to_string(), self.now)
            }
            Value::Number(_) | Value::String(_) => {
                let id = match element {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.clone(),
                    _ => unreachable!(),
                };
                let origin = |link| Origin::TrashItem {
                    key: key.to_string(),
                    idx,
                    fingerprint: fingerprint.clone(),
                    entry: Some((id.clone(), None, link)),
                };
                let fd = ctx.files.and_then(|f| f.get(&id));
                let st = ctx.statics.and_then(|s| s.get(&id));
                let placed = match (fd, st) {
                    (Some(fd), _) => self.add_entry(files, fd, None, origin(false), alias),
                    (None, Some(st)) => self.add_static(files, st, origin(true), alias),
                    _ => None,
                };
                // Its own name, as it was shown before deletion
                let original = placed
                    .as_ref()
                    .and_then(|(i, _)| self.tree.nodes.get(i))
                    .map(|_| match (fd, st) {
                        (Some(fd), _) => {
                            let title = fd.get("filename").or_else(|| fd.get("title")).and_then(Value::as_str).unwrap_or("Untitled");
                            match pick_href(fd, None).and_then(|h| hash::parse_href(&h)) {
                                Some(p) if p.app != "file" => format!("{title} ({}).html", p.app),
                                _ => title.to_string(),
                            }
                        }
                        (None, Some(st)) => format!(
                            "{} (link).html",
                            st.get("name").or_else(|| st.get("title")).and_then(Value::as_str).unwrap_or("link")
                        ),
                        _ => String::new(),
                    })
                    .unwrap_or_default();
                let deleted = ms_to_time(fd.and_then(|f| f.get("atime")).or_else(|| fd.and_then(|f| f.get("ctime"))));
                (placed, original, deleted)
            }
            _ => (None, String::new(), self.now),
        };
        let Some((_, shown)) = placed else { return };
        self.inodes.trash_names.insert((key.to_string(), idx), shown.to_string());
        // Where it was: its folder's path below the drive's root
        let mut was: Vec<String> = entry
            .get("path")
            .and_then(Value::as_array)
            .map(|p| p.iter().skip(1).filter_map(Value::as_str).map(sanitize).collect())
            .unwrap_or_default();
        was.push(sanitize(&original));
        let deleted = if deleted == UNIX_EPOCH { self.now } else { deleted };
        let text = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            uri_escape(&was.join("/")),
            local_time(deleted)
        );
        self.add_child(
            info,
            &format!("{shown}.trashinfo"),
            Node::new(Kind::Text(Arc::new(text.into_bytes())), deleted),
            Origin::TrashInfo,
        );
    }

    /// Take `ino` (and everything inside it) out of the tree
    fn forget(&mut self, ino: u64) {
        if let Some((parent, name)) = self.inodes.places.get(&ino)
            && let Some(Kind::Dir(c)) = self.tree.nodes.get_mut(parent).map(|n| &mut n.kind)
            && c.get(name) == Some(&ino)
        {
            c.remove(name);
        }
        let mut stack = vec![ino];
        while let Some(i) = stack.pop() {
            self.tree.origins.remove(&i);
            self.tree.numbered.remove(&i);
            if let Some(Node { kind: Kind::Dir(c), .. }) = self.tree.nodes.remove(&i) {
                stack.extend(c.values());
            }
        }
    }

    /// The trash's `files` and `info` folders
    fn trash_dirs(&self) -> Option<(u64, u64)> {
        let child = |dir: u64, name: &str| match self.tree.nodes.get(&dir).map(|n| &n.kind) {
            Some(Kind::Dir(c)) => c.get(name).copied(),
            _ => None,
        };
        let root = child(ROOT_INO, &trash_dir_name())?;
        Some((child(root, "files")?, child(root, "info")?))
    }

    /// `trash[key][removed]` is gone: those after it are one position
    /// further up
    fn move_up(&mut self, key: &str, removed: usize) -> bool {
        let Some((files, _)) = self.trash_dirs() else { return false };
        let Tree { nodes, origins, .. } = &mut self.tree;
        let inside = |nodes: &HashMap<u64, Node>, ino: u64| -> Vec<u64> {
            match nodes.get(&ino).map(|n| &n.kind) {
                Some(Kind::Dir(c)) => c.values().copied().collect(),
                _ => Vec::new(),
            }
        };
        for item in inside(nodes, files) {
            match origins.get_mut(&item) {
                Some(Origin::TrashItem { key: k, idx, .. }) if k == key && *idx > removed => *idx -= 1,
                _ => continue,
            }
            let mut stack = inside(nodes, item);
            while let Some(i) = stack.pop() {
                if let Some(Origin::Folder { space: Space::Trash { idx, .. }, .. } | Origin::Entry { space: Space::Trash { idx, .. }, .. }) =
                    origins.get_mut(&i)
                {
                    *idx -= 1;
                }
                stack.extend(inside(nodes, i));
            }
        }
        true
    }

    /// The fingerprint of `trash[key][idx]` has changed
    fn identify_again(&mut self, key: &str, idx: usize, data: &DriveData) -> bool {
        let element = data.drive.get("trash").and_then(|t| t.get(key)?.get(idx)?.get("element"));
        let (Some(new), Some((files, _))) = (element.map(fingerprint), self.trash_dirs()) else { return false };
        let Tree { nodes, origins, .. } = &mut self.tree;
        let Some(Kind::Dir(trashed)) = nodes.get(&files).map(|n| &n.kind) else { return false };
        for ino in trashed.values() {
            match origins.get_mut(ino) {
                Some(Origin::TrashItem { key: k, idx: i, fingerprint, .. }) if k == key && *i == idx => {
                    *fingerprint = new;
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    /// See `Touch`. False if only building the whole tree again gives the
    /// right result
    fn touch(&mut self, touch: &Touch, data: &DriveData) -> bool {
        let numbered = |b: &Self, ino: &u64| b.inodes.places.get(ino).is_some_and(|(dir, _)| b.tree.numbered.contains(dir));
        match touch {
            Touch::Gone { ino } => {
                // Others in the folder may get a different number now
                if numbered(self, ino) {
                    return false;
                }
                let inside = match self.tree.origins.get(ino) {
                    Some(Origin::Folder { space: s @ Space::Trash { .. }, .. } | Origin::Entry { space: s @ Space::Trash { .. }, .. }) => {
                        Some(s.clone())
                    }
                    _ => None,
                };
                self.forget(*ino);
                // A deleted folder is known by its contents, which changed
                match inside {
                    Some(Space::Trash { key, idx }) => self.identify_again(&key, idx, data),
                    _ => true,
                }
            }
            Touch::Moved { ino, parent, name } => {
                self.inodes.reassign(*ino, *parent, name);
                true
            }
            Touch::At { parent, key, id } => {
                let Some((space, path)) = self.tree.origins.get(parent).and_then(Origin::folder) else {
                    return false;
                };
                let Some((ctx, folder)) = FolderCtx::of(data, &space).zip(data.folder(&space, &path)) else {
                    return false;
                };
                let Some(el) = folder.get(key) else { return false };
                if id.is_some() && entry_id(el) != *id {
                    return false;
                }
                let at = match self.tree.origins.get(parent) {
                    Some(Origin::Folder { path, .. }) => path.clone(),
                    _ => Arc::new(path),
                };
                self.place(key, el, *parent, &ctx, data, &space, &at);
                !self.tree.numbered.contains(parent)
            }
            Touch::Trashed { key } => {
                let list = data.drive.get("trash").and_then(|t| t.get(key)).and_then(Value::as_array);
                let (Some((files, info)), Some(list)) = (self.trash_dirs(), list) else {
                    return false;
                };
                let Some(entry) = list.last() else { return false };
                self.add_trashed(files, info, key, list.len() - 1, entry, data);
                true
            }
            Touch::Untrashed { ino } => {
                let Some(Origin::TrashItem { key, idx, .. }) = self.tree.origins.get(ino).cloned() else {
                    return false;
                };
                let record = self.inodes.places.get(ino).map(|(_, name)| format!("{name}.trashinfo"));
                let record = self.trash_dirs().zip(record).and_then(|((_, info), r)| {
                    match self.tree.nodes.get(&info).map(|n| &n.kind) {
                        Some(Kind::Dir(c)) => c.get(r.as_str()).copied(),
                        _ => None,
                    }
                });
                self.forget(*ino);
                if let Some(r) = record {
                    self.forget(r);
                }
                // Others deleted under the same name move up
                let left = data.drive.get("trash").and_then(|t| t.get(&key)).and_then(Value::as_array).map_or(0, Vec::len);
                self.inodes.trash_names.remove(&(key.clone(), idx));
                for i in idx..left {
                    if let Some(name) = self.inodes.trash_names.remove(&(key.clone(), i + 1)) {
                        self.inodes.trash_names.insert((key.clone(), i), name);
                    }
                }
                idx >= left || self.move_up(&key, idx)
            }
        }
    }
}

/// What a change did, so the tree can follow without being built again (a
/// drive may hold tens of thousands of files). Applied in order, once the
/// document has the change
#[derive(Debug, Clone)]
pub enum Touch {
    /// No longer where it was
    Gone { ino: u64 },
    /// Is (or will be) `name` in folder `parent`; see `InodeMap::reassign`
    Moved { ino: u64, parent: u64, name: String },
    /// Folder `parent` has something new as `key`: entry `id`, or a folder
    At { parent: u64, key: String, id: Option<String> },
    /// The newest thing in the trash under `key`
    Trashed { key: String },
    /// Taken out of the trash (restored, or deleted for good)
    Untrashed { ino: u64 },
}

/// The id in a folder's entry (a key of `filesData`, `static` or
/// `sharedFolders`)
fn entry_id(el: &Value) -> Option<String> {
    match el {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

impl DriveData<'_> {
    /// The JSON object of a folder
    fn folder(&self, space: &Space, path: &[String]) -> Option<&Map<String, Value>> {
        let root = match space {
            Space::Main => self.drive.get("root")?,
            Space::Shared(id) => self.shared.get(id)?.0.get("root")?,
            Space::Trash { key, idx } => self.drive.get("trash")?.get(key)?.get(*idx)?.get("element")?,
        };
        path.iter().try_fold(root, |f, k| f.get(k))?.as_object()
    }
}

/// Follow a change in `tree` (see `Touch`). False if the tree has to be
/// built again instead (it may be incomplete then)
pub fn touch_tree(info: &ServerInfo, inodes: &mut InodeMap, data: &DriveData, tree: &mut Tree, touches: &[Touch]) -> bool {
    let mut b = Builder {
        info,
        now: SystemTime::now(),
        inodes,
        tree: std::mem::take(tree),
        repeated: HashMap::new(),
    };
    let mut touches = touches.iter();
    let ok = touches.by_ref().all(|t| b.touch(t, data));
    // Even then, what was moved keeps its inode (the kernel, and files still
    // to be saved, know it by that)
    for t in touches {
        if let Touch::Moved { ino, parent, name } = t {
            b.inodes.reassign(*ino, *parent, name);
        }
    }
    *tree = b.tree;
    ok
}

struct FolderCtx<'a> {
    files: Option<&'a Map<String, Value>>,
    statics: Option<&'a Map<String, Value>>,
    shared_meta: Option<&'a Map<String, Value>>,
    secondary: Option<String>,
    top_level: bool,
}

impl<'a> FolderCtx<'a> {
    /// Where the files in `space` are described
    fn of(data: &'a DriveData, space: &Space) -> Option<FolderCtx<'a>> {
        let object = |doc: &'a Value, k: &str| doc.get(k).and_then(|f| f.as_object());
        Some(match space {
            Space::Main => FolderCtx {
                files: object(data.drive, "filesData"),
                statics: object(data.drive, "static"),
                shared_meta: object(data.drive, "sharedFolders"),
                secondary: None,
                top_level: true,
            },
            Space::Shared(id) => {
                let (doc, keys) = data.shared.get(id)?;
                FolderCtx {
                    files: object(doc, "filesData"),
                    statics: object(doc, "static"),
                    shared_meta: None,
                    secondary: keys.secondary_key.clone(),
                    top_level: false,
                }
            }
            // Folders in the trash are browsable, but shared folders aren't
            // opened inside them
            Space::Trash { .. } => FolderCtx {
                files: object(data.drive, "filesData"),
                statics: object(data.drive, "static"),
                shared_meta: None,
                secondary: None,
                top_level: false,
            },
        })
    }
}

pub fn build_tree(info: &ServerInfo, inodes: &mut InodeMap, data: &DriveData) -> Tree {
    let mut b = Builder {
        info,
        now: SystemTime::now(),
        inodes,
        tree: Tree::default(),
        repeated: HashMap::new(),
    };
    b.tree.nodes.insert(
        ROOT_INO,
        Node::new(Kind::Dir(Children::new()), *b.inodes.seen.entry(ROOT_INO).or_insert(b.now)),
    );
    b.tree.origins.insert(
        ROOT_INO,
        Origin::Folder {
            space: Space::Main,
            path: Arc::default(),
        },
    );
    if let Some((ctx, root)) = FolderCtx::of(data, &Space::Main).zip(data.folder(&Space::Main, &[])) {
        b.walk(root, ROOT_INO, &ctx, data, &Space::Main, &Arc::default());
    }
    b.add_trash(data);
    b.tree
}

/// Keys for a drive/shared-folder hash
pub fn drive_keys(user_hash: &str, password: Option<&str>) -> Result<ChannelKeys> {
    hash::channel_secrets(user_hash, password).context("invalid drive hash")
}

pub fn require_object(v: Option<Value>) -> Result<Value> {
    match v {
        Some(v @ Value::Object(_)) => Ok(v),
        _ => Err(anyhow!(
            "drive is empty or could not be decoded (wrong key?)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{b64_encode, b64_encode_safe, blob_nonce, sha512};
    use crypto_secretbox::XSalsa20Poly1305;
    use crypto_secretbox::aead::{Aead, KeyInit};
    use ed25519_dalek::{Signer, SigningKey};

    /// chainpad-crypto `createEncryptor(keys).encrypt`, given the edit key string
    fn encrypt_msg(edit_key: &str, plain: &str) -> String {
        let seed = crypto::b64_decode(edit_key).unwrap();
        let h = sha512(&seed);
        let sk = SigningKey::from_bytes(&h[..32].try_into().unwrap());
        let keys = crypto::edit_cryptor2(edit_key, None).unwrap();
        let nonce = blob_nonce(42);
        let boxed = XSalsa20Poly1305::new((&keys.crypt_key).into())
            .encrypt(&nonce.into(), plain.as_bytes())
            .unwrap();
        let inner = format!("{}|{}", b64_encode(&nonce), b64_encode(&boxed));
        let mut signed = sk.sign(inner.as_bytes()).to_bytes().to_vec();
        signed.extend_from_slice(inner.as_bytes());
        b64_encode(&signed)
    }

    fn checkpoint(doc: &str) -> String {
        serde_json::to_string(&serde_json::json!([
            4,
            [[0, 0, doc], crate::crypto::sha256_hex(b"")],
            "00"
        ]))
        .unwrap()
    }

    fn info() -> ServerInfo {
        ServerInfo {
            origin: "https://cp.test".into(),
            ws_url: "wss://cp.test/ws".into(),
            file_host: "https://files.cp.test".into(),
            max_upload: 1 << 20,
        }
    }

    #[test]
    fn drive_to_tree() {
        let drive_key = b64_encode_safe(&[1u8; 18]);
        let sf_key = b64_encode_safe(&[2u8; 18]);
        let file_key = b64_encode_safe(&[3u8; 18]);
        let fkeys = crypto::file_cryptor2(&file_key, None).unwrap();

        let drive_doc = serde_json::json!({
            "drive": {
                "root": {
                    "Work": { "a": 1, "meta": {"metadata": true, "color": "red"} },
                    "b": 2,
                    "c": 3,
                    "s": 9
                },
                "trash": { "old.pdf": [{ "element": 1, "path": ["root"] }] },
                "filesData": {
                    "1": { "href": format!("/file/#/2/file/{file_key}/"), "title": "report.pdf", "ctime": 1700000000000u64 },
                    "2": { "href": "/pad/#/2/pad/edit/AAAAAAAAAAAAAAAAAAAAAAAA/", "title": "Notes/ideas" },
                    "3": { "href": "https://evil.example/pad/#/2/x", "title": "should be skipped" }
                },
                "sharedFolders": {
                    "9": { "href": format!("/drive/#/2/drive/edit/{sf_key}/"), "lastTitle": "Team" }
                }
            }
        })
        .to_string();
        let sf_doc = serde_json::json!({
            "metadata": {"title": "Team stuff"},
            "root": { "x": 5 },
            "filesData": { "5": { "href": format!("/file/#/2/file/{file_key}/"), "title": "report.pdf" } }
        })
        .to_string();

        let mut drive = Channel::new(crypto::edit_cryptor2(&drive_key, None).unwrap());
        assert!(drive.push_encrypted(
            &format!(
                "cp|abc|{}",
                encrypt_msg(&drive_key, &checkpoint(&drive_doc))
            ),
            true
        ));
        let mut sf = Channel::new(crypto::edit_cryptor2(&sf_key, None).unwrap());
        assert!(sf.push_encrypted(&encrypt_msg(&sf_key, &checkpoint(&sf_doc)), true));

        // A live message signed with the wrong key must be rejected
        let forged = encrypt_msg(&sf_key, &checkpoint("{}"));
        assert!(!drive.push_encrypted(&forged, false));

        let doc = drive.chain.json().unwrap();
        let refs = shared_folder_refs(drive_of(&doc));
        assert_eq!(refs.len(), 1);
        let mut shared = HashMap::new();
        shared.insert("9".to_string(), (sf.chain.json().unwrap(), sf.keys.clone()));
        let mut inodes = InodeMap::default();
        let tree = build_tree(
            &info(),
            &mut inodes,
            &DriveData {
                drive: drive_of(&doc),
                shared: &shared.iter().map(|(k, (v, c))| (k.clone(), (v, c))).collect(),
            },
        );

        let Kind::Dir(root) = &tree.nodes[&ROOT_INO].kind else {
            panic!()
        };
        let names: Vec<_> = root.keys().cloned().collect();
        assert_eq!(names.iter().map(|n| &**n).collect::<Vec<_>>(), [trash_dir_name().as_str(), "Notes_ideas (pad).html", "Team stuff", "Work"]);
        let Kind::Dir(work) = &tree.nodes[&root["Work"]].kind else {
            panic!()
        };
        assert_eq!(work.keys().map(|n| &**n).collect::<Vec<_>>(), ["report.pdf"]);
        match &tree.nodes[&work["report.pdf"]].kind {
            Kind::Blob(b) => {
                assert_eq!(
                    b.url.to_string(),
                    format!(
                        "https://files.cp.test/blob/{}/{}",
                        &fkeys.channel[..2],
                        fkeys.channel
                    )
                );
                assert_eq!(b.key, fkeys.crypt_key);
            }
            _ => panic!(),
        }
        match &tree.nodes[&root["Notes_ideas (pad).html"]].kind {
            Kind::Text(t) => {
                assert!(String::from_utf8_lossy(t).contains("https://cp.test/pad/#/2/pad/edit/"))
            }
            _ => panic!(),
        }
        let Kind::Dir(team) = &tree.nodes[&root["Team stuff"]].kind else {
            panic!()
        };
        assert!(team.contains_key("report.pdf"));
        // What Files would count: Work, Work/report.pdf, the pad, Team
        // stuff and its report.pdf; and the file in the trash
        let Kind::Dir(trash) = &tree.nodes[&root[trash_dir_name().as_str()]].kind else {
            panic!()
        };
        let Kind::Dir(trashed) = &tree.nodes[&trash["files"]].kind else {
            panic!()
        };
        assert_eq!(trashed.keys().map(|n| &**n).collect::<Vec<_>>(), ["report.pdf"]);
        assert_eq!(tree.item_counts(), ItemCounts { drive: 5, trash: 1 });

        // Inodes are stable across rebuilds
        let tree2 = build_tree(
            &info(),
            &mut inodes,
            &DriveData {
                drive: drive_of(&doc),
                shared: &shared.iter().map(|(k, (v, c))| (k.clone(), (v, c))).collect(),
            },
        );
        let Kind::Dir(root2) = &tree2.nodes[&ROOT_INO].kind else {
            panic!()
        };
        assert_eq!(root, root2);
    }

    #[test]
    fn names_are_sanitized_and_unique() {
        assert_eq!(sanitize("a/b"), "a_b");
        assert_eq!(sanitize(".."), "_");
        assert_eq!(sanitize("x\u{0}y\n"), "xy");
        assert!(sanitize(&"é".repeat(300)).len() <= MAX_NAME);

        // Thousands of files of the same name are no problem either
        let mut inodes = InodeMap::default();
        let n = 20_000;
        let root: Map<String, Value> = (0..n).map(|i| (format!("k{i:06}"), Value::from(i))).collect();
        let files: Map<String, Value> = (0..n)
            .map(|i| (i.to_string(), serde_json::json!({"href": "/file/#/2/file/AAAAAAAAAAAAAAAAAAAAAAAA/", "title": "f.txt"})))
            .collect();
        let doc = serde_json::json!({"root": root, "filesData": files});
        let data = DriveData {
            drive: &doc,
            shared: &HashMap::new(),
        };
        let t = std::time::Instant::now();
        let tree = build_tree(&info(), &mut inodes, &data);
        assert!(t.elapsed() < Duration::from_secs(5));
        let names = tree.children(ROOT_INO).unwrap();
        assert_eq!(names.len(), n + 1);
        assert!(names.contains_key("f.txt") && names.contains_key("f (2).txt") && names.contains_key("f (20000).txt"));
        assert!(tree.numbered.contains(&ROOT_INO));
    }

    /// What's predicted for a file's metadata is what's uploaded
    #[test]
    fn metadata_length_is_predicted() {
        let entry = crate::edit::file_entry("/file/#/2/file/x/", "c", "Ünï \"q\"\n.txt", "text/plain", "OWNER=");
        let json = crate::upload::metadata("Ünï \"q\"\n.txt", "text/plain", "OWNER=");
        let uploaded = crypto::encrypt_file_metadata(&json, &[1; 32]).unwrap();
        assert_eq!(metadata_len(&entry) as usize, uploaded.len() - 2);
    }
}
