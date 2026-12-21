//! Changes to a drive document, made the way CryptPad's web client makes
//! them (`user-object.js`, `user-object-setter.js`)
//!
//! Every change is a function that is safe to run again on a newer version
//! of the document: if what it does is already done (or the item is gone),
//! it leaves the document as it is. That's how concurrent edits from a
//! browser are handled: the change is simply re-applied on top of theirs

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::drive::Space;

/// A change to one drive document
pub type Change = Arc<dyn Fn(&mut Value) -> Result<()> + Send + Sync>;

/// An error the file system reports to programs (`libc::E*`)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Errno(pub i32);

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", std::io::Error::from_raw_os_error(self.0))
    }
}

impl std::error::Error for Errno {}

fn errno(e: i32) -> anyhow::Error {
    Errno(e).into()
}

/// The object holding the drive's tree, files and trash: `drive` in the
/// user's own document, the document itself for a shared folder
fn drive_mut<'a>(doc: &'a mut Value, space: &Space) -> Result<&'a mut Map<String, Value>> {
    let d = match space {
        Space::Main | Space::Trash { .. } => doc.get_mut("drive"),
        Space::Shared(_) => Some(doc),
    };
    d.and_then(Value::as_object_mut).ok_or_else(|| errno(libc::EIO))
}

/// The folder at `path` in `space`'s tree (inside a deleted folder for
/// `Space::Trash`)
fn folder_in<'a>(drive: &'a mut Map<String, Value>, space: &Space, path: &[String]) -> Option<&'a mut Map<String, Value>> {
    let mut cur = match space {
        Space::Trash { key, idx } => drive
            .get_mut("trash")?
            .get_mut(key)?
            .get_mut(*idx)?
            .get_mut("element")?
            .as_object_mut()?,
        _ => drive.get_mut("root")?.as_object_mut()?,
    };
    for k in path {
        cur = cur.get_mut(k)?.as_object_mut()?;
    }
    Some(cur)
}

/// A random 32-hex key, as `Hash.createChannelId()` makes for file entries
pub fn random_key() -> String {
    let b: [u8; 16] = crate::crypto::random_bytes().unwrap_or_else(|_| {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        t.to_le_bytes()
    });
    hex::encode(b)
}

/// Create folder `name` in `parent`
pub fn mkdir(space: Space, parent: Vec<String>, name: String) -> Change {
    Arc::new(move |doc| {
        let drive = drive_mut(doc, &space)?;
        let folder = folder_in(drive, &space, &parent).ok_or_else(|| errno(libc::ENOENT))?;
        match folder.get(&name) {
            Some(Value::Object(_)) => Ok(()),
            Some(_) => Err(errno(libc::EEXIST)),
            None => {
                folder.insert(name.clone(), json!({}));
                Ok(())
            }
        }
    })
}

/// Delete `key` from folder `parent`: into CryptPad's trash in the user's
/// own drive (restorable from the browser), for good in a shared folder
/// (which has no trash, as in the web client)
pub fn remove(space: Space, parent: Vec<String>, key: String) -> Change {
    Arc::new(move |doc| {
        let drive = drive_mut(doc, &space)?;
        let Some(element) = folder_in(drive, &space, &parent).and_then(|f| f.remove(&key)) else {
            return Ok(()); // already gone
        };
        match space {
            Space::Main => {
                // `pushToTrash`: trash[name] is a list of {element, path},
                // path being the parent folder's path from "root"
                let mut path = vec![Value::String("root".into())];
                path.extend(parent.iter().cloned().map(Value::String));
                let trash = drive
                    .entry("trash")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or_else(|| errno(libc::EIO))?;
                let list = trash.entry(key.clone()).or_insert_with(|| json!([]));
                let list = list.as_array_mut().ok_or_else(|| errno(libc::EIO))?;
                list.push(json!({ "element": element, "path": path }));
            }
            // In a shared folder, or inside something already in the trash
            Space::Shared(_) | Space::Trash { .. } => forget_unreferenced(drive, &element),
        }
        Ok(())
    })
}

/// `checkDeletedFiles`, for what `removed` referred to: drop its file data
/// if nothing else (tree, trash, templates) refers to it any more. Other
/// unreferenced data is left alone (the web client repairs that itself)
fn forget_unreferenced(drive: &mut Map<String, Value>, removed: &Value) {
    let mut gone = ids_in(removed);
    for k in ["root", "trash", "template"] {
        if let Some(v) = drive.get(k) {
            forget_used(v, &mut gone);
        }
    }
    for k in ["filesData", "static"] {
        if let Some(Value::Object(m)) = drive.get_mut(k) {
            for id in &gone {
                m.remove(id);
            }
        }
    }
}

