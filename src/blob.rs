//! On-demand access to encrypted uploaded files. Uses HTTP range requests so
//! opening a large video only downloads (and decrypts) the parts being read.
//! Decrypted data only ever lives in memory
//!
//! Servers can be far away (a quarter of a second per request isn't
//! unusual), so requests are what's being saved here: sizes come in bulk,
//! pieces being downloaded are never asked for twice, and a file read from
//! start to end is downloaded ahead of the reader

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use futures_util::StreamExt;
use tokio::sync::watch;

use crate::contents::{Contents, Part, whole};
use crate::crypto::{self, CIPHER_CHUNK, PLAIN_CHUNK};
use crate::drive::BlobRef;
use crate::netflux::Client;

/// Pieces (128 KiB) per request: for a program only peeking at a file, at
/// first, and at most once it keeps reading on
const PEEK_CHUNKS: u64 = 1;
const FIRST_CHUNKS: u64 = 8;
const MOST_CHUNKS: u64 = 32;
/// Reads up to this size at the start of a file are taken for peeking (file
/// managers looking at what kind of file it is)
const PEEK_SIZE: u32 = 16 * 1024;
/// Sizes asked for per request
const SIZES_PER_REQUEST: usize = 2000;
const SIZES_AT_ONCE: usize = 4;
/// Longest wait for the sizes of the whole drive before asking for one
/// file's
const SIZES_WAIT: Duration = Duration::from_secs(10);
/// Downloads allowed at once (eg while a file manager makes thumbnails in a
/// big folder); the "Parallel downloads" setting, kept low so the server isn't
/// overloaded
static MAX_DOWNLOADS: AtomicUsize = AtomicUsize::new(crate::config::DEFAULT_DOWNLOADS);

/// Change how many downloads may run at once; applies to new downloads
pub fn set_max_downloads(n: usize) {
    let range = crate::config::DOWNLOADS_RANGE;
    MAX_DOWNLOADS.store(n.clamp(*range.start(), *range.end()), Ordering::Relaxed);
}

pub fn max_downloads() -> usize {
    MAX_DOWNLOADS.load(Ordering::Relaxed)
}

/// Longest wait for the server to start answering, or to go on
const STALLED: Duration = Duration::from_secs(30);
/// Waits before asking again if there's no answer at all
const AGAIN_AFTER: [Duration; 3] = [Duration::from_millis(300), Duration::from_secs(1), Duration::from_secs(3)];
/// Largest file downloaded whole from a server that ignores range requests;
/// bigger ones report an error instead of filling memory
const MAX_WHOLE_FILE: u64 = 64 * 1024 * 1024;

/// Most memory for decrypted file contents: a small part of what the
/// computer has (less when it's short of it, see `Lru::put`)
fn cache_size() -> usize {
    (crate::memory::total() / 64).clamp(64 << 20, 256 << 20) as usize
}
const SMALL_CACHE: usize = 24 << 20;

#[derive(Clone, Copy, Debug)]
pub struct BlobInfo {
    pub total: u64,
    pub meta_len: u64,
    pub plain_size: u64,
}

/// What's known about a file's size without asking the server
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Size {
    Exact(u64),
    /// From the size on the server and the length its metadata should have;
    /// off by the thumbnail some files uploaded in a browser hold. Exact
    /// once the file is opened
    Estimate(u64),
    Unknown,
}

type ChunkKey = (Arc<str>, u64);

/// How far a download has come
#[derive(Default)]
struct Progress {
    /// The file's exact size is known
    size: bool,
    /// Its pieces before this one are in the cache
    ready: u64,
    /// It's over (with the error, if it failed)
    over: Option<std::result::Result<(), String>>,
}

type Flight = watch::Receiver<Progress>;

/// A cheap handle; clones share everything
#[derive(Clone)]
pub struct BlobStore(Arc<Inner>);

