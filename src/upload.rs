//! Uploading files the way CryptPad's web client does
//! (`www/common/outer/upload.js`, `src/common/rpc.js`)
//!
//! 1. RPC `UPLOAD_STATUS` opens an upload of the expected size (cancelling
//!    a stale one first)
//! 2. `/api/auth` gives an upload cookie for the file, against a signature
//! 3. each encrypted piece is POSTed to `/upload-blob`, signed over the
//!    current cookie; every answer carries the next cookie
//! 4. RPC `OWNED_UPLOAD_COMPLETE` turns it into a file owned by the user
//! 5. RPC `PIN` keeps it in the user's storage (`pin`, many at a time)
//!
//! RPCs are signed with the account's key (`edPrivate` in the user's drive)
//!
//! An account can only upload one file at a time, one piece after the other
//! (the server's rules), so what's left to save is round trips: pieces are
//! as big as the server takes, and what can be asked for ahead is (the first
//! half of step 2, see `prepare`) or at the same time (1 and 2)

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::crypto;
use crate::netflux::Client;
use crate::server::ServerInfo;

/// Longest wait for one piece to upload
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
/// Most the server takes at once: 175,000 characters of base64
const PIECE: usize = 175_000 / 4 * 3;
/// Longest wait for an upload from another device to finish. That's for one
/// that doesn't say it's still at it (see `SIGN_EVERY`): a browser, or a
/// device that crashed
const OTHERS_TURN: Duration = Duration::from_secs(600);
/// If it looks like it was ours, before the app was started again
const OURS_BEFORE: Duration = Duration::from_secs(15);
/// How often to look whether it's done, at first, and at most
const LOOK_AGAIN: Duration = Duration::from_millis(300);
const LOOK_AGAIN_MAX: Duration = Duration::from_secs(5);
/// While uploading, the app tells the account's other devices that run it
/// this often, over a channel the server doesn't store (it doesn't say how
/// to find out, and large files take hours). Two missed ones are fine
const SIGN_EVERY: Duration = Duration::from_secs(10);
const SIGN_GOOD_FOR: Duration = Duration::from_secs(35);
/// While another device is uploading too, we leave it a gap after each file,
/// until it hasn't been seen for this long
const GAP: Duration = Duration::from_millis(700);
const SHARE_FOR: Duration = Duration::from_secs(20);
/// The server forgets a login challenge after a minute
const CHALLENGE_GOOD_FOR: Duration = Duration::from_secs(45);
/// The server forgets an upload that nothing was sent for in 5 minutes (and
/// the cookie for the next piece, too)
const FORGOTTEN_AFTER: Duration = Duration::from_secs(280);
const KEEP_ALIVE_EVERY: Duration = Duration::from_secs(100);
/// Waits before sending a piece again
const RESEND_MIN: Duration = Duration::from_secs(1);
const RESEND_MAX: Duration = Duration::from_secs(10);

/// The account's signing key, from the user's drive (`edPublic`,
/// `edPrivate`)
#[derive(Clone)]
pub struct Account {
    pub ed_public: String,
    seed: [u8; 32],
}

impl Account {
    pub fn from_drive(doc: &Value) -> Option<Account> {
        let ed_public = doc.get("edPublic")?.as_str()?.to_string();
        let private = crypto::b64_decode(doc.get("edPrivate")?.as_str()?).ok()?;
        if private.len() != 64 || crypto::b64_decode(&ed_public).ok()?.len() != 32 {
            return None;
        }
        let seed: [u8; 32] = private[..32].try_into().ok()?;
        // The secret must match the public key
        let key = SigningKey::from_bytes(&seed);
        (crypto::b64_encode(key.verifying_key().as_bytes()) == ed_public).then_some(Account { ed_public, seed })
    }

    fn key(&self) -> SigningKey {
        SigningKey::from_bytes(&self.seed)
    }
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account").field("ed_public", &self.ed_public).finish_non_exhaustive()
    }
}

