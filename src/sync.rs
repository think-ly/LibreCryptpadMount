//! Keeps an up-to-date copy of the user's drive (and shared folders) by
//! following their channels over the websocket, and sends changes
//!
//! Changes made here are *write-behind*: `accept` applies one to our view of
//! the document at once, so programs never wait for the network, and it's
//! sent with the next patch (`begin_commit`), together with everything else
//! made in the meantime. Until the server has it, a change is `pending`: if
//! others edit at the same moment, or the connection drops, it's re-applied
//! on top of the new version (changes are safe to repeat)

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

use crate::crypto::ChannelKeys;
use crate::drive::{self, Channel, DriveData, InodeMap, Space, Touch, Tree};
use crate::edit::{Change, Errno};
use crate::hash;
use crate::netflux::{Client, Event};
use crate::server::ServerInfo;

/// Told how a change ended: once the server has it, or it had to be dropped
pub type Done = oneshot::Sender<Result<()>>;

/// A change of ours, until it's certain to stay
struct Made {
    change: Change,
    done: Option<Done>,
    /// The messages that carried it (more than one, if somebody else's took
    /// the place of the first)
    sent: Vec<String>,
    /// One of those is part of the current version
    included: bool,
}

/// After this many more messages, a change can't be overtaken any more by
/// someone else's (who hadn't seen it yet)
const SETTLED_AFTER: u64 = 12;

/// Somebody else's message that can take the place of ours was sent before
/// they saw it, so it's here soon after: within this time if others are
/// active (seen during `ACTIVE`), else in all likelihood there is none
const SETTLING: Duration = Duration::from_secs(5);
const SETTLING_ALONE: Duration = Duration::from_millis(1500);
const ACTIVE: Duration = Duration::from_secs(600);

/// A document we follow, and our view of it
struct Followed {
    ch: Channel,
    /// The document with our pending changes
    view: Option<Value>,
    /// The message `view` was made from (empty: make it again)
    base: String,
    /// Whether a version (by its message) is written exactly the way this
    /// program writes, so that changing it can never garble the rest
    /// (checked before the first change to a version we didn't write)
    canonical: Option<(String, bool)>,
    /// Our changes, oldest first: those the server doesn't have yet, and
    /// those it has had for so short that somebody else's message could
    /// still take their place
    made: Vec<Made>,
}

impl Followed {
    fn new(ch: Channel) -> Self {
        Followed {
            ch,
            view: None,
            base: String::new(),
            canonical: None,
            made: Vec::new(),
        }
    }

    /// Changes the server doesn't have
    fn pending(&self) -> usize {
        self.made.iter().filter(|m| !m.included).count()
    }

    /// Find out which of our changes are part of the current version, tell
    /// whoever waits for them, and forget those that are there to stay
    fn settle(&mut self) {
        let chain = &self.ch.chain;
        let mut since: HashMap<&str, Option<u64>> = HashMap::new();
        for hash in self.made.iter().flat_map(|m| &m.sent) {
            since.entry(hash).or_insert_with(|| chain.messages_since(hash));
        }
        let settled: Vec<Option<u64>> = self.made.iter().map(|m| m.sent.iter().filter_map(|h| since[h.as_str()]).max()).collect();
        for (m, since) in self.made.iter_mut().zip(&settled) {
            let was = std::mem::replace(&mut m.included, since.is_some());
            if was && !m.included {
                log::info!("making a change again on top of somebody else's");
            }
            if m.included
                && let Some(done) = m.done.take()
            {
                let _ = done.send(Ok(()));
            }
        }
        let mut settled = settled.into_iter();
        self.made.retain(|_| settled.next().flatten().is_none_or(|n| n < SETTLED_AFTER));
    }

    /// Bring the view in line with the newest version
    fn refresh(&mut self) -> Result<()> {
        if self.view.is_some() && self.base == self.ch.chain.best() {
            return Ok(());
        }
        let doc = self.ch.chain.json().filter(Value::is_object);
        let Some(mut doc) = doc else {
            // The last good view stays (a later version will be fine again)
            bail!("the drive document can't be read right now");
        };
        self.settle();
        self.made.retain_mut(|m| {
            if m.included {
                return true;
            }
            let Err(e) = (m.change)(&mut doc) else { return true };
            log::warn!("a change can't be made any more: {e:#}");
            if let Some(done) = m.done.take() {
                let _ = done.send(Err(e));
            }
            false
        });
        self.view = Some(doc);
        self.base = self.ch.chain.best().to_string();
        Ok(())
    }