struct Inner {
    http: reqwest::Client,
    /// Bounds parallel downloads
    limit: tokio::sync::Semaphore,
    /// Permits `limit` currently hands out in total
    granted: Mutex<usize>,
    info: Mutex<HashMap<Arc<str>, BlobInfo>>,
    /// Encrypted sizes, as the server lists them in bulk (0: it doesn't
    /// have the file)
    totals: Mutex<HashMap<Arc<str>, u64>>,
    /// True while those are being fetched
    listing: watch::Sender<bool>,
    cache: Mutex<Lru>,
    /// Pieces being downloaded
    flights: Mutex<HashMap<ChunkKey, Flight>>,
    /// Where each file was last read, and how much was asked for then:
    /// (next piece if it's read in order, pieces per request)
    reading: Mutex<HashMap<Arc<str>, (u64, u64)>>,
    /// Files are being read whole, not just peeked at: the next one opened
    /// is likely to be, too
    greedy: AtomicBool,
}

/// Decrypted pieces, the least recently used dropped first
struct Lru {
    map: HashMap<ChunkKey, (Bytes, u64)>,
    order: BTreeMap<u64, ChunkKey>,
    tick: u64,
    size: usize,
    max: usize,
}

impl Lru {
    fn new(max: usize) -> Self {
        Lru {
            map: HashMap::new(),
            order: BTreeMap::new(),
            tick: 0,
            size: 0,
            max,
        }
    }
    fn get(&mut self, k: &ChunkKey) -> Option<Bytes> {
        let (data, at) = self.map.get_mut(k)?;
        self.tick += 1;
        if let Some(k) = self.order.remove(at) {
            self.order.insert(self.tick, k);
        }
        *at = self.tick;
        Some(data.clone())
    }
    fn put(&mut self, k: ChunkKey, v: Bytes) {
        self.tick += 1;
        self.size += v.len();
        if let Some((old, at)) = self.map.insert(k.clone(), (v, self.tick)) {
            self.size -= old.len();
            self.order.remove(&at);
        }
        self.order.insert(self.tick, k);
        let max = match self.max > SMALL_CACHE {
            true => crate::memory::share(self.size as u64, SMALL_CACHE as u64, self.max as u64) as usize,
            false => self.max,
        };
        while self.size > max {
            let Some((_, k)) = self.order.pop_first() else { break };
            if let Some((old, _)) = self.map.remove(&k) {
                self.size -= old.len();
            }
        }
    }
}

/// A panic elsewhere doesn't make the cache unusable
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn parse_content_range_total(v: &str) -> Option<u64> {
    // "bytes 0-8191/123456"
    v.rsplit_once('/')?.1.trim().parse().ok()
}

impl BlobStore {
    pub fn new(http: reqwest::Client) -> Self {
        BlobStore(Arc::new(Inner {
            http,
            limit: tokio::sync::Semaphore::new(MAX_DOWNLOADS.load(Ordering::Relaxed)),
            granted: Mutex::new(MAX_DOWNLOADS.load(Ordering::Relaxed)),
            info: Mutex::default(),
            totals: Mutex::default(),
            listing: watch::Sender::new(false),
            cache: Mutex::new(Lru::new(cache_size())),
            flights: Mutex::default(),
            reading: Mutex::default(),
            greedy: AtomicBool::new(false),
        }))
    }

    /// Bring the number of download slots in line with the setting; slots
    /// in use are taken away once they're free
    fn follow_max_downloads(&self) {
        let want = MAX_DOWNLOADS.load(Ordering::Relaxed);
        let mut granted = lock(&self.0.granted);
        if want > *granted {
            self.0.limit.add_permits(want - *granted);
            *granted = want;
        } else if want < *granted {
            let surplus = (*granted - want) as u32;
            if let Ok(p) = self.0.limit.try_acquire_many(surplus) {
                p.forget();
                *granted = want;
            }
        }
    }

