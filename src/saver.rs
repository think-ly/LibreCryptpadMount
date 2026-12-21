//! Saves written files to the server: a queue of drafts (see `drafts`),
//! uploaded one after the other, and added to the drive in batches
//!
//! Large files are uploaded while a program is still writing them, and the
//! program is slowed down to that speed (`pace`): so the progress a file
//! manager shows is the real one, and files larger than the memory work
//!
//! A file stays a draft until the server has both its contents and the
//! drive's record of it. Until then it counts as unsaved, and
//! whatever happens (renamed, deleted or written again while it's uploading,
//! its folder gone, the connection lost) is sorted out here

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::contents::PAGE;
use crate::drafts::{Hold, Next, Outcome};
use crate::drive::{BlobRef, Origin, ROOT_INO, Space, Touch};
use crate::edit::{self, Change};
use crate::fs::{DraftAt, Shared};
use crate::upload::{Prepared, StorageFull, Upload, Uploaded, Uploader};

/// Uploaded files are added to the drive together, at most this long after
/// the first (plus a second for every `ITEMS_PER_SECOND` things in the
/// drive, as each change to a big drive is more work for everyone)
const GATHER_FOR: Duration = Duration::from_secs(2);
const ITEMS_PER_SECOND: usize = 5000;
const GATHER_AT_MOST: Duration = Duration::from_secs(15);
/// While gathering, how often to see whether a program waits for a file
const LOOK_AGAIN: Duration = Duration::from_millis(200);
/// A failed upload is tried again after this long, then twice that, …
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// An upload that had to make way for others goes on after this long
const AGAIN_AFTER: Duration = Duration::from_secs(1);
/// Uploaded files checked at the same time, and tries for each
const CHECKS_AT_ONCE: usize = 3;
const CHECKS: usize = 5;
/// Failures in a row before saying so (the connection may just have
/// dropped, and come back)
const FAILURES_BEFORE_TELLING: u32 = 3;

/// A program that doesn't go on writing holds up the files after its own:
/// after this long one that's all in memory has to wait its turn again, and
/// after that long a larger one is finished as it is (it can still change)
const WRITER_AWAY: Duration = Duration::from_secs(5);
const WRITER_GONE: Duration = Duration::from_secs(60);
/// Once something else takes longer than this to upload, programs don't
/// wait for it (as long as there's memory)
const LONG: u64 = 60;
/// A program that's slowed down may go on writing after this long, a bit at
/// a time: so it never looks hung, and can be cancelled
const HOLD_AT_MOST: Duration = Duration::from_secs(5);
/// If it's for lack of memory, and nothing else helps: this long, then
/// writing fails. Sooner if a long upload is in the way
const ROOM_TIMEOUT: Duration = Duration::from_secs(600);
const ROOM_TIMEOUT_BUSY: Duration = Duration::from_secs(45);
/// Closing a file waits for its upload as long as that gets on
const STUCK: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Queue {
    by_time: BTreeSet<(Instant, u64)>,
    times: HashMap<u64, Instant>,
}

pub struct Saver {
    queue: Mutex<Queue>,
    /// Something to do, or no need to wait any more
    wake: Notify,
    /// Set while connected
    uploader: watch::Sender<Option<Arc<Uploader>>>,
    /// Files are being uploaded (else those that were are added at once)
    busy: watch::Sender<bool>,
    /// An upload got on, or a draft is gone: there may be room for more
    room: Notify,
    /// A program has written more, or closed a file
    written: Notify,
    /// Quitting: don't wait for anything
    hurry: AtomicBool,
    /// The user was told that files can't be saved
    told: AtomicBool,
    pub turn: Arc<crate::upload::Turn>,
    /// The draft being uploaded
    current: AtomicU64,
    /// Bytes uploaded per second
    rate: AtomicU64,
}

impl Default for Saver {
    fn default() -> Self {
        Saver {
            queue: Mutex::default(),
            wake: Notify::new(),
            uploader: watch::Sender::new(None),
            busy: watch::Sender::new(false),
            room: Notify::new(),
            written: Notify::new(),
            hurry: AtomicBool::new(false),
            told: AtomicBool::new(false),
            turn: Arc::default(),
            current: AtomicU64::new(0),
            rate: AtomicU64::new(0),
        }
    }
}