    fn is_canonical(&mut self) -> bool {
        let best = self.ch.chain.best();
        match &self.canonical {
            Some((of, ok)) if of == best => *ok,
            _ => {
                let text = self.ch.chain.document();
                let ok = text.as_deref().is_some_and(|text| {
                    serde_json::from_str::<Value>(text)
                        .ok()
                        .and_then(|v| crate::jsjson::sortify(&v))
                        .is_some_and(|s| s == text)
                });
                self.canonical = Some((best.to_string(), ok));
                ok
            }
        }
    }

    fn accept(&mut self, change: Change, done: Option<Done>) -> Result<()> {
        match self.make(&change) {
            Ok(()) => {
                self.made.push(Made {
                    change,
                    done,
                    sent: Vec::new(),
                    included: false,
                });
                Ok(())
            }
            Err(e) => {
                if let Some(done) = done {
                    let _ = done.send(Err(anyhow!("{e:#}")));
                }
                Err(e)
            }
        }
    }

    /// Make a change in our view
    fn make(&mut self, change: &Change) -> Result<()> {
        if self.ch.keys.sign_seed.is_none() {
            return Err(Errno(libc::EROFS).into());
        }
        self.refresh()?;
        if !self.is_canonical() {
            log::error!("not writing: the drive document isn't in the expected format");
            return Err(Errno(libc::EROFS).into());
        }
        let view = self.view.as_mut().ok_or_else(|| anyhow!("the drive isn't loaded"))?;
        if let Err(e) = change(view) {
            // It may have been half made: start from the document again
            self.base.clear();
            self.refresh()?;
            return Err(e);
        }
        Ok(())
    }
}

/// The key doesn't open a drive
#[derive(Debug)]
pub struct WrongKey;

impl std::fmt::Display for WrongKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this does not look like a CryptDrive (wrong key?)")
    }
}

impl std::error::Error for WrongKey {}

/// A patch on its way to the server
pub struct Commit {
    space: Space,
    plain: String,
    /// Resolves once the server has accepted it
    pub accepted: Pin<Box<dyn Future<Output = Result<()>> + Send>>,
}

pub struct DriveSync {
    pub info: ServerInfo,
    drive_keys: ChannelKeys,
    drive: Option<Followed>,
    /// shared folder id → its document
    shared: HashMap<String, Followed>,
    inodes: InodeMap,
    /// Which document the last commit was for
    last_commit: Option<Space>,
    /// When the server last accepted something from us, and when anybody
    /// else last changed something
    accepted_at: Option<Instant>,
    others_at: Option<Instant>,
}

impl DriveSync {
    pub fn new(info: ServerInfo, user_hash: &str) -> Result<Self> {
        Ok(DriveSync {
            info,
            drive_keys: drive::drive_keys(user_hash, None)?,
            drive: None,
            shared: HashMap::new(),
            inodes: InodeMap::default(),
            last_commit: None,
            accepted_at: None,
            others_at: None,
        })
    }

    /// Connect (again), load the drive and every shared folder. Inode
    /// numbers and changes not sent yet are kept, as programs and files
    /// being saved still refer to them
    pub async fn connect(&mut self) -> Result<(Client, UnboundedReceiver<Event>)> {
        let (client, events) = Client::connect(&self.info.ws_url, &self.info.origin).await?;
        let ch = drive::load_channel(&client, self.drive_keys.clone()).await?;
        let doc = drive::require_object(ch.chain.json())?;
        if doc.get("drive").is_none() && doc.get("root").is_none() {
            return Err(WrongKey.into());
        }
        follow_again(&mut self.drive, ch);
        self.drive.as_mut().map(Followed::refresh).transpose()?;
        // Loaded afresh too; what's pending for them is kept
        let known: Vec<String> = self.shared.keys().cloned().collect();
        self.load_shared_folders(&client, &known).await;
        Ok((client, events))
    }

    fn drive_doc(&self) -> Option<&Value> {
        self.drive.as_ref()?.view.as_ref()
    }