    /// What's known about the size of `blob` right now
    pub fn size(&self, blob: &BlobRef) -> Size {
        if let Some(i) = lock(&self.0.info).get(&blob.url) {
            return Size::Exact(i.plain_size);
        }
        match lock(&self.0.totals).get(&blob.url) {
            Some(0) => Size::Exact(0),
            Some(total) => Size::Estimate(crypto::blob_plain_size(*total, blob.meta_guess as u64)),
            None => Size::Unknown,
        }
    }

    /// The size of `blob` for a listing, without a request of its own if
    /// the drive's sizes are known (or on their way)
    pub async fn listed_size(&self, blob: &BlobRef) -> Result<Size> {
        if self.size(blob) == Size::Unknown {
            let mut listing = self.0.listing.subscribe();
            let _ = tokio::time::timeout(SIZES_WAIT, listing.wait_for(|busy| !*busy)).await;
        }
        match self.size(blob) {
            Size::Unknown => Ok(Size::Exact(self.info(blob).await?.plain_size)),
            s => Ok(s),
        }
    }

    /// Sizes are about to be fetched: listings wait for them
    pub fn expect_sizes(&self) {
        self.0.listing.send_replace(true);
    }

    /// Fetch the sizes of these files in bulk: thousands per request
    pub async fn fetch_sizes(&self, client: &Client, urls: Vec<Arc<str>>) {
        let unknown: Vec<(String, Arc<str>)> = {
            let (info, totals) = (lock(&self.0.info), lock(&self.0.totals));
            urls.into_iter()
                .filter(|u| !info.contains_key(u) && !totals.contains_key(u))
                .filter_map(|u| Some((u.rsplit('/').next()?.to_string(), u.clone())))
                .collect()
        };
        let mut requests = futures_util::stream::FuturesUnordered::new();
        let mut parts = unknown.chunks(SIZES_PER_REQUEST);
        let ask = |part: &[(String, Arc<str>)]| {
            let part = part.to_vec();
            async move {
                let channels: Vec<String> = part.iter().map(|(c, _)| c.clone()).collect();
                let sizes = client.file_sizes(&channels).await;
                (part, sizes)
            }
        };
        requests.extend(parts.by_ref().take(SIZES_AT_ONCE).map(ask));
        while let Some((part, sizes)) = requests.next().await {
            requests.extend(parts.next().map(ask));
            match sizes {
                Ok(sizes) => {
                    let mut totals = lock(&self.0.totals);
                    for (channel, url) in part {
                        totals.insert(url.clone(), sizes.get(&channel).copied().unwrap_or(0));
                    }
                }
                Err(e) => {
                    // Asked for one by one then
                    log::warn!("couldn't get the sizes of the files: {e:#}");
                    break;
                }
            }
        }
        self.0.listing.send_replace(false);
    }

    /// The details of a file that was just uploaded
    pub fn known(&self, url: &Arc<str>, info: BlobInfo) {
        lock(&self.0.info).insert(url.clone(), info);
    }