/// Everything in `v` that may be the id of a file
fn ids_in(v: &Value) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        match v {
            Value::Number(n) => {
                out.insert(n.to_string());
            }
            Value::String(s) => {
                out.insert(s.clone());
            }
            Value::Array(a) => stack.extend(a),
            Value::Object(o) => stack.extend(o.values()),
            _ => {}
        }
    }
    out
}

/// Take the ids that `v` refers to out of `ids`
fn forget_used(v: &Value, ids: &mut HashSet<String>) {
    // Nearly all ids in a drive are numbers, and there may be very many:
    // compared as such
    let numbers: HashSet<u64> = ids.iter().filter_map(|i| i.parse().ok()).collect();
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        if ids.is_empty() {
            return;
        }
        match v {
            Value::Number(n) => match n.as_u64() {
                Some(u) if !numbers.contains(&u) => {}
                _ => {
                    ids.remove(&n.to_string());
                }
            },
            Value::String(s) => {
                ids.remove(s);
            }
            Value::Array(a) => stack.extend(a),
            Value::Object(o) => stack.extend(o.values()),
            _ => {}
        }
    }
}

/// Move `key` from folder `from` to folder `to`, where it is stored as
/// `new_key`. Folders are keyed by their name; a file entry keeps its key
/// unless that's taken there (then it gets a new random one)
pub fn move_to(space: Space, from: Vec<String>, key: String, to: Vec<String>, new_key: String, is_folder: bool) -> Change {
    let spare = random_key();
    Arc::new(move |doc| {
        let drive = drive_mut(doc, &space)?;
        let Some(element) = folder_in(drive, &space, &from).and_then(|f| f.get(&key)).cloned() else {
            return Ok(()); // already moved (or gone)
        };
        let target = folder_in(drive, &space, &to).ok_or_else(|| errno(libc::ENOENT))?;
        let mut new_key = new_key.clone();
        match target.get(&new_key) {
            Some(_) if is_folder => return Err(errno(libc::EEXIST)),
            Some(existing) if existing != &element => new_key = spare.clone(),
            _ => {}
        }
        target.insert(new_key, element);
        if let Some(f) = folder_in(drive, &space, &from) {
            f.remove(&key);
        }
        Ok(())
    })
}

/// Give a file, document or link a new name (`filename` / a link's `name`;
/// the web client's `rename`)
pub fn rename_entry(space: Space, id: String, link: bool, name: String) -> Change {
    Arc::new(move |doc| {
        let drive = drive_mut(doc, &space)?;
        let table = if link { "static" } else { "filesData" };
        let Some(data) = drive
            .get_mut(table)
            .and_then(|t| t.get_mut(&id))
            .and_then(Value::as_object_mut)
        else {
            return Err(errno(libc::ENOENT));
        };
        let field = if link { "name" } else { "filename" };
        data.insert(field.into(), Value::String(name.clone()));
        Ok(())
    })
}

/// A new id for `filesData` (`Util.createRandomInteger()`)
pub fn random_id() -> u64 {
    let b: [u8; 8] = crate::crypto::random_bytes().unwrap_or_default();
    u64::from_le_bytes(b) % ((1 << 53) - 1)
}

/// The `filesData` entry the web client writes for an uploaded file
pub fn file_entry(href: &str, channel: &str, name: &str, mime: &str, owner: &str) -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    json!({
        "href": href,
        "atime": now,
        "ctime": now,
        "title": name,
        "channel": channel,
        "owners": [owner],
        "fileType": mime,
    })
}

/// Add an uploaded file to folder `parent`, as entry `id` under `key` (a
/// new `random_key`)
pub fn add_file(space: Space, parent: Vec<String>, key: String, id: u64, entry: Value) -> Change {
    Arc::new(move |doc| {
        let drive = drive_mut(doc, &space)?;
        let id_key = id.to_string();
        if drive.get("filesData").is_some_and(|f| f.get(&id_key).is_some()) {
            return Ok(()); // added already
        }
        let folder = folder_in(drive, &space, &parent).ok_or_else(|| errno(libc::ENOENT))?;
        folder.insert(key.clone(), json!(id));
        drive
            .entry("filesData")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| errno(libc::EIO))?
            .insert(id_key, entry.clone());
        Ok(())
    })
}