    /// Load newly referenced shared folders and forget removed ones
    pub async fn sync_shared_folders(&mut self, client: &Client) {
        self.load_shared_folders(client, &[]).await;
    }

    /// Load shared folders that aren't yet, or are in `again`
    async fn load_shared_folders(&mut self, client: &Client, again: &[String]) {
        let Some(doc) = self.drive_doc() else { return };
        let refs = drive::shared_folder_refs(drive::drive_of(doc));
        let wanted: std::collections::HashSet<_> = refs.iter().map(|r| r.0.clone()).collect();
        self.shared.retain(|id, _| wanted.contains(id));
        let load = refs
            .into_iter()
            .filter(|(id, ..)| again.contains(id) || !self.shared.contains_key(id))
            .filter_map(|(id, h, pw)| match hash::channel_secrets(&h, pw.as_deref()) {
                Ok(keys) => Some(async move { (id, drive::load_channel(client, keys).await) }),
                Err(e) => {
                    log::warn!("skipping a shared folder: {e:#}");
                    None
                }
            });
        for (id, res) in futures_util::future::join_all(load).await {
            match res {
                Ok(ch) => {
                    let mut f = self.shared.remove(&id);
                    follow_again(&mut f, ch);
                    if let Some(mut f) = f {
                        if let Err(e) = f.refresh() {
                            log::warn!("could not read a shared folder: {e:#}");
                        }
                        self.shared.insert(id, f);
                    }
                }
                Err(e) => log::warn!("could not load a shared folder: {e:#}"),
            }
        }
    }

    /// Apply a live message. Returns true if anything visible may have changed
    pub fn on_live(&mut self, channel: &str, msg: &str) -> bool {
        self.others_at = Some(Instant::now());
        self.drive
            .iter_mut()
            .chain(self.shared.values_mut())
            .find(|f| f.ch.keys.channel == channel)
            .is_some_and(|f| f.ch.push_encrypted(msg, false))
    }

    /// Bring every view in line with the newest version
    fn refresh(&mut self) {
        for f in self.drive.iter_mut().chain(self.shared.values_mut()) {
            if let Err(e) = f.refresh() {
                log::warn!("{e:#}");
            }
        }
    }

    fn with_data<T>(&mut self, f: impl FnOnce(&ServerInfo, &mut InodeMap, &DriveData) -> T) -> Option<T> {
        let doc = self.drive.as_ref()?.view.as_ref()?;
        let shared: HashMap<String, (&Value, &ChannelKeys)> = self
            .shared
            .iter()
            .filter_map(|(id, f)| Some((id.clone(), (f.view.as_ref()?, &f.ch.keys))))
            .collect();
        let data = DriveData {
            drive: drive::drive_of(doc),
            shared: &shared,
        };
        Some(f(&self.info, &mut self.inodes, &data))
    }

    pub fn build_tree(&mut self) -> Option<Tree> {
        self.refresh();
        self.with_data(drive::build_tree)
    }

    /// Follow accepted changes in `tree`; if that isn't possible, it's built
    /// again
    pub fn touch_tree(&mut self, tree: &mut Tree, touches: &[Touch]) {
        let ok = self.with_data(|info, inodes, data| drive::touch_tree(info, inodes, data, tree, touches));
        if ok != Some(true)
            && let Some(t) = self.build_tree()
        {
            *tree = t;
        }
    }