    /// A file that was just uploaded: its size, and its contents as long as
    /// there's room, so it isn't downloaded again
    pub fn remember(&self, url: &Arc<str>, info: BlobInfo, contents: &Contents) {
        self.known(url, info);
        struct Shared(Arc<Vec<u8>>);
        impl AsRef<[u8]> for Shared {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        let mut cache = lock(&self.0.cache);
        // A file that would push everything else out isn't kept
        if contents.len() > cache.max as u64 / 4 {
            return;
        }
        for i in 0..contents.pages() {
            if let Part::Here(page) = contents.part(i) {
                cache.put((url.clone(), i), Bytes::from_owner(Shared(whole(page, contents.page_len(i)))));
            }
        }
    }

    /// Fetch `bytes=start-end` (inclusive), handing over what has arrived so
    /// far as it comes in: `got` is given the file's total size and the
    /// bytes it hasn't taken out yet
    async fn range(&self, url: &str, start: u64, end: u64, mut got: impl FnMut(u64, &mut Vec<u8>) -> Result<()>) -> Result<()> {
        self.follow_max_downloads();
        let _permit = self.0.limit.acquire().await?;
        let stalled = |_| anyhow!("the server took too long to answer");
        // The connection may just have dropped, and be back in a moment
        let mut again = AGAIN_AFTER.iter();
        let mut resp = loop {
            let request = self.0.http.get(url).header("Range", format!("bytes={start}-{end}")).send();
            let res = tokio::time::timeout(STALLED, request).await.map_err(stalled)?;
            let passing = match &res {
                Ok(r) => matches!(r.status().as_u16(), 502..=504),
                Err(_) => true,
            };
            match again.next().filter(|_| passing) {
                Some(wait) => tokio::time::sleep(*wait).await,
                None => break res.context("blob request failed")?,
            }
        };
        // A server that ignores ranges sends the whole file
        let (total, whole) = match resp.status().as_u16() {
            206 => {
                let range = resp.headers().get("content-range").and_then(|v| v.to_str().ok());
                let total = range.and_then(parse_content_range_total);
                (total.ok_or_else(|| anyhow!("server did not report the file size"))?, false)
            }
            200 => (0, true),
            404 => bail!("file not found on server (deleted?)"),
            s => bail!("server answered {s} for a file"),
        };
        let limit = if whole { MAX_WHOLE_FILE } else { end - start + 1 };
        let mut buf = Vec::new();
        let mut received = 0;
        while let Some(part) = tokio::time::timeout(STALLED, resp.chunk()).await.map_err(stalled)?? {
            received += part.len() as u64;
            if received > limit {
                bail!(match whole {
                    true => "the server doesn't support partial downloads and this file is too big to download whole",
                    false => "the server sent more data than expected",
                });
            }
            buf.extend_from_slice(&part);
            if !whole {
                got(total, &mut buf)?;
            }
        }
        if whole {
            buf.truncate((end + 1).min(received) as usize);
            buf.drain(..(start as usize).min(buf.len()));
            got(received, &mut buf)?;
        }
        Ok(())
    }

    /// The start of a file: its exact size, and its first `chunks` pieces
    /// while at it
    async fn fetch_head(&self, blob: &BlobRef, chunks: u64, progress: &watch::Sender<Progress>) -> Result<()> {
        // The metadata's length is only known once it's here; a little more
        // than expected costs nothing
        let end = (2 + blob.meta_guess as u64 + 64).max(1024) + chunks * CIPHER_CHUNK;
        let mut info: Option<BlobInfo> = None;
        let mut next = 0;
        self.range(&blob.url, 0, end - 1, |total, buf| {
            if info.is_none() {
                if buf.len() < 2 {
                    return Ok(());
                }
                let meta_len = u16::from_be_bytes([buf[0], buf[1]]) as u64;
                let start = 2 + meta_len;
                if total < start {
                    bail!("file is truncated");
                }
                // (If the metadata is longer than what was asked for, it's
                // not looked at)
                if (buf.len() as u64) < start && start <= end {
                    return Ok(());
                }
                if buf.len() as u64 >= start {
                    // Sanity check the key once: the metadata box must decrypt
                    crypto::blob_decrypt_meta(&buf[2..start as usize], &blob.key)
                        .context("cannot decrypt file (wrong key?)")?;
                    buf.drain(..start as usize);
                }
                let i = BlobInfo {
                    total,
                    meta_len,
                    plain_size: crypto::blob_plain_size(total, meta_len),
                };
                info = Some(i);
                lock(&self.0.info).insert(blob.url.clone(), i);
                progress.send_modify(|p| p.size = true);
                if start > end {
                    buf.clear();
                }
            }
            match info {
                Some(i) if 2 + i.meta_len <= end => self.store_arrived(blob, &i, &mut next, buf, progress),
                _ => {
                    buf.clear();
                    Ok(())
                }
            }
        })
        .await?;
        match info {
            Some(_) => Ok(()),
            None => bail!("file is truncated"),
        }
    }

    /// Put the pieces that are complete in `buf`, which starts at piece
    /// `next`, into the cache
    fn store_arrived(&self, blob: &BlobRef, info: &BlobInfo, next: &mut u64, buf: &mut Vec<u8>, progress: &watch::Sender<Progress>) -> Result<()> {
        let body = info.total - 2 - info.meta_len;
        let mut taken = 0;
        loop {
            // (The last piece of the file is shorter)
            let len = body.saturating_sub(*next * CIPHER_CHUNK).min(CIPHER_CHUNK) as usize;
            if len == 0 || buf.len() - taken < len {
                break;
            }
            let plain = crypto::blob_decrypt_chunk(&buf[taken..taken + len], *next, &blob.key)?;
            lock(&self.0.cache).put((blob.url.clone(), *next), plain.into());
            taken += len;
            *next += 1;
        }
        if taken > 0 {
            buf.drain(..taken);
            progress.send_modify(|p| p.ready = *next);
        }
        Ok(())
    }

    /// Whether an uploaded file is on the server: the right size, and its
    /// start and end readable with its key (the end only is if every piece
    /// before it arrived)
    pub async fn check(&self, info: &crate::server::ServerInfo, file: &crate::upload::Uploaded) -> Result<bool> {
        let url = format!("{}{}", info.file_host, crate::hash::blob_path(&file.channel));
        let want = 2 + file.info.meta_len;
        let (mut size, mut start) = (0, Vec::new());
        let sent = self
            .range(&url, 0, want - 1, |total, buf| {
                size = total;
                start.append(buf);
                Ok(())
            })
            .await;
        match sent {
            Ok(()) => {}
            Err(e) if e.to_string().contains("not found") => return Ok(false),
            Err(e) => return Err(e),
        }
        let meta = start.get(2..want as usize);
        if size != file.info.total || !meta.is_some_and(|m| crypto::blob_decrypt_meta(m, &file.key).is_ok()) {
            return Ok(false);
        }
        if file.info.plain_size <= PLAIN_CHUNK {
            return Ok(true);
        }
        let last = file.info.plain_size.div_ceil(PLAIN_CHUNK) - 1;
        let mut end = Vec::new();
        self.range(&url, want + last * CIPHER_CHUNK, size - 1, |_, buf| {
            end.append(buf);
            Ok(())
        })
        .await?;
        Ok(crypto::blob_decrypt_chunk(&end, last, &file.key).is_ok())
    }

    /// Learn the exact size of a blob (one request, cached, which brings
    /// the start of the file too)
    pub async fn info(&self, blob: &BlobRef) -> Result<BlobInfo> {
        let known = || lock(&self.0.info).get(&blob.url).copied();
        if let Some(i) = known() {
            return Ok(i);
        }
        let chunks = match self.0.greedy.load(Ordering::Relaxed) {
            true => FIRST_CHUNKS,
            false => PEEK_CHUNKS,
        };
        // The head counts as pieces 0.. being downloaded, so reads that come
        // in the meantime wait for it
        let head: Vec<u64> = (0..chunks).collect();
        lock(&self.0.reading).entry(blob.url.clone()).or_insert((chunks, chunks));
        let (store, b) = (self.clone(), blob.clone());
        self.fly(blob, &head, |p| p.size, |progress| async move { store.fetch_head(&b, chunks, &progress).await })
            .await?;
        if let Some(i) = known() {
            return Ok(i);
        }
        // The pieces were there already, but not the size
        self.fetch_head(blob, 0, &watch::Sender::default()).await?;
        known().ok_or_else(|| anyhow!("no size after download"))
    }

    /// Run `work`, which brings these pieces of `blob`, as a task of its own
    /// (so it's finished even if whoever asked gives up), and wait for it to
    /// get far `enough`. If the first piece is on its way already, wait for
    /// that instead
    async fn fly<F>(
        &self,
        blob: &BlobRef,
        chunks: &[u64],
        enough: impl Fn(&Progress) -> bool,
        work: impl FnOnce(Arc<watch::Sender<Progress>>) -> F,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        let Some(first) = chunks.first() else { return Ok(()) };
        let mut flight = {
            let mut flights = lock(&self.0.flights);
            match flights.get(&(blob.url.clone(), *first)) {
                Some(f) => f.clone(),
                None => {
                    let (tx, rx) = watch::channel(Progress::default());
                    let tx = Arc::new(tx);
                    let keys: Vec<ChunkKey> = chunks
                        .iter()
                        .map(|c| (blob.url.clone(), *c))
                        .filter(|k| !flights.contains_key(k))
                        .collect();
                    for k in &keys {
                        flights.insert(k.clone(), rx.clone());
                    }
                    let store = self.clone();
                    let work = work(tx.clone());
                    tokio::spawn(async move {
                        let res = work.await.map_err(|e| format!("{e:#}"));
                        let mut flights = lock(&store.0.flights);
                        for k in &keys {
                            flights.remove(k);
                        }
                        drop(flights);
                        tx.send_modify(|p| p.over = Some(res));
                    });
                    rx
                }
            }
        };
        match flight.wait_for(|p| p.over.is_some() || enough(p)).await {
            Ok(p) => match &p.over {
                Some(Err(e)) if !enough(&p) => bail!("{e}"),
                _ => Ok(()),
            },
            Err(_) => bail!("the download was interrupted"),
        }
    }

    /// Download `count` pieces from `idx` on (fewer, if some of them are
    /// there or on their way already); returns once the first one is there
    async fn fetch_chunks(&self, blob: &BlobRef, info: BlobInfo, idx: u64, count: u64) -> Result<()> {
        let n_chunks = info.plain_size.div_ceil(PLAIN_CHUNK).max(1);
        let mut chunks = vec![idx];
        {
            let (cache, flights) = (lock(&self.0.cache), lock(&self.0.flights));
            for c in idx + 1..(idx + count).min(n_chunks) {
                let key = (blob.url.clone(), c);
                if cache.map.contains_key(&key) || flights.contains_key(&key) {
                    break;
                }
                chunks.push(c);
            }
        }
        let start = 2 + info.meta_len + idx * CIPHER_CHUNK;
        let end = (start + chunks.len() as u64 * CIPHER_CHUNK).min(info.total);
        if end <= start {
            bail!("read past the end of the file");
        }
        let (store, b) = (self.clone(), blob.clone());
        self.fly(blob, &chunks, |p| p.ready > idx, |progress| async move {
            let mut next = idx;
            let arrived = |_, buf: &mut Vec<u8>| store.store_arrived(&b, &info, &mut next, buf, &progress);
            store.range(&b.url, start, end - 1, arrived).await
        })
        .await
    }

    /// How many pieces to ask for when `idx` is missing, and whether to
    /// fetch more after that right away
    fn plan(&self, blob: &BlobRef, idx: u64, size: u32) -> u64 {
        let mut reading = lock(&self.0.reading);
        // Only files being read matter; forget about the rest now and then
        if reading.len() > 1000 {
            reading.clear();
        }
        let peek = idx == 0 && size <= PEEK_SIZE;
        if !peek {
            self.0.greedy.store(true, Ordering::Relaxed);
        }
        let count = match reading.get(&blob.url) {
            Some((next, count)) if *next == idx => (count * 2).clamp(FIRST_CHUNKS, MOST_CHUNKS),
            _ if peek => PEEK_CHUNKS,
            _ => FIRST_CHUNKS,
        };
        reading.insert(blob.url.clone(), (idx + count, count));
        count
    }

    async fn chunk(&self, blob: &BlobRef, info: &BlobInfo, idx: u64, size: u32) -> Result<Bytes> {
        let key = (blob.url.clone(), idx);
        let mut error = None;
        // Again if it was pushed out before we got to it
        for _ in 0..3 {
            if let Some(c) = lock(&self.0.cache).get(&key) {
                self.read_ahead(blob, info, idx);
                return Ok(c);
            }
            if let Some(e) = error.take() {
                return Err(e);
            }
            let waiting = lock(&self.0.flights).contains_key(&key);
            let count = if waiting { 1 } else { self.plan(blob, idx, size) };
            error = self.fetch_chunks(blob, *info, idx, count).await.err();
        }
        Err(error.unwrap_or_else(|| anyhow!("chunk missing after download")))
    }

    /// Being read in order, and half of what was fetched last is used up:
    /// get the next part before it's needed
    fn read_ahead(&self, blob: &BlobRef, info: &BlobInfo, idx: u64) {
        let (next, count) = {
            let mut reading = lock(&self.0.reading);
            let Some((next, count)) = reading.get_mut(&blob.url) else { return };
            let n_chunks = info.plain_size.div_ceil(PLAIN_CHUNK);
            if *count < FIRST_CHUNKS || *next >= n_chunks || idx >= *next || idx + count.div_ceil(2) < *next {
                return;
            }
            let start = *next;
            *count = (*count * 2).min(MOST_CHUNKS);
            *next += *count;
            (start, *count)
        };
        let (store, b, info) = (self.clone(), blob.clone(), *info);
        tokio::spawn(async move {
            if let Err(e) = store.fetch_chunks(&b, info, next, count).await {
                log::debug!("reading ahead: {e:#}");
            }
        });
    }

    /// Programs are reading files whole, rather than peeking at them
    pub fn reading_whole_files(&self) -> bool {
        self.0.greedy.load(Ordering::Relaxed)
    }

    /// A file was closed after only its start was looked at
    pub fn only_peeked(&self) {
        self.0.greedy.store(false, Ordering::Relaxed);
    }

    pub async fn read(&self, blob: &BlobRef, offset: u64, size: u32) -> Result<Vec<u8>> {
        let info = self.info(blob).await?;
        if offset >= info.plain_size || size == 0 {
            return Ok(Vec::new());
        }
        let end = (offset + size as u64).min(info.plain_size);
        let mut out = Vec::with_capacity((end - offset) as usize);
        let mut pos = offset;
        while pos < end {
            let idx = pos / PLAIN_CHUNK;
            let chunk = self.chunk(blob, &info, idx, size).await?;
            let in_chunk = (pos - idx * PLAIN_CHUNK) as usize;
            let take = ((end - pos) as usize).min(chunk.len().saturating_sub(in_chunk));
            if take == 0 {
                break;
            }
            out.extend_from_slice(&chunk[in_chunk..in_chunk + take]);
            pos += take as u64;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_slots_follow_the_setting() {
        let store = BlobStore::new(reqwest::Client::new());
        set_max_downloads(5);
        store.follow_max_downloads();
        assert_eq!(store.0.limit.available_permits(), 5);
        set_max_downloads(2);
        store.follow_max_downloads();
        assert_eq!(store.0.limit.available_permits(), 2);
        // Out of range values are clamped
        set_max_downloads(0);
        store.follow_max_downloads();
        assert_eq!(store.0.limit.available_permits(), 1);
        set_max_downloads(crate::config::DEFAULT_DOWNLOADS);
    }

    #[test]
    fn cache_drops_the_least_recently_used() {
        let mut c = Lru::new(30);
        let key = |i: u64| -> ChunkKey { ("u".into(), i) };
        for i in 0..3 {
            c.put(key(i), vec![i as u8; 10].into());
        }
        assert!(c.get(&key(0)).is_some());
        c.put(key(3), vec![3; 10].into());
        assert!(c.get(&key(1)).is_none(), "the oldest unused one went");
        assert!(c.get(&key(0)).is_some() && c.get(&key(2)).is_some() && c.get(&key(3)).is_some());
        // Replaced, not counted twice
        c.put(key(3), vec![4; 10].into());
        assert_eq!((c.size, c.order.len(), c.map.len()), (30, 3, 3));
    }
}