/// The account's storage is used up
#[derive(Debug)]
pub struct StorageFull;

impl std::fmt::Display for StorageFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("your CryptPad storage is full")
    }
}

impl std::error::Error for StorageFull {}

/// Signed RPC calls over the websocket
pub struct Rpc {
    client: Client,
    account: Account,
    /// The current session cookie
    cookie: Mutex<Option<String>>,
}

impl Rpc {
    pub fn new(client: Client, account: Account) -> Self {
        Rpc {
            client,
            account,
            cookie: Mutex::new(None),
        }
    }

    /// `[sig, edPublic, cookie, command, msg]`, signed over
    /// `JSON.stringify([cookie, command, msg])`
    fn signed(&self, cookie: &Value, command: &str, msg: &Value) -> Value {
        let text = json!([cookie, command, msg]).to_string();
        let sig = self.account.key().sign(text.as_bytes());
        json!([crypto::b64_encode(&sig.to_bytes()), self.account.ed_public, cookie, command, msg])
    }

    async fn fetch_cookie(&self) -> Result<String> {
        let resp = self.client.rpc_raw(self.signed(&Value::Null, "COOKIE", &json!(""))).await?;
        match resp.get(1).and_then(Value::as_str) {
            Some("ERROR") | None => bail!("the server refused to start a session: {:?}", resp.get(2)),
            Some(c) => Ok(c.to_string()),
        }
    }

    /// The session cookie, starting a session if there's none (or only the
    /// one that was just refused)
    async fn cookie(&self, refused: Option<&str>) -> Result<String> {
        let mut cookie = self.cookie.lock().await;
        match &*cookie {
            Some(c) if Some(c.as_str()) != refused => Ok(c.clone()),
            _ => {
                let c = self.fetch_cookie().await?;
                *cookie = Some(c.clone());
                Ok(c)
            }
        }
    }

    /// Call `command`; returns the results (the answer after txid and
    /// cookie). Calls may run side by side
    pub async fn call(&self, command: &str, msg: Value) -> Result<Vec<Value>> {
        let mut current = self.cookie(None).await?;
        for attempt in 0..2 {
            let resp = self.client.rpc_raw(self.signed(&Value::String(current.clone()), command, &msg)).await?;
            match resp.get(1).and_then(Value::as_str) {
                Some("ERROR") => {
                    let code = resp.get(2).map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string()));
                    if code.as_deref() == Some("NO_COOKIE") && attempt == 0 {
                        current = self.cookie(Some(&current)).await?;
                        continue;
                    }
                    let code = code.unwrap_or_default();
                    if code.contains("OVER_LIMIT") || code.contains("NOT_ENOUGH_SPACE") {
                        return Err(StorageFull.into());
                    }
                    bail!("{command} failed: {code}");
                }
                Some(c) if c.contains('|') => *self.cookie.lock().await = Some(c.to_string()),
                _ => {}
            }
            return Ok(resp.get(2..).map(<[Value]>::to_vec).unwrap_or_default());
        }
        bail!("{command} failed: no session")
    }

    /// Keep these files in the user's storage
    pub async fn pin(&self, channels: &[String]) -> Result<()> {
        self.call("PIN", json!(channels)).await.map(drop)
    }

    /// The account's storage: bytes used, and the limit
    pub async fn storage(&self) -> Result<(u64, u64)> {
        let (used, limit) = tokio::try_join!(self.call("GET_TOTAL_SIZE", json!("")), self.call("GET_LIMIT", json!("")))?;
        let number = |v: &[Value]| {
            let first = v.first().and_then(|v| v.as_array().and_then(|a| a.first()).or(Some(v)));
            first.and_then(|n| n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)))
        };
        number(&used).zip(number(&limit)).ok_or_else(|| anyhow!("unexpected answer about storage"))
    }

    pub fn account(&self) -> &Account {
        &self.account
    }
}

/// Everything needed to upload, for the current connection
pub struct Uploader {
    pub http: reqwest::Client,
    pub info: ServerInfo,
    pub rpc: Rpc,
    pub turn: Arc<Turn>,
}