    /// Which documents could be written: each must be written exactly the
    /// way this program writes (see `edit`). Read-only check
    pub fn writable_report(&mut self) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        if let Some(d) = &mut self.drive {
            out.push(("your drive".to_string(), d.is_canonical()));
        }
        for (id, f) in &mut self.shared {
            let editable = f.ch.keys.sign_seed.is_some();
            out.push((
                format!("shared folder {id}{}", if editable { "" } else { " (view only)" }),
                f.is_canonical(),
            ));
        }
        out
    }

    /// The account's signing key, for uploads (from the user's drive)
    pub fn account(&self) -> Option<crate::upload::Account> {
        self.drive_doc().and_then(crate::upload::Account::from_drive)
    }

    /// The file manager moved something to the trash as `name`: the newest
    /// entry under `key` in the drive's trash is shown by that name
    pub fn name_trashed(&mut self, key: &str, name: &str) {
        let len = self
            .drive_doc()
            .and_then(|doc| drive::drive_of(doc).get("trash"))
            .and_then(|t| t.get(key))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if len > 0 {
            self.inodes.trash_names.insert((key.to_string(), len - 1), name.to_string());
        }
    }

    fn followed(&mut self, space: &Space) -> Result<&mut Followed> {
        match space {
            Space::Main | Space::Trash { .. } => self.drive.as_mut(),
            Space::Shared(id) => self.shared.get_mut(id),
        }
        .ok_or_else(|| Errno(libc::ENOENT).into())
    }

    /// Make a change: it's part of our view now, and is sent with the next
    /// commit. `done` is told when the server has it
    pub fn accept(&mut self, space: &Space, change: Change, done: Option<Done>) -> Result<()> {
        self.followed(space)?.accept(change, done)
    }

    /// Changes the server doesn't have yet
    pub fn pending(&self) -> usize {
        self.drive.iter().chain(self.shared.values()).map(Followed::pending).sum()
    }

    /// The server has our changes, but so recently that somebody else's may
    /// still take their place (they're made again then, if we're still here).
    /// Until when
    pub fn settled_at(&self) -> Option<Instant> {
        let others = self.others_at.is_some_and(|t| t.elapsed() < ACTIVE);
        let time = if others { SETTLING } else { SETTLING_ALONE };
        self.accepted_at.map(|t| t + time)
    }

    /// The server keeps refusing: drop the changes not sent yet (the view
    /// goes back to what the server has). Returns how many
    pub fn drop_pending(&mut self, why: &str) -> usize {
        let mut n = 0;
        for f in self.drive.iter_mut().chain(self.shared.values_mut()) {
            for m in f.made.extract_if(.., |m| !m.included) {
                n += 1;
                if let Some(done) = m.done {
                    let _ = done.send(Err(anyhow!("{why}")));
                }
            }
            f.base.clear();
        }
        n
    }

    /// Put pending changes into one patch and send it, the way a browser
    /// does. The caller waits for `Commit::accepted`, then calls
    /// `finish_commit`; one commit at a time. `None`: nothing to send
    pub fn begin_commit(&mut self, client: &Client) -> Result<Option<Commit>> {
        let Some((space, plain, channel, payload)) = self.prepare_commit()? else {
            return Ok(None);
        };
        let client = client.clone();
        Ok(Some(Commit {
            space,
            plain,
            accepted: Box::pin(async move { client.broadcast(&channel, &payload).await }),
        }))
    }

    /// The next patch: its document, the message, and where to send what
    #[allow(clippy::type_complexity)]
    fn prepare_commit(&mut self) -> Result<Option<(Space, String, String, String)>> {
        let mut spaces = vec![Space::Main];
        spaces.extend(self.shared.keys().cloned().map(Space::Shared));
        // Take turns, so a busy one doesn't hold up the others
        if let Some(i) = self.last_commit.as_ref().and_then(|l| spaces.iter().position(|s| s == l)) {
            let next = (i + 1) % spaces.len();
            spaces.rotate_left(next);
        }
        for space in spaces {
            let Ok(f) = self.followed(&space) else { continue };
            f.refresh()?;
            if f.pending() == 0 {
                continue;
            }
            let view = f.view.as_ref().ok_or_else(|| anyhow!("the drive isn't loaded"))?;
            // Like ChainPad: every 50th message is a checkpoint (of the
            // current document), and the changes follow in the next one
            let (plain, payload) = if f.ch.chain.checkpoint_due() {
                let cp = f.ch.chain.checkpoint().ok_or_else(|| anyhow!("no checkpoint"))?;
                let enc = crate::crypto::encrypt_channel_message(&cp, &f.ch.keys)?;
                let prefix = crate::crypto::checkpoint_prefix(&cp);
                (cp, prefix + &enc)
            } else {
                let new = crate::jsjson::sortify(view)
                    .ok_or_else(|| anyhow!("the change can't be written the way CryptPad writes"))?;
                let Some(patch) = f.ch.chain.patch_to(&new) else {
                    // That makes no difference to the current version. For
                    // as long as it is that, at least
                    let best = f.ch.chain.best().to_string();
                    for m in f.made.iter_mut().filter(|m| !m.included) {
                        m.sent.push(best.clone());
                    }
                    f.settle();
                    continue;
                };
                // (Noted before it's sent: if the connection drops, the
                // history tells whether it arrived)
                let hash = crate::chainpad::message_hash(&patch);
                for m in f.made.iter_mut().filter(|m| !m.included) {
                    m.sent.push(hash.clone());
                }
                let enc = crate::crypto::encrypt_channel_message(&patch, &f.ch.keys)?;
                (patch, enc)
            };
            let channel = f.ch.keys.channel.clone();
            self.last_commit = Some(space.clone());
            return Ok(Some((space, plain, channel, payload)));
        }
        Ok(None)
    }

    /// The server has accepted a commit. Messages others sent before it were
    /// already passed to `on_live` (they arrive first). If theirs won, the
    /// changes stay pending, to be sent again on top. Returns true if
    /// anything else than our own changes is new
    pub fn finish_commit(&mut self, commit: Commit) -> bool {
        self.accepted_at = Some(Instant::now());
        let Ok(f) = self.followed(&commit.space) else { return true };
        let hash = crate::chainpad::message_hash(&commit.plain);
        let before = f.ch.chain.best().to_string();
        f.ch.chain.push(&commit.plain);
        // Nothing came in between: it's the version the patch was made for,
        // plus the patch, and so is the view
        let ours = f.ch.chain.best() == hash && f.ch.chain.parent(&hash) == Some(&before) && f.base == before;
        if ours {
            // The view already is this version (plus what came since)
            f.base = hash.clone();
            f.canonical = Some((hash.clone(), true));
        }
        f.settle();
        !ours
    }

    /// A commit the server accepts at once
    #[cfg(test)]
    pub fn commit_for_test(&mut self) {
        while let Some((space, plain, ..)) = self.prepare_commit().unwrap() {
            let accepted = Box::pin(std::future::pending());
            self.finish_commit(Commit { space, plain, accepted });
        }
    }

    pub fn shared_folder_count(&self) -> usize {
        self.shared.len()
    }
}