impl Saver {
    fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Upload draft `ino` after `delay` (counted again from now if it was
    /// waiting already)
    pub fn schedule(&self, ino: u64, delay: Duration) {
        let at = Instant::now() + delay;
        {
            let mut q = self.queue();
            if let Some(before) = q.times.insert(ino, at) {
                q.by_time.remove(&(before, ino));
            }
            q.by_time.insert((at, ino));
        }
        self.wake.notify_one();
    }

    /// Upload it when the ones before it are done (unless it's waiting
    /// already)
    pub fn schedule_soon(&self, ino: u64) {
        let waiting = self.queue().times.contains_key(&ino);
        if !waiting {
            self.schedule(ino, Duration::ZERO);
        }
    }

    /// Upload it next
    pub fn schedule_first(&self, ino: u64) {
        let at = {
            let mut q = self.queue();
            let first = q.by_time.first().map(|(t, _)| *t).unwrap_or_else(Instant::now);
            let at = first.min(Instant::now()).checked_sub(Duration::from_millis(1)).unwrap_or(first);
            if let Some(before) = q.times.insert(ino, at) {
                q.by_time.remove(&(before, ino));
            }
            q.by_time.insert((at, ino));
            at
        };
        log::debug!("draft {ino} goes first ({at:?})");
        self.wake.notify_one();
    }

    /// Take the next draft that's due, if any; else when the next one is
    fn take_due(&self) -> std::result::Result<u64, Option<Instant>> {
        let mut q = self.queue();
        let Some((at, ino)) = q.by_time.first().copied() else { return Err(None) };
        if at > Instant::now() && !self.hurry.load(Ordering::Relaxed) {
            return Err(Some(at));
        }
        q.by_time.pop_first();
        q.times.remove(&ino);
        Ok(ino)
    }

    fn anything_due(&self) -> bool {
        let q = self.queue();
        let hurry = self.hurry.load(Ordering::Relaxed);
        q.by_time.first().is_some_and(|(at, _)| hurry || *at <= Instant::now())
    }

    /// Quitting: skip the waits that usually save work
    pub fn hurry(&self) {
        if !self.hurry.swap(true, Ordering::Relaxed) {
            self.wake.notify_one();
        }
    }

    /// Not quitting after all
    pub fn no_hurry(&self) {
        self.hurry.store(false, Ordering::Relaxed);
    }

    pub fn set_uploader(&self, up: Option<Arc<Uploader>>) {
        self.uploader.send_replace(up);
    }

    pub fn uploader(&self) -> Option<Arc<Uploader>> {
        self.uploader.borrow().clone()
    }

    async fn connected(&self) -> Arc<Uploader> {
        let mut rx = self.uploader.subscribe();
        loop {
            if let Some(up) = rx.borrow_and_update().clone() {
                return up;
            }
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Something that's perhaps being uploaded has changed
    pub fn wrote(&self) {
        self.written.notify_waiters();
    }

    /// Drafts were removed or finished
    pub fn made_room(&self) {
        self.room.notify_waiters();
    }

    /// Tell the user about trouble saving, once until it's over
    async fn tell(&self, summary: &str, body: &str) {
        if !self.told.swap(true, Ordering::Relaxed) {
            crate::daemon::notify(summary, body).await;
        }
    }
}

/// Whether uploading something else than `ino` will keep the server busy for
/// a while (or there's no telling how long)
fn busy(shared: &Shared, drafts: &crate::drafts::Drafts, ino: u64) -> bool {
    let saver = &shared.saver;
    let current = saver.current.load(Ordering::Relaxed);
    let Some(d) = drafts.get(current).filter(|d| current != ino && d.uploading()) else { return false };
    let left = d.size().saturating_sub(d.sent());
    left / saver.rate.load(Ordering::Relaxed).max(1) > LONG
}

/// Slow a program that writes draft `ino` down to the speed of the uploads.
/// False if there's no memory for what it writes
pub async fn pace(shared: &Shared, ino: u64) -> bool {
    let start = Instant::now();
    loop {
        let room = shared.saver.room.notified();
        tokio::pin!(room);
        room.as_mut().enable();
        let (hold, patience) = {
            let drafts = shared.drafts();
            let busy = busy(shared, &drafts, ino);
            (drafts.hold(ino, busy), if busy { ROOM_TIMEOUT_BUSY } else { ROOM_TIMEOUT })
        };
        let waited = start.elapsed();
        match hold {
            Hold::No => return true,
            Hold::Full => return false,
            Hold::Pace if waited >= HOLD_AT_MOST => return true,
            Hold::Memory if waited >= patience => return false,
            Hold::Memory if waited >= HOLD_AT_MOST && shared.drafts().shed(ino) => return true,
            _ => {}
        }
        // (Looked at again now and then, in case nobody says so)
        let _ = tokio::time::timeout(Duration::from_secs(1), room).await;
    }
}

/// Until draft `ino` isn't `(this)` any more; or (then that's false) its
/// upload hasn't got anywhere for a while
async fn until(shared: &Shared, ino: u64, patience: Duration, this: impl Fn(&crate::drafts::Draft) -> bool) -> bool {
    let mut since = Instant::now();
    let mut last = None;
    loop {
        let room = shared.saver.room.notified();
        tokio::pin!(room);
        room.as_mut().enable();
        {
            let drafts = shared.drafts();
            let Some(d) = drafts.get(ino) else { return true };
            if !this(d) {
                return true;
            }
            let now = (d.unsent(), d.stored);
            if last != Some(now) {
                (last, since) = (Some(now), Instant::now());
            }
            // (There's no point in waiting for a long one before it)
            if since.elapsed() > patience || busy(shared, &drafts, ino) {
                return false;
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), room).await;
    }
}

/// A program closes a file it has written: wait until it's on the server, if
/// it's a copy of another and that's all of it, or else until the upload has
/// caught up with it. If that takes too long, it goes on by itself. Err:
/// it's lost
pub async fn closing(shared: &Shared, ino: u64) -> std::result::Result<(), i32> {
    let (complete, gone) = {
        let mut drafts = shared.drafts();
        let Some(d) = drafts.get_mut(ino).filter(|d| d.unsaved()) else { return Ok(()) };
        d.complete = d.all_written();
        (d.complete, d.contents().any_gone())
    };
    if complete {
        shared.saver.schedule(ino, Duration::ZERO);
    }
    // (It may be about to be deleted, if it's being moved here)
    let patience = if complete && gone { ROOM_TIMEOUT } else { STUCK };
    until(shared, ino, patience, |d| {
        !d.broken
            && match (complete, gone) {
                // (It isn't in memory, so better sure than sorry)
                (true, true) => d.dirty,
                (true, false) => d.dirty && d.stored != d.version,
                // (The last page or two wait for more to come)
                _ => d.uploading() && d.unsent() > 3 * PAGE,
            }
    })
    .await;
    match shared.drafts().get(ino).is_some_and(|d| d.broken) {
        true => Err(libc::EIO),
        false => Ok(()),
    }
}

/// A part that's gone from memory is about to be changed: wait until it can
/// be read from the server
pub async fn settle(shared: &Shared, ino: u64) -> std::result::Result<(), i32> {
    let due = {
        let mut drafts = shared.drafts();
        drafts.settle(ino);
        drafts.get(ino).is_some_and(|d| d.due())
    };
    if due {
        shared.saver.schedule_first(ino);
    }
    let done = until(shared, ino, ROOM_TIMEOUT, |d| !d.broken && d.contents().any_gone()).await;
    // (If it's gone, that's for the caller to sort out)
    match done && !shared.drafts().get(ino).is_some_and(|d| d.broken) {
        true => Ok(()),
        false => Err(libc::EIO),
    }
}

/// The file was renamed, deleted or written again just before it was added to
/// the drive
#[derive(Debug)]
pub struct Overtaken;

impl std::fmt::Display for Overtaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("changed in the meantime")
    }
}

impl std::error::Error for Overtaken {}

/// An uploaded file, not part of the drive yet
struct Stored {
    ino: u64,
    version: u64,
    /// For a new file: its id and key in the drive
    id: u64,
    key: String,
    file: Uploaded,
    /// The same, to read it
    blob: BlobRef,
}

/// An uploaded file, to read it
fn blob_ref(up: &Uploader, file: &Uploaded) -> BlobRef {
    BlobRef {
        url: format!("{}{}", up.info.file_host, crate::hash::blob_path(&file.channel)).into(),
        key: file.key,
        meta_guess: file.info.meta_len as u32,
    }
}

/// Save drafts until the drive is unmounted (the task is aborted then)
pub async fn run(shared: Arc<Shared>) {
    let (stored_tx, stored_rx) = mpsc::unbounded_channel();
    tokio::join!(upload_all(&shared, stored_tx), add_all(&shared, stored_rx));
}

async fn upload_all(shared: &Arc<Shared>, stored: mpsc::UnboundedSender<Stored>) {
    let saver = &shared.saver;
    let mut ready = None;
    loop {
        let ino = match saver.take_due() {
            Ok(ino) => ino,
            Err(next) => {
                saver.busy.send_replace(false);
                match next {
                    Some(at) => tokio::select! {
                        _ = tokio::time::sleep_until(at) => {}
                        _ = saver.wake.notified() => {}
                    },
                    None => saver.wake.notified().await,
                }
                continue;
            }
        };
        if !shared.drafts().get(ino).is_some_and(|d| d.due()) {
            continue;
        }
        saver.busy.send_replace(true);
        let up = saver.connected().await;
        let Some(number) = shared.drafts().begin(ino) else { continue };
        saver.current.store(ino, Ordering::Relaxed);
        let ahead = async {
            // Get ready for the next one in the meantime. (A copy's next
            // file comes once this one is done)
            match saver.anything_due() || shared.drafts().get(ino).is_some_and(|d| d.original.is_some()) {
                true => up.prepare().await.ok(),
                false => None,
            }
        };
        let (res, next) = tokio::join!(upload(shared, &up, ino, number, ready.take()), ahead);
        ready = next;
        saver.current.store(0, Ordering::Relaxed);
        match res {
            Ok(None) => shared.drafts().stopped(ino, number),
            Ok(Some((version, file))) => {
                saver.told.store(false, Ordering::Relaxed);
                let blob = blob_ref(&up, &file);
                let s = Stored { ino, version, id: edit::random_id(), key: edit::random_key(), file, blob };
                shared.blobs.known(&s.blob.url, s.file.info);
                let outcome = shared.drafts().uploaded(ino, number, version, s.blob.clone(), s.file.info.plain_size);
                match outcome {
                    Outcome::Current => {
                        let _ = stored.send(s);
                    }
                    Outcome::Base => based_on(shared, ino, s.file.channel).await,
                    Outcome::Useless => discard(shared, vec![s.file.channel]).await,
                }
            }
            Err(e) => {
                shared.drafts().stopped(ino, number);
                match e.is::<Lost>() {
                    true => lost(shared, ino).await,
                    false => failed(shared, ino, e).await,
                }
            }
        }
        saver.made_room();
        // (Written again in the meantime, or it had to make way)
        if shared.drafts().get(ino).is_some_and(|d| d.failures == 0 && d.due()) {
            saver.schedule(ino, AGAIN_AFTER);
        }
    }
}

/// Draft `ino` is based on stored file `channel` from now on, which nothing
/// else uses; the one before that isn't needed any more
async fn based_on(shared: &Shared, ino: u64, channel: String) {
    let before = match shared.drafts().get_mut(ino) {
        Some(d) => std::mem::replace(&mut d.leftovers, vec![channel]),
        None => vec![channel],
    };
    discard(shared, before).await;
}

/// Part of a file isn't in memory any more, nor on the server, nor (as it
/// was) on this computer
#[derive(Debug)]
struct Lost;

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server lost the upload, and it can't be started again")
    }
}