/// Whose upload the server is busy with (it takes one at a time per
/// account, from all devices). Kept from one connection to the next
#[derive(Default)]
pub struct Turn {
    /// Bytes uploaded in all, to tell how fast it goes
    pub sent: AtomicU64,
    /// One of ours, not finished
    ours: AtomicBool,
    /// When the last one of ours finished
    done: std::sync::Mutex<Option<Instant>>,
    /// When another device was last seen uploading
    other: std::sync::Mutex<Option<Instant>>,
    /// When one last said so itself
    sign: std::sync::Mutex<Option<Instant>>,
}

/// Exists while we upload. If it's still there when the app starts, the
/// upload that's in the way is likely ours
fn marker() -> std::path::PathBuf {
    dirs::runtime_dir().unwrap_or_else(std::env::temp_dir).join(format!("{}.uploading", crate::APP_ID))
}

impl Turn {
    fn within(at: &std::sync::Mutex<Option<Instant>>, time: Duration) -> bool {
        at.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some_and(|t| t.elapsed() < time)
    }
    fn now(at: &std::sync::Mutex<Option<Instant>>) {
        *at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    }
    /// Another device says it's uploading
    pub fn heard(&self) {
        Self::now(&self.sign);
    }
    /// We'd like to upload, but another device is
    pub fn waiting(&self) -> bool {
        !self.ours.load(Ordering::Relaxed) && Self::within(&self.other, LOOK_AGAIN_MAX + Duration::from_secs(2))
    }
    /// Our own upload is going on now (or isn't any more)
    fn set_ours(&self, ours: bool) {
        let was = self.ours.swap(ours, Ordering::Relaxed);
        if ours {
            if let Err(e) = std::fs::write(marker(), b"") {
                log::debug!("couldn't leave a note about the upload: {e}");
            }
        } else if was {
            let _ = std::fs::remove_file(marker());
        }
    }
    fn sharing(&self) -> bool {
        Self::within(&self.other, SHARE_FOR)
    }
    /// Nobody else will have started one since our last
    fn just_done(&self) -> bool {
        Self::within(&self.done, Duration::from_secs(2)) && !self.sharing()
    }
}

/// The largest file whose encrypted form fits the server's `max_upload`
/// (metadata of at most 64 KiB, and 16 bytes per piece)
pub fn largest_file(max_upload: u64) -> u64 {
    max_upload.saturating_sub(70_000) / crypto::CIPHER_CHUNK * crypto::PLAIN_CHUNK
}

/// A file now stored on the server
pub struct Uploaded {
    /// `/file/#/2/file/<key>/`
    pub href: String,
    /// The blob id (48 hex)
    pub channel: String,
    pub key: [u8; 32],
    pub info: crate::blob::BlobInfo,
}

/// Where the HTTP API lives: the origin of the websocket URL
/// (`getApiOrigin` in http-command.js)
fn api_origin(info: &ServerInfo) -> String {
    let ws = &info.ws_url;
    let (scheme, rest) = if let Some(r) = ws.strip_prefix("wss://") {
        ("https", r)
    } else if let Some(r) = ws.strip_prefix("ws://") {
        ("http", r)
    } else {
        return info.origin.clone();
    };
    let host = rest.split('/').next().unwrap_or(rest);
    format!("{scheme}://{host}")
}

/// What a file needs before it's uploaded, none of which depends on the file
pub struct Prepared {
    key_str: String,
    keys: crypto::FileKeys,
    challenge: Challenge,
}

/// First half of the `/api/auth` handshake for `UPLOAD_COOKIE`
struct Challenge {
    txid: String,
    /// What to sign: our request plus the server's `txid` and `date`
    text: String,
    at: Instant,
}

async fn auth(http: &reqwest::Client, info: &ServerInfo, body: String) -> Result<Value> {
    http.post(format!("{}/api/auth/", api_origin(info)))
        .header("Content-Type", "application/json")
        .body(body)
        .timeout(CHUNK_TIMEOUT)
        .send()
        .await?
        .json()
        .await
        .context("unexpected answer from /api/auth")
}