/// Follow a document that was just loaded (again), keeping the changes the
/// server may not have
fn follow_again(f: &mut Option<Followed>, ch: Channel) {
    match f {
        Some(f) => {
            f.ch = ch;
            f.base.clear();
            // What the server had before is either in the history now, or
            // older than where that starts
            let chain = &f.ch.chain;
            f.made.retain(|m| !m.included || m.sent.iter().any(|h| chain.knows(h)));
            f.settle();
        }
        None => *f = Some(Followed::new(ch)),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::edit;
    use serde_json::json;

    /// Small and repeatable
    pub struct Random(pub u64);
    impl Random {
        pub fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n.max(1) as u64) as usize
        }
    }

    const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAA";

    fn checkpoint(doc: &Value) -> String {
        json!([4, [[0, 2, crate::jsjson::sortify(doc).unwrap()], "00"], "00"]).to_string()
    }

    /// A drive that's loaded, without a server
    pub fn loaded(doc: &Value) -> DriveSync {
        let hash = format!("/2/drive/edit/{KEY}/");
        let mut s = DriveSync::new(crate::stress::info(), &hash).unwrap();
        let mut ch = Channel::new(s.drive_keys.clone());
        assert!(ch.chain.push(&checkpoint(doc)));
        s.drive = Some(Followed::new(ch));
        s.refresh();
        s
    }

    fn doc_of(s: &DriveSync) -> Value {
        s.drive.as_ref().unwrap().ch.chain.json().unwrap()
    }

    /// Several people changing the drive at the same time, with messages
    /// crossing on the way: everyone ends up with the same drive, and it has
    /// everybody's changes
    #[test]
    fn nothing_is_lost_when_editing_together() {
        for seed in 1..400u64 {
            let mut r = Random(seed * 7919);
            let start = json!({"drive": {"root": {}, "filesData": {}, "trash": {}}});
            let mut people: Vec<DriveSync> = (0..3).map(|_| loaded(&start)).collect();
            // What the server has accepted, in order (who sent it, and what)
            let mut log: Vec<(usize, String, String)> = Vec::new();
            let mut seen = vec![0; people.len()];
            let mut sending: Vec<Option<(Commit, usize)>> = (0..people.len()).map(|_| None).collect();
            let mut made = Vec::new();
            let mut left = 150;
            loop {
                let who = r.below(people.len());
                let p = &mut people[who];
                match r.below(if left > 0 { 5 } else { 4 }) {
                    // Messages arrive
                    0 | 1 => {
                        for (from, channel, msg) in log.iter().skip(seen[who]).take(1 + r.below(3)) {
                            seen[who] += 1;
                            if *from != who {
                                p.on_live(channel, msg);
                            } else {
                                // Our own: the server's confirmation
                                let (c, _) = sending[who].take().unwrap();
                                p.finish_commit(c);
                            }
                        }
                    }
                    // A patch is sent
                    2 | 3 if sending[who].is_none() => {
                        if let Some((space, plain, channel, payload)) = p.prepare_commit().unwrap() {
                            log.push((who, channel, payload));
                            let accepted = Box::pin(std::future::pending());
                            sending[who] = Some((Commit { space, plain, accepted }, log.len()));
                        }
                    }
                    4 => {
                        left -= 1;
                        let name = format!("{who}-{left}");
                        p.accept(&Space::Main, edit::mkdir(Space::Main, vec![], name.clone()), None).unwrap();
                        made.push(name);
                    }
                    _ => {}
                }
                let quiet = left == 0
                    && sending.iter().all(Option::is_none)
                    && seen.iter().all(|s| *s == log.len())
                    && people.iter_mut().all(|p| {
                        p.refresh();
                        p.pending() == 0
                    });
                if quiet {
                    break;
                }
            }
            let first = doc_of(&people[0]);
            for p in &people {
                assert_eq!(doc_of(p), first, "seed {seed}");
                assert_eq!(p.drive_doc(), Some(&first), "seed {seed}");
            }
            let root = first["drive"]["root"].as_object().unwrap();
            let lost: Vec<_> = made.iter().filter(|m| !root.contains_key(*m)).collect();
            assert!(lost.is_empty(), "seed {seed}: {lost:?}");
        }
    }

    /// Changes not sent when the connection drops are sent after the next
    /// one is made, and ones that did arrive aren't made twice
    #[test]
    fn pending_changes_survive_a_reconnect() {
        let start = json!({"drive": {"root": {}, "filesData": {}, "trash": {}}});
        let mut s = loaded(&start);
        let reload = |s: &mut DriveSync, history: &[String]| {
            let mut ch = Channel::new(s.drive_keys.clone());
            assert!(ch.chain.push(&checkpoint(&start)));
            for m in history {
                assert!(ch.push_encrypted(m, true));
            }
            follow_again(&mut s.drive, ch);
            s.refresh();
        };
        s.accept(&Space::Main, edit::mkdir(Space::Main, vec![], "arrived".into()), None).unwrap();
        let (.., payload) = s.prepare_commit().unwrap().unwrap();
        s.accept(&Space::Main, edit::mkdir(Space::Main, vec![], "waiting".into()), None).unwrap();
        // No confirmation came, but the server has it
        reload(&mut s, std::slice::from_ref(&payload));
        assert_eq!(doc_of(&s)["drive"]["root"], json!({"arrived": {}}));
        assert_eq!(s.drive_doc().unwrap()["drive"]["root"], json!({"arrived": {}, "waiting": {}}));
        let (space, plain, ..) = s.prepare_commit().unwrap().unwrap();
        let accepted = Box::pin(std::future::pending());
        s.finish_commit(Commit { space, plain, accepted });
        assert_eq!((s.pending(), doc_of(&s)["drive"]["root"].clone()), (0, json!({"arrived": {}, "waiting": {}})));
        assert!(s.prepare_commit().unwrap().is_none());

        // Made, then moved: if that had arrived, it isn't made again
        let mut s = loaded(&start);
        s.accept(&Space::Main, edit::mkdir(Space::Main, vec![], "A".into()), None).unwrap();
        let moved = edit::move_to(Space::Main, vec![], "A".into(), vec![], "B".into(), true);
        s.accept(&Space::Main, moved, None).unwrap();
        let (.., payload) = s.prepare_commit().unwrap().unwrap();
        reload(&mut s, &[payload]);
        assert_eq!((s.pending(), s.drive_doc().unwrap()["drive"]["root"].clone()), (0, json!({"B": {}})));
    }
}