/// Point file entry `id` at a new upload (a saved change): it keeps its
/// place, name and id
pub fn replace_file(space: Space, id: String, href: String, channel: String, mime: String) -> Change {
    Arc::new(move |doc| {
        let drive = drive_mut(doc, &space)?;
        let Some(data) = drive
            .get_mut("filesData")
            .and_then(|t| t.get_mut(&id))
            .and_then(Value::as_object_mut)
        else {
            return Err(errno(libc::ENOENT));
        };
        if data.get("href").and_then(Value::as_str) == Some(href.as_str()) {
            return Ok(());
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        data.insert("href".into(), json!(href));
        data.insert("channel".into(), json!(channel));
        data.insert("fileType".into(), json!(mime));
        data.insert("atime".into(), json!(now));
        Ok(())
    })
}

/// The channels of the files `element` refers to, from `filesData`
fn channels_of(drive: &Map<String, Value>, element: &Value) -> Vec<String> {
    let files = drive.get("filesData").and_then(Value::as_object);
    ids_in(element)
        .iter()
        .filter_map(|id| files?.get(id)?.get("channel")?.as_str().map(str::to_string))
        .collect()
}

/// Take the trash element `drive.trash[key][...]` with this fingerprint
/// out of the trash (`None` if it's no longer there)
fn take_from_trash(drive: &mut Map<String, Value>, key: &str, idx: usize, fingerprint: &str) -> Option<Value> {
    let trash = drive.get_mut("trash")?.as_object_mut()?;
    let list = trash.get_mut(key)?.as_array_mut()?;
    let is_it = |e: &Value| e.get("element").is_some_and(|el| crate::drive::fingerprint(el) == fingerprint);
    // Where it was, unless that has changed
    let at = match list.get(idx) {
        Some(e) if is_it(e) => idx,
        _ => list.iter().position(is_it)?,
    };
    let entry = list.remove(at);
    if list.is_empty() {
        trash.remove(key);
    }
    entry.get("element").cloned()
}

/// Delete something in the trash for good (emptying the trash in the web
/// client): its file data goes if nothing else refers to it. The channels
/// of the files it held are put in `released`, to be unpinned
pub fn purge(key: String, idx: usize, fingerprint: String, released: Arc<std::sync::Mutex<Vec<String>>>) -> Change {
    Arc::new(move |doc| {
        let drive = drive_mut(doc, &Space::Main)?;
        let Some(element) = take_from_trash(drive, &key, idx, &fingerprint) else {
            return Ok(()); // gone already
        };
        let before = channels_of(drive, &element);
        forget_unreferenced(drive, &element);
        // Only what's no longer in the drive at all
        let mut gone: HashSet<String> = before.into_iter().collect();
        if let Some(files) = drive.get("filesData").and_then(Value::as_object) {
            for c in files.values().filter_map(|e| e.get("channel")?.as_str()) {
                if gone.contains(c) {
                    gone.remove(c);
                }
            }
        }
        *released.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = gone.into_iter().collect();
        Ok(())
    })
}

/// Restore something from the trash into folder `to` of the user's drive,
/// as `name` for a folder (a file keeps its key unless taken)
pub fn restore(key: String, idx: usize, fingerprint: String, to: Vec<String>, name: String, is_folder: bool) -> Change {
    let spare = random_key();
    Arc::new(move |doc| {
        let drive = drive_mut(doc, &Space::Main)?;
        let in_trash = drive
            .get("trash")
            .and_then(|t| t.get(&key))
            .and_then(Value::as_array)
            .is_some_and(|l| {
                l.iter()
                    .any(|e| e.get("element").is_some_and(|el| crate::drive::fingerprint(el) == fingerprint))
            });
        if !in_trash {
            return Ok(()); // restored already
        }
        // The target must be there (and free) before anything is taken out
        let target = folder_in(drive, &Space::Main, &to).ok_or_else(|| errno(libc::ENOENT))?;
        if is_folder && target.contains_key(&name) {
            return Err(errno(libc::EEXIST));
        }
        let Some(element) = take_from_trash(drive, &key, idx, &fingerprint) else {
            return Ok(());
        };
        let target = folder_in(drive, &Space::Main, &to).ok_or_else(|| errno(libc::ENOENT))?;
        let mut new_key = if is_folder { name.clone() } else { key.clone() };
        if !is_folder && target.contains_key(&new_key) {
            new_key = spare.clone();
        }
        target.insert(new_key, element);
        Ok(())
    })
}

/// Several changes to the same document as one
pub fn all(changes: Vec<Change>) -> Change {
    Arc::new(move |doc| changes.iter().try_for_each(|c| c(doc)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> Value {
        json!({"drive": {
            "root": {"A": {"f1": 11}, "B": {}, "k2": 22},
            "filesData": {"11": {"href": "/file/#/2/file/x/", "title": "a.txt"}, "22": {"href": "/pad/#/2/pad/edit/y/", "title": "Pad"}},
            "trash": {}
        }})
    }

    #[test]
    fn mkdir_and_trash_are_idempotent() {
        let mut d = doc();
        let c = mkdir(Space::Main, vec!["A".into()], "New".into());
        c(&mut d).unwrap();
        c(&mut d).unwrap();
        assert_eq!(d["drive"]["root"]["A"]["New"], json!({}));

        let r = remove(Space::Main, vec!["A".into()], "f1".into());
        r(&mut d).unwrap();
        r(&mut d).unwrap();
        assert!(d["drive"]["root"]["A"].get("f1").is_none());
        assert_eq!(d["drive"]["trash"]["f1"], json!([{"element": 11, "path": ["root", "A"]}]));
        // The data stays, as the trash still refers to it
        assert!(d["drive"]["filesData"].get("11").is_some());
    }

    #[test]
    fn moves_and_renames() {
        let mut d = doc();
        let m = move_to(Space::Main, vec![], "A".into(), vec!["B".into()], "A2".into(), true);
        m(&mut d).unwrap();
        m(&mut d).unwrap();
        assert_eq!(d["drive"]["root"]["B"]["A2"], json!({"f1": 11}));
        assert!(d["drive"]["root"].get("A").is_none());

        rename_entry(Space::Main, "22".into(), false, "Notes".into())(&mut d).unwrap();
        assert_eq!(d["drive"]["filesData"]["22"]["filename"], "Notes");

        // A folder can't replace another
        let clash = move_to(Space::Main, vec!["B".into()], "A2".into(), vec![], "B".into(), true);
        assert_eq!(clash(&mut d).unwrap_err().downcast_ref::<Errno>(), Some(&Errno(libc::EEXIST)));
    }

    #[test]
    fn trash_restore_and_purge() {
        let mut d = doc();
        remove(Space::Main, vec!["A".into()], "f1".into())(&mut d).unwrap();
        remove(Space::Main, vec![], "B".into())(&mut d).unwrap();
        let fp = crate::drive::fingerprint(&json!(11));
        restore("f1".into(), 0, fp.clone(), vec![], "a.txt".into(), false)(&mut d).unwrap();
        restore("f1".into(), 0, fp, vec![], "a.txt".into(), false)(&mut d).unwrap();
        assert_eq!(d["drive"]["root"]["f1"], json!(11));
        assert!(d["drive"]["trash"].get("f1").is_none());

        // A wrong fingerprint touches nothing
        let released = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        purge("B".into(), 0, "nope".into(), released.clone())(&mut d).unwrap();
        assert!(d["drive"]["trash"].get("B").is_some());
        purge("B".into(), 0, crate::drive::fingerprint(&json!({})), released)(&mut d).unwrap();
        assert!(d["drive"]["trash"].get("B").is_none());

        // Deleting inside a trashed folder is for good
        let mut d = doc();
        remove(Space::Main, vec![], "A".into())(&mut d).unwrap();
        remove(Space::Trash { key: "A".into(), idx: 0 }, vec![], "f1".into())(&mut d).unwrap();
        assert_eq!(d["drive"]["trash"]["A"][0]["element"], json!({}));
        assert!(d["drive"]["filesData"].get("11").is_none());
    }

    #[test]
    fn shared_folder_delete_forgets_data() {
        let mut d = json!({"root": {"x": 5}, "filesData": {"5": {"href": "h"}, "6": {"href": "orphan"}}});
        remove(Space::Shared("1".into()), vec![], "x".into())(&mut d).unwrap();
        assert_eq!(d["filesData"], json!({"6": {"href": "orphan"}}));
    }
}