/// Ask for a challenge for uploading file `id`
async fn challenge(http: &reqwest::Client, info: &ServerInfo, account: &Account, id: &str) -> Result<Challenge> {
    let at = Instant::now();
    let nonce = crypto::b64_encode(&crypto::random_bytes::<24>()?);
    let s = |v: &str| Value::String(v.to_string()).to_string();
    // Written by hand to keep the key order the server will sign
    let request = format!(
        r#"{{"command":"UPLOAD_COOKIE","id":{},"publicKey":{},"nonce":{}}}"#,
        s(id),
        s(&account.ed_public),
        s(&nonce)
    );
    let first = auth(http, info, request.clone()).await?;
    let (Some(txid), Some(date)) = (first.get("txid").and_then(Value::as_str), first.get("date").and_then(Value::as_str))
    else {
        bail!("the server refused the upload: {first}");
    };
    Ok(Challenge {
        txid: txid.to_string(),
        text: format!(
            r#"{}"txid":{},"date":{}}}"#,
            request.trim_end_matches('}').to_string() + ",",
            s(txid),
            s(date)
        ),
        at,
    })
}

/// Second half: the signed challenge gives the first upload cookie
async fn upload_cookie(http: &reqwest::Client, info: &ServerInfo, account: &Account, c: &Challenge) -> Result<String> {
    let sig = account.key().sign(c.text.as_bytes());
    let body = json!({ "sig": crypto::b64_encode(&sig.to_bytes()), "txid": c.txid }).to_string();
    let second = auth(http, info, body).await?;
    second
        .get("cookie")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("the server refused the upload: {second}"))
}