impl std::error::Error for Lost {}

/// Upload draft `ino`, as it's being written if it still is. `None` if it
/// isn't wanted any more, or has to make way
async fn upload(shared: &Arc<Shared>, up: &Arc<Uploader>, ino: u64, number: u64, ready: Option<Prepared>) -> Result<Option<(u64, Uploaded)>> {
    let (name, size) = {
        let drafts = shared.drafts();
        let Some(d) = drafts.get(ino) else { return Ok(None) };
        (lasting_name(d.shown_name()).to_string(), d.size())
    };
    let mime = crate::drafts::mime_type(&name);
    // (Programs may go on writing at any time, also to a closed file: the
    // server is told that it may become as large as there's room for)
    let free = |(used, limit): (u64, u64)| limit.saturating_sub(used);
    let known = *shared.storage();
    let storage = match known {
        Some(s) => s,
        None => {
            let s = up.rpc.storage().await?;
            *shared.storage() = Some(s);
            s
        }
    };
    let mut u = match up.open(ready, &name, mime, size, free(storage)).await {
        // (Perhaps it's only that something else was uploaded meanwhile)
        Err(e) if e.is::<StorageFull>() => {
            let now = up.rpc.storage().await?;
            *shared.storage() = Some(now);
            up.open(None, &name, mime, size, free(now)).await?
        }
        r => r?,
    };
    let sent = tokio::select! {
        r = send_all(shared, &mut u, ino, number) => r,
        // (Never ends)
        _ = Uploader::keep_signing(|| shared.saver.uploader()) => Ok(None),
    };
    match sent {
        Ok(Some(version)) => {
            let mut delay = RETRY_MIN;
            loop {
                let up = shared.saver.connected().await;
                match u.complete(&up.rpc).await {
                    Ok(file) => return Ok(Some((version, file))),
                    Err(e) if u.forgotten() || delay >= RETRY_MAX => return Err(e),
                    Err(e) => log::info!("couldn't finish an upload yet: {e:#}"),
                }
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
        }
        res => {
            if let Some(up) = shared.saver.uploader() {
                u.cancel(&up.rpc).await;
            }
            res.map(|_| None)
        }
    }
}

/// Send a draft to its end; returns the version that is
async fn send_all(shared: &Arc<Shared>, u: &mut Upload, ino: u64, number: u64) -> Result<Option<u64>> {
    let saver = &shared.saver;
    let mut quiet = Instant::now();
    loop {
        let room = saver.written.notified();
        tokio::pin!(room);
        room.as_mut().enable();
        let next = shared.drafts().next(ino, number);
        match next {
            Next::Page(p) => u.add(&p)?,
            Next::Stored { i, len, blob, valid } => {
                let mut page = stored_page(shared, &blob, i, valid).await?;
                page.resize(len, 0);
                u.add(&page)?;
            }
            Next::Original { i, len, original, print } => {
                let page = tokio::task::spawn_blocking(move || original.page(i, len, print)).await?;
                u.add(&page.ok_or(Lost)?)?;
            }
            Next::Lost => return Err(Lost.into()),
            Next::Over => return Ok(None),
            Next::End(version) => {
                u.finish().await?;
                shared.drafts().sent(ino, number, u64::MAX);
                return Ok(Some(version));
            }
            Next::Wait => {
                let away = quiet.elapsed();
                if away > WRITER_AWAY && saver.anything_due() {
                    let mut drafts = shared.drafts();
                    if !drafts.get(ino).is_some_and(|d| d.contents().any_gone()) {
                        return Ok(None);
                    }
                    if away > WRITER_GONE {
                        drafts.settle(ino);
                        continue;
                    }
                }
                u.keep_alive().await?;
                let _ = tokio::time::timeout(LOOK_AGAIN * 5, room).await;
                continue;
            }
        }
        quiet = Instant::now();
        while u.full() {
            let t = Instant::now();
            let before = u.arrived();
            u.send().await?;
            let rate = ((u.arrived() - before) as f64 / t.elapsed().as_secs_f64().max(1e-6)) as u64;
            let average = saver.rate.load(Ordering::Relaxed);
            saver.rate.store(if average == 0 { rate } else { (average * 15 + rate) / 16 }, Ordering::Relaxed);
            shared.drafts().sent(ino, number, u.arrived());
            saver.made_room();
        }
    }
}

/// Page `i` of a stored file, of which the first `len` bytes are wanted
pub async fn stored_page(shared: &Shared, blob: &BlobRef, i: u64, len: usize) -> Result<Vec<u8>> {
    let mut delay = RETRY_MIN;
    loop {
        match shared.blobs.read(blob, i * PAGE, PAGE as u32).await {
            Ok(mut page) if page.len() >= len => {
                page.truncate(len);
                return Ok(page);
            }
            Ok(_) => return Err(anyhow!("a stored file is shorter than it was")),
            Err(e) if delay > RETRY_MAX => return Err(e),
            Err(e) => log::info!("reading a stored file again: {e:#}"),
        }
        tokio::time::sleep(delay).await;
        delay *= 2;
    }
}

/// The name a file will have after the one it has while it's downloaded or
/// copied (the server keeps the name and type it's uploaded with)
fn lasting_name(name: &str) -> &str {
    [".part", ".crdownload", ".download", ".tmp", ".partial"].iter().find_map(|e| name.strip_suffix(e)).filter(|n| !n.is_empty()).unwrap_or(name)
}

/// The rest of a file can't be uploaded any more
async fn lost(shared: &Arc<Shared>, ino: u64) {
    let (name, waiting) = {
        let mut drafts = shared.drafts();
        let Some(d) = drafts.get_mut(ino) else { return };
        d.broken = true;
        let (name, waiting) = (d.shown_name().to_string(), std::mem::take(&mut d.wanted));
        // (If it's open, whoever writes it is told, and it goes when it's
        // closed)
        if d.open == 0 {
            drafts.remove(ino);
        }
        (name, waiting)
    };
    log::error!("an upload: {Lost}");
    for w in waiting {
        let _ = w.send(Err(Lost.into()));
    }
    shared.saver.made_room();
    crate::daemon::notify(
        &format!("{name} wasn't copied to your CryptDrive"),
        "The server lost the upload halfway (it does if it's restarted, or not heard from for 5 minutes), and the file is too large to be kept in memory. Please copy it again.",
    )
    .await;
}

/// An upload failed: again later
async fn failed(shared: &Arc<Shared>, ino: u64, e: anyhow::Error) {
    let (name, failures, waiting) = {
        let mut drafts = shared.drafts();
        let Some(d) = drafts.get_mut(ino) else { return };
        d.failures += 1;
        (d.shown_name().to_string(), d.failures, std::mem::take(&mut d.wanted))
    };
    log::warn!("couldn't save a file: {e:#}");
    for w in waiting {
        let _ = w.send(Err(anyhow!("{e:#}")));
    }
    let full = e.is::<StorageFull>();
    let delay = match full {
        true => RETRY_MAX,
        false => (RETRY_MIN * 2u32.pow(failures.min(6) - 1)).min(RETRY_MAX),
    };
    if full || failures >= FAILURES_BEFORE_TELLING {
        shared
            .saver
            .tell(
                &format!("Couldn't save {name} to your CryptDrive yet"),
                &format!("{e:#}. It's tried again; don't turn off the computer."),
            )
            .await;
    }
    shared.saver.schedule(ino, delay);
}

/// Adds uploaded files to the drive
async fn add_all(shared: &Arc<Shared>, mut stored: mpsc::UnboundedReceiver<Stored>) {
    let saver = &shared.saver;
    let mut busy = saver.busy.subscribe();
    while let Some(first) = stored.recv().await {
        // Several in one go if more are coming
        let mut batch = vec![first];
        let items = shared.tree().nodes.len();
        let wait = GATHER_FOR + Duration::from_secs_f64(items as f64 / ITEMS_PER_SECOND as f64);
        let until = Instant::now() + wait.min(GATHER_AT_MOST);
        loop {
            let asked_for = {
                let drafts = shared.drafts();
                batch.iter().any(|s| drafts.get(s.ino).is_some_and(|d| !d.wanted.is_empty() || d.settle_wanted() || d.complete && d.contents().any_gone()))
            };
            if asked_for {
                break;
            }
            tokio::select! {
                s = stored.recv() => match s { Some(s) => batch.push(s), None => break },
                _ = tokio::time::sleep_until(until) => break,
                _ = busy.wait_for(|b| !*b) => break,
                _ = tokio::time::sleep(LOOK_AGAIN) => {}
            }
        }
        while let Ok(s) = stored.try_recv() {
            batch.push(s);
        }
        // Files deleted or written again in the meantime aren't needed
        let current = |s: &Stored| shared.drafts().get(s.ino).map(|d| d.version) == Some(s.version);
        let (needed, changed): (Vec<_>, Vec<_>) = batch.into_iter().partition(current);
        batch = needed;
        for s in changed {
            overtaken(shared, s).await;
        }
        if batch.is_empty() {
            continue;
        }
        // Keep them on the server
        let channels: Vec<String> = batch.iter().map(|s| s.file.channel.clone()).collect();
        let mut delay = RETRY_MIN;
        loop {
            match saver.connected().await.rpc.pin(&channels).await {
                Ok(()) => break,
                Err(e) => {
                    log::warn!("couldn't keep uploaded files: {e:#}");
                    if e.is::<StorageFull>() {
                        saver.tell("Couldn't save files to your CryptDrive yet", &format!("{e:#}.")).await;
                    }
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(RETRY_MAX);
                }
            }
        }
        // Make sure they arrived as they should have (two devices uploading
        // at once can confuse the server): nothing is forgotten here before
        // that
        let checked = futures_util::stream::iter(batch.drain(..).map(|s| async move {
            let ok = arrived(shared, &s).await;
            (s, ok)
        }));
        let checked: Vec<(Stored, bool)> = checked.buffer_unordered(CHECKS_AT_ONCE).collect().await;
        for (s, ok) in checked {
            if ok {
                batch.push(s);
                continue;
            }
            log::warn!("a file didn't arrive as it should have; uploading it again");
            if let Some(d) = shared.drafts().get_mut(s.ino).filter(|d| d.stored == s.version) {
                d.stored = 0;
            }
            saver.schedule(s.ino, Duration::ZERO);
            discard(shared, vec![s.file.channel]).await;
        }
        if let Some(s) = shared.storage().as_mut() {
            s.0 += batch.iter().map(|b| b.file.info.total).sum::<u64>();
        }
        futures_util::future::join_all(batch.into_iter().map(|s| add(shared, s))).await;
        saver.made_room();
    }
}

/// An uploaded file isn't what's to be saved any more: the draft is gone, or
/// has changed
async fn overtaken(shared: &Shared, s: Stored) {
    let needed = shared.drafts().rebase(s.ino, s.blob.clone(), s.file.info.plain_size);
    match needed {
        true => based_on(shared, s.ino, s.file.channel).await,
        false => discard(shared, vec![s.file.channel]).await,
    }
    if shared.drafts().get(s.ino).is_some_and(|d| d.due()) {
        shared.saver.schedule(s.ino, Duration::ZERO);
    }
    shared.saver.made_room();
}

/// Whether an uploaded file is on the server, whole, and readable with its
/// key. (If that can't be told after several tries, it's taken for a no)
async fn arrived(shared: &Shared, s: &Stored) -> bool {
    let mut delay = RETRY_MIN;
    for _ in 0..CHECKS {
        let up = shared.saver.connected().await;
        match shared.blobs.check(&up.info, &s.file).await {
            Ok(ok) => return ok,
            Err(e) => log::info!("couldn't check an uploaded file yet: {e:#}"),
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(RETRY_MAX);
    }
    false
}

/// Add one uploaded file to the drive: as a new file, or as the new version
/// of the one of that name
async fn add(shared: &Arc<Shared>, s: Stored) {
    let mut old = None;
    let mut delay = RETRY_MIN;
    loop {
        let Some((name, parent, waiting)) = place(shared, &s) else {
            overtaken(shared, s).await;
            return;
        };
        let res = match plan(shared, &s, parent, &name) {
            Some((space, change, touches, replaced)) => {
                let at = DraftAt { ino: s.ino, version: s.version, parent, name: name.clone() };
                let res = send(shared, space, change, touches, at).await;
                old = replaced.lock().unwrap_or_else(PoisonError::into_inner).take().or(old);
                res
            }
            None => {
                // Its folder was deleted (elsewhere): better in the top
                // folder than nowhere
                log::warn!("a file's folder is gone; saving it in the top folder");
                rescue(shared, s.ino, &name);
                continue;
            }
        };
        if let Err(e) = res {
            if e.is::<Overtaken>() {
                continue;
            }
            log::warn!("couldn't add a file to the drive: {e:#}");
            if waiting {
                let wanted = shared.drafts().get_mut(s.ino).map(|d| std::mem::take(&mut d.wanted));
                for w in wanted.into_iter().flatten() {
                    let _ = w.send(Err(anyhow!("{e:#}")));
                }
            }
            if delay >= RETRY_MAX {
                let what = format!("Couldn't save {name} to your CryptDrive yet");
                shared.saver.tell(&what, &format!("{e:#}. Trying again…")).await;
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(RETRY_MAX);
            continue;
        }
        log::info!("saved a file");
        break;
    }
    // Saved: the drive has it now. Unless it has changed since, it's an
    // ordinary file from here on
    let done = {
        let mut drafts = shared.drafts();
        match drafts.get(s.ino) {
            Some(d) if d.version == s.version && !d.in_use() && !d.settle_wanted() => drafts.remove(s.ino),
            Some(d) if d.version == s.version => {
                // Still open (or about to be cut): it can be written again
                if let Some(d) = drafts.get_mut(s.ino) {
                    d.dirty = false;
                    d.failures = 0;
                }
                drafts.rebase(s.ino, s.blob.clone(), s.file.info.plain_size);
                None
            }
            _ => None,
        }
    };
    let tree = shared.tree();
    if let Some(crate::drive::Kind::Blob(b)) = tree.nodes.get(&s.ino).map(|n| &n.kind)
        && let Some(d) = &done
        && b.url.ends_with(&s.file.channel)
    {
        shared.blobs.remember(&b.url, s.file.info, d.contents());
    }
    let (mut waiting, mut leftovers) = done.map(|d| (d.wanted, d.leftovers)).unwrap_or_default();
    if let Some(d) = shared.drafts().get_mut(s.ino).filter(|d| d.version == s.version) {
        waiting.append(&mut d.wanted);
        leftovers.append(&mut d.leftovers);
    }
    for w in waiting {
        let _ = w.send(Ok(()));
    }
    // The previous version isn't needed any more
    if let Some(old) = old.filter(|o| *o != s.file.channel) {
        release(shared, vec![old]).await;
    }
    discard(shared, leftovers).await;
}

/// Where the draft is now (`None` if it's gone, or has newer contents), and
/// whether somebody waits for it
fn place(shared: &Shared, s: &Stored) -> Option<(String, u64, bool)> {
    let drafts = shared.drafts();
    let d = drafts.get(s.ino).filter(|d| d.version == s.version)?;
    Some((d.name.clone(), d.parent, !d.wanted.is_empty()))
}

type Replaced = Arc<Mutex<Option<String>>>;

/// The change that adds the file to the drive, and what it does to the tree
fn plan(shared: &Shared, s: &Stored, parent: u64, name: &str) -> Option<(Space, Change, Vec<Touch>, Replaced)> {
    let mime = crate::drafts::mime_type(name);
    let tree = shared.tree();
    let (space, folder) = tree.origins.get(&parent).and_then(Origin::folder)?;
    let replaced = Replaced::default();
    let there = match tree.nodes.get(&parent).map(|n| &n.kind) {
        Some(crate::drive::Kind::Dir(c)) => c.get(name).copied(),
        _ => None,
    };
    let origin = there.and_then(|i| Some((i, tree.origins.get(&i)?)));
    if let Some((ino, Origin::Entry { key, id, app: None, link: false, .. })) = origin {
        // A new version of the file of that name
        let seen = replaced.clone();
        let inner = edit::replace_file(space.clone(), id.clone(), s.file.href.clone(), s.file.channel.clone(), mime.to_string());
        let (entry, ours) = (id.clone(), s.file.channel.clone());
        let change: Change = Arc::new(move |doc: &mut Value| {
            let files = doc.get("drive").unwrap_or(doc).get("filesData");
            let old = files.and_then(|t| t.get(&entry)?.get("channel")?.as_str());
            if let Some(old) = old.filter(|o| *o != ours) {
                *seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(old.to_string());
            }
            inner(doc)
        });
        let touches = vec![
            Touch::Gone { ino },
            Touch::Moved { ino: s.ino, parent, name: name.to_string() },
            Touch::At { parent, key: key.clone(), id: Some(id.clone()) },
        ];
        return Some((space, change, touches, replaced));
    }
    let owner = shared.saver.uploader().map(|u| u.rpc.account().ed_public.clone()).unwrap_or_default();
    let entry = edit::file_entry(&s.file.href, &s.file.channel, name, mime, &owner);
    let change = edit::add_file(space.clone(), folder, s.key.clone(), s.id, entry);
    let touches = vec![
        Touch::Moved { ino: s.ino, parent, name: name.to_string() },
        Touch::At { parent, key: s.key.clone(), id: Some(s.id.to_string()) },
    ];
    Some((space, change, touches, replaced))
}

/// Make a change, and wait until the server has it
async fn send(shared: &Shared, space: Space, change: Change, touches: Vec<Touch>, at: DraftAt) -> Result<()> {
    let (tx, rx) = oneshot::channel();
    shared
        .edits
        .send(crate::fs::EditRequest {
            space,
            change,
            touches,
            trash_name: None,
            accepted: None,
            committed: Some(tx),
            provided: Some(at),
        })
        .map_err(|_| anyhow!("not running"))?;
    rx.await.unwrap_or_else(|_| Err(anyhow!("dropped")))
}

/// Move a draft whose folder is gone to the top folder, under a free name
fn rescue(shared: &Shared, ino: u64, name: &str) {
    let tree = shared.tree();
    let taken = |n: &str| {
        let in_tree = matches!(tree.nodes.get(&ROOT_INO).map(|r| &r.kind), Some(crate::drive::Kind::Dir(c)) if c.contains_key(n));
        in_tree || shared.drafts().find(ROOT_INO, n).is_some()
    };
    let mut free = name.to_string();
    if taken(&free) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        free = format!("{now} {name}");
    }
    shared.drafts().rename(ino, ROOT_INO, &free);
}

/// Let go of stored files that aren't used
pub async fn release(shared: &Shared, channels: Vec<String>) {
    let Some(up) = shared.saver.uploader() else { return };
    if let Err(e) = up.rpc.call("UNPIN", serde_json::json!(channels)).await {
        log::warn!("couldn't release an old copy: {e:#}");
    }
}

/// Delete stored files that were never part of the drive
pub async fn discard(shared: &Shared, channels: Vec<String>) {
    for c in channels {
        let Some(up) = shared.saver.uploader() else { return };
        if let Err(e) = up.rpc.call("REMOVE_OWNED_CHANNEL", serde_json::json!({ "channel": c, "reason": "" })).await {
            log::info!("couldn't delete part of an upload: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queue_order() {
        let s = Saver::default();
        assert_eq!(s.take_due(), Err(None));
        s.schedule(1, Duration::ZERO);
        s.schedule(2, Duration::ZERO);
        s.schedule(3, Duration::from_secs(60));
        s.schedule_first(3);
        assert!(s.anything_due());
        assert_eq!(s.take_due(), Ok(3));
        // Counted again from now
        s.schedule(1, Duration::from_secs(60));
        assert_eq!(s.take_due(), Ok(2));
        assert!(matches!(s.take_due(), Err(Some(_))) && !s.anything_due());
        // Quitting: no more waiting
        s.hurry();
        assert_eq!(s.take_due(), Ok(1));
        assert_eq!(s.take_due(), Err(None));
    }
}