/// The `name`, MIME `type` and owner the web client stores in a file
pub fn metadata(name: &str, mime: &str, owner: &str) -> String {
    // JSON.stringify of {name, type, owners}, in that order
    let s = |v: &str| Value::String(v.to_string()).to_string();
    format!(r#"{{"name":{},"type":{},"owners":[{}]}}"#, s(name), s(mime), s(owner))
}

impl Uploader {
    /// Get ready for the next file (while another one is uploading)
    pub async fn prepare(&self) -> Result<Prepared> {
        let (key_str, keys) = crypto::new_file_key()?;
        let challenge = challenge(&self.http, &self.info, self.rpc.account(), &keys.channel).await?;
        Ok(Prepared {
            key_str,
            keys,
            challenge,
        })
    }

    /// Open an upload as soon as the server lets us; returns the first
    /// cookie. If one is in the way, it's cancelled after `patience`: it may
    /// be a browser or another computer uploading to the same account, or
    /// left over from something that crashed
    async fn take_turn(&self, status: Value, account: &Account, id: &str, patience: Duration) -> Result<String> {
        let patience = match marker().exists() {
            true => patience.min(OURS_BEFORE),
            false => patience,
        };
        let mut until = Instant::now() + patience;
        let mut again = LOOK_AGAIN;
        loop {
            let pending = self.rpc.call("UPLOAD_STATUS", status.clone()).await?;
            if pending.first() != Some(&Value::Bool(true)) {
                break;
            }
            if Turn::within(&self.turn.sign, SIGN_GOOD_FOR) {
                until = until.max(Instant::now() + SIGN_GOOD_FOR);
            }
            if Instant::now() >= until {
                self.rpc.call("UPLOAD_CANCEL", status.clone()).await?;
            } else {
                if !self.turn.sharing() {
                    log::info!("another upload to this account is going on; taking turns");
                }
                Turn::now(&self.turn.other);
                tokio::time::sleep(again).await;
                again = (again * 5 / 4).min(LOOK_AGAIN_MAX);
            }
        }
        // (Only now: a new cookie ends any other upload)
        let c = challenge(&self.http, &self.info, account, id).await?;
        upload_cookie(&self.http, &self.info, account, &c).await
    }

    /// The channel on which the account's devices say that they're uploading
    /// (34 characters: the server doesn't store those)
    pub fn sign_channel(&self) -> String {
        let secret = [b"cryptpad-mount uploads".as_slice(), &self.rpc.account.seed].concat();
        crypto::sha256_hex(&secret)[..34].to_string()
    }

    /// Say now and then that we're uploading, for as long as this runs
    pub async fn keep_signing(current: impl Fn() -> Option<Arc<Uploader>>) {
        loop {
            tokio::time::sleep(SIGN_EVERY).await;
            if let Some(up) = current()
                && let Err(e) = up.rpc.client.broadcast(&up.sign_channel(), "uploading").await
            {
                log::debug!("couldn't tell other devices about the upload: {e:#}");
            }
        }
    }

    /// Open an upload of at least `least` bytes of contents. It may become
    /// more: as much as the server allows, and is `free` in the account
    pub async fn open(self: &Arc<Self>, ready: Option<Prepared>, name: &str, mime: &str, least: u64, free: u64) -> Result<Upload> {
        let account = self.rpc.account().clone();
        let ready = match ready.filter(|r| r.challenge.at.elapsed() < CHALLENGE_GOOD_FOR) {
            Some(r) => r,
            None => self.prepare().await?,
        };
        let Prepared { key_str, keys, challenge: c } = ready;
        let meta = crypto::encrypt_file_metadata(&metadata(name, mime, &account.ed_public), &keys.crypt_key)?;
        let id = keys.channel.clone();
        let exact = stored_size(meta.len() as u64, least);
        // (It has to be less than what's left)
        let size = exact.max(free.saturating_sub(1).min(self.info.max_upload));

        // 1. Open the upload, and 2. get the first cookie
        let status = json!({ "id": id, "size": size });
        let turn = &self.turn;
        let cookie = if turn.ours.load(Ordering::Relaxed) {
            // Our last one didn't finish: cleared away
            self.take_turn(status, &account, &id, Duration::ZERO).await?
        } else if turn.just_done() && !marker().exists() {
            // Nobody else will have started one: both at the same time
            let open = self.rpc.call("UPLOAD_STATUS", status.clone());
            let (pending, cookie) = tokio::join!(open, upload_cookie(&self.http, &self.info, &account, &c));
            match pending?.first() == Some(&Value::Bool(true)) {
                false => cookie?,
                true => self.take_turn(status, &account, &id, OTHERS_TURN).await?,
            }
        } else {
            if turn.sharing() {
                tokio::time::sleep(GAP).await;
            }
            self.take_turn(status, &account, &id, OTHERS_TURN).await?
        };
        turn.set_ours(true);
        Ok(Upload {
            url: format!("{}/upload-blob/{}/{}", self.info.file_host, &id[..2], id),
            up: self.clone(),
            key_str,
            key: keys.crypt_key,
            id,
            meta_len: meta.len() as u64,
            waiting: meta,
            pages: 0,
            size: 0,
            sent: 0,
            cookie,
            alive: (Instant::now(), SystemTime::now()),
        })
    }
}

/// How big a file of `size` bytes is once encrypted
fn stored_size(meta_len: u64, size: u64) -> u64 {
    meta_len + size + 16 * size.div_ceil(crypto::PLAIN_CHUNK).max(1)
}

/// An upload that's going on. Its contents are handed over page by page, so
/// files of any size take no more memory than a piece or two.
///
/// It survives an interrupted connection for as long as the server keeps it
/// (`FORGOTTEN_AFTER`). Each piece is accepted once, with a cookie that's
/// good for that piece only: so after a lost answer, sending it again tells
/// whether it had arrived
pub struct Upload {
    up: Arc<Uploader>,
    url: String,
    key_str: String,
    key: [u8; 32],
    id: String,
    meta_len: u64,
    /// Encrypted, not sent yet
    waiting: Vec<u8>,
    pages: u64,
    /// Bytes of contents in all
    size: u64,
    /// Bytes sent, encrypted
    sent: u64,
    cookie: String,
    /// When the server last heard of it. (By the clock too: the other stops
    /// while the computer sleeps)
    alive: (Instant, SystemTime),
}

/// Why a piece wasn't accepted
enum Refused {
    Cookie,
    /// There was no (proper) answer: it may have arrived or not
    Unanswered(anyhow::Error),
    Other(anyhow::Error),
}

impl Upload {
    /// The next page. (All but the last must be `PLAIN_CHUNK` long)
    pub fn add(&mut self, page: &[u8]) -> Result<()> {
        self.pages += 1;
        self.size += page.len() as u64;
        self.waiting.extend(crypto::secretbox_seal(page, &crypto::blob_nonce(self.pages), &self.key)?);
        Ok(())
    }

    /// Enough for a piece (and a little more: see `keep_alive`)
    pub fn full(&self) -> bool {
        self.waiting.len() > PIECE
    }

    /// Bytes of the contents that the server has for certain
    pub fn arrived(&self) -> u64 {
        self.sent.saturating_sub(self.meta_len) / crypto::CIPHER_CHUNK * crypto::PLAIN_CHUNK
    }

    /// Send the next piece
    pub async fn send(&mut self) -> Result<()> {
        self.send_bytes(PIECE).await
    }

    /// While there's nothing to send, the server needs a sign of life now
    /// and then: a byte
    pub async fn keep_alive(&mut self) -> Result<()> {
        match self.silent() < KEEP_ALIVE_EVERY || self.waiting.is_empty() {
            true => Ok(()),
            false => self.send_bytes(1).await,
        }
    }

    fn silent(&self) -> Duration {
        self.alive.0.elapsed().max(self.alive.1.elapsed().unwrap_or_default())
    }

    async fn send_bytes(&mut self, most: usize) -> Result<()> {
        let n = self.waiting.len().min(most);
        let mut unsure = false;
        let mut renewed = false;
        let mut delay = RESEND_MIN;
        loop {
            match self.post(&self.waiting[..n]).await {
                Ok(cookie) => {
                    self.cookie = cookie;
                    break;
                }
                // Too old. (It's still ours, so it's cleared away next time)
                Err(Refused::Cookie) if self.forgotten() => bail!("the server has forgotten the upload"),
                // It's been used: the piece had arrived
                Err(Refused::Cookie) if unsure => {
                    self.renew_cookie().await?;
                    break;
                }
                // The server tidies up after the previous file in its own
                // time, which can take our new cookie with it: get another
                Err(Refused::Cookie) if self.sent == 0 && !renewed => {
                    self.renew_cookie().await?;
                    renewed = true;
                }
                // Somebody else started an upload: it's theirs now
                Err(Refused::Cookie) => {
                    self.up.turn.set_ours(false);
                    bail!("another device is uploading to this account");
                }
                Err(Refused::Other(e)) => return Err(e),
                Err(Refused::Unanswered(e)) => {
                    log::info!("sending a piece again: {e:#}");
                    unsure = true;
                    self.pause(&mut delay, e).await?;
                }
            }
        }
        self.waiting.drain(..n);
        self.sent += n as u64;
        self.alive = (Instant::now(), SystemTime::now());
        self.up.turn.sent.fetch_add(n as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Wait before the next try, or give up with `e`
    async fn pause(&self, delay: &mut Duration, e: anyhow::Error) -> Result<()> {
        if self.silent() + *delay > FORGOTTEN_AFTER {
            return Err(e.context("the connection was gone for too long"));
        }
        tokio::time::sleep(*delay).await;
        *delay = (*delay * 2).min(RESEND_MAX);
        Ok(())
    }

    async fn renew_cookie(&mut self) -> Result<()> {
        let up = self.up.clone();
        let account = up.rpc.account();
        let mut delay = RESEND_MIN;
        loop {
            let cookie = async {
                let c = challenge(&up.http, &up.info, account, &self.id).await?;
                upload_cookie(&up.http, &up.info, account, &c).await
            };
            match cookie.await {
                Ok(c) => {
                    self.cookie = c;
                    return Ok(());
                }
                Err(e) => self.pause(&mut delay, e).await?,
            }
        }
    }

    /// Send one piece, signed over the cookie; returns the next cookie
    async fn post(&self, piece: &[u8]) -> std::result::Result<String, Refused> {
        let account = self.up.rpc.account();
        let mut signed = account.key().sign(self.cookie.as_bytes()).to_bytes().to_vec();
        signed.extend_from_slice(self.cookie.as_bytes());
        let body = json!({
            "chunk": crypto::b64_encode(piece),
            "sig": crypto::b64_encode(&signed),
            "edPublic": account.ed_public,
        });
        let unanswered = |e: anyhow::Error| Refused::Unanswered(e.context("no proper answer while uploading"));
        let resp = self.up.http.post(&self.url).json(&body).timeout(CHUNK_TIMEOUT).send().await.map_err(|e| unanswered(e.into()))?;
        let status = resp.status();
        let resp: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => return Err(unanswered(anyhow!("{status}: {e}"))),
        };
        match (resp.get("cookie").and_then(Value::as_str), resp.get("error").and_then(Value::as_str)) {
            (Some(c), None) => Ok(c.to_string()),
            (_, Some("INVALID_COOKIE")) => Err(Refused::Cookie),
            (_, Some(e)) if e.contains("OVER_LIMIT") => Err(Refused::Other(StorageFull.into())),
            (_, Some(e)) => Err(Refused::Other(anyhow!("upload refused: {e}"))),
            (None, None) => Err(unanswered(anyhow!("{status}"))),
        }
    }

    /// Send the rest; `complete` comes next
    pub async fn finish(&mut self) -> Result<()> {
        if self.pages == 0 {
            // (An empty file is one empty page)
            self.add(&[])?;
        }
        while !self.waiting.is_empty() {
            self.send().await?;
        }
        Ok(())
    }

    /// Turn it into a file, owned by the user's account; it must be pinned
    /// (see `Rpc::pin`) to stay. `rpc` is the current connection's
    pub async fn complete(&self, rpc: &Rpc) -> Result<Uploaded> {
        // (If the answer was lost, the next time it says that it's there)
        match rpc.call("OWNED_UPLOAD_COMPLETE", Value::String(self.id.clone())).await {
            Err(e) if !e.to_string().contains("EEXISTS") => return Err(e),
            _ => {}
        }
        self.up.turn.set_ours(false);
        Turn::now(&self.up.turn.done);
        Ok(Uploaded {
            href: format!("/file/#/2/file/{}/", self.key_str),
            channel: self.id.clone(),
            key: self.key,
            info: crate::blob::BlobInfo { total: self.sent, meta_len: self.meta_len - 2, plain_size: self.size },
        })
    }

    /// The server forgets about it if nothing is done for this long
    pub fn forgotten(&self) -> bool {
        self.silent() > FORGOTTEN_AFTER
    }

    /// Not needed after all: free the space on the server, and the way for
    /// other uploads
    pub async fn cancel(self, rpc: &Rpc) {
        // (Not somebody else's)
        if !self.up.turn.ours.load(Ordering::Relaxed) {
            return;
        }
        if rpc.call("UPLOAD_CANCEL", json!({ "id": self.id, "size": self.sent })).await.is_ok() {
            self.up.turn.set_ours(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_and_api_origin() {
        assert_eq!(metadata("a\"b.txt", "text/plain", "K"), r#"{"name":"a\"b.txt","type":"text/plain","owners":["K"]}"#);
        let info = ServerInfo {
            origin: "https://c.example".into(),
            ws_url: "wss://api.c.example/cryptpad_websocket".into(),
            file_host: "https://files.c.example".into(),
            max_upload: 1,
        };
        assert_eq!(api_origin(&info), "https://api.c.example");
    }
}
