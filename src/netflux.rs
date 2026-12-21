//! Tiny client for CryptPad's "netflux" websocket protocol: enough to join
//! channels, ask the history keeper for their history and receive live
//! messages. Frames are JSON arrays:
//!   client → server: [seq, "JOIN", chan] | [seq, "MSG", target, payload] | [seq, "PING"]
//!   server → client: [0, "", "IDENT", uid] | [seq, "ACK"] | [seq, "JACK", chan]
//!                    [seq, "ERROR", type, info] | [0, peer, "JOIN"|"LEAVE", chan]
//!                    [0, peer, "MSG", target, payload]

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

const PING_EVERY: Duration = Duration::from_secs(20);
const DEAD_AFTER: Duration = Duration::from_secs(60);
/// Largest message accepted. A checkpoint holds the whole drive document,
/// about 1 kB per file once encrypted (the usual 16 MB limit would lock
/// people with more than some 20,000 files out of their drive)
const MAX_MESSAGE: usize = 1 << 30;
/// Slowest connection allowed for when waiting for a big message (bytes/s)
const SLOWEST: u64 = 50_000;

/// How long to wait for an answer to a message of `len` bytes
fn patience(len: usize) -> Duration {
    Duration::from_secs(30 + len as u64 / SLOWEST)
}

/// When something last went over a connection: big messages can take
/// minutes on a slow line, and that isn't a dead one
#[derive(Clone)]
struct Activity(Arc<AtomicU64>, Instant);

impl Activity {
    fn new() -> Self {
        Activity(Arc::default(), Instant::now())
    }
    fn note(&self) {
        self.0.store(self.1.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    fn idle(&self) -> Duration {
        self.1.elapsed().saturating_sub(Duration::from_millis(self.0.load(Ordering::Relaxed)))
    }
}

/// A TCP connection that notes when data arrives or leaves
struct Watched(tokio::net::TcpStream, Activity);

impl tokio::io::AsyncRead for Watched {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.0).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.1.note();
        }
        r
    }
}

impl tokio::io::AsyncWrite for Watched {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, data: &[u8]) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.0).poll_write(cx, data);
        // Small ones are only our pings: those must be answered
        if matches!(r, Poll::Ready(Ok(n)) if n > 4096) {
            self.1.note();
        }
        r
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

#[derive(Debug)]
pub enum Event {
    /// A message broadcast to a channel by another user (still encrypted)
    Live {
        channel: String,
        msg: String,
    },
    Disconnected,
}

pub struct History {
    /// Encrypted messages, oldest first
    pub messages: Vec<String>,
    /// Channel metadata (validateKey, owners, ...) if the server sent it
    pub metadata: Option<Value>,
}

struct Hist {
    txid: String,
    messages: Vec<String>,
    metadata: Option<Value>,
    done: Option<oneshot::Sender<Result<History>>>,
}

#[derive(Default)]
struct Inner {
    seq: u64,
    uid: Option<String>,
    history_keeper: Option<String>,
    joins: HashMap<String, oneshot::Sender<Result<()>>>,
    join_seqs: HashMap<u64, String>,
    histories: HashMap<String, Hist>,
    /// Our messages waiting for the server's ACK, by sequence number
    acks: HashMap<u64, oneshot::Sender<Result<()>>>,
    /// RPC calls waiting for their answer, by transaction id
    rpcs: HashMap<String, oneshot::Sender<Vec<Value>>>,
}

#[derive(Clone)]
pub struct Client {
    out: mpsc::UnboundedSender<Message>,
    inner: Arc<Mutex<Inner>>,
}

impl Client {
    pub async fn connect(
        ws_url: &str,
        origin: &str,
    ) -> Result<(Client, mpsc::UnboundedReceiver<Event>)> {
        let mut req = ws_url.into_client_request().context("bad websocket URL")?;
        req.headers_mut()
            .insert("Origin", origin.parse().context("bad origin")?);
        let uri = req.uri();
        let host = uri.host().context("bad websocket URL")?.trim_matches(['[', ']']).to_string();
        let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
        let activity = Activity::new();
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (ws, _) = tokio::time::timeout(Duration::from_secs(20), async {
            let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
            // Small messages go out right away
            let _ = tcp.set_nodelay(true);
            let stream = Watched(tcp, activity.clone());
            tokio_tungstenite::client_async_tls_with_config(req, stream, Some(config), None).await
        })
        .await
        .map_err(|_| anyhow!("timed out connecting to {ws_url}"))?
        .with_context(|| format!("could not connect to {ws_url}"))?;
        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Mutex::new(Inner::default()));
        let (ident_tx, ident_rx) = oneshot::channel::<()>();
        let (closed_tx, mut closed_rx) = oneshot::channel::<()>();

        // Writer + keepalive
        let inner_w = inner.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(PING_EVERY);
            loop {
                tokio::select! {
                    m = out_rx.recv() => match m {
                        Some(m) => if sink.send(m).await.is_err() { break },
                        None => break,
                    },
                    _ = tick.tick() => {
                        let seq = {
                            let mut i = inner_w.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            i.seq += 1;
                            i.seq
                        };
                        if activity.idle() > DEAD_AFTER { log::warn!("websocket silent for too long, closing"); break; }
                        if sink.send(Message::text(json!([seq, "PING"]).to_string())).await.is_err() { break }
                    }
                }
            }
            // The reader too: on a dead connection it would wait for ages
            let _ = closed_tx.send(());
            let _ = tokio::time::timeout(Duration::from_secs(5), sink.close()).await;
        });

        // Reader
        let inner_r = inner.clone();
        let out_r = out_tx.clone();
        tokio::spawn(async move {
            let mut ident_tx = Some(ident_tx);
            loop {
                let frame = tokio::select! {
                    f = stream.next() => match f { Some(f) => f, None => break },
                    _ = &mut closed_rx => break,
                };
                let text = match frame {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => continue,
                };
                let Ok(Value::Array(msg)) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                handle_frame(&inner_r, &out_r, &ev_tx, &mut ident_tx, msg);
            }
            // Fail everything pending
            let mut i = inner_r
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (_, tx) in i.joins.drain() {
                let _ = tx.send(Err(anyhow!("disconnected")));
            }
            for (_, mut h) in i.histories.drain() {
                if let Some(tx) = h.done.take() {
                    let _ = tx.send(Err(anyhow!("disconnected")));
                }
            }
            for (_, tx) in i.acks.drain() {
                let _ = tx.send(Err(anyhow!("disconnected")));
            }
            i.rpcs.clear();
            let _ = ev_tx.send(Event::Disconnected);
        });

        tokio::time::timeout(Duration::from_secs(20), ident_rx)
            .await
            .map_err(|_| anyhow!("server did not identify us (is this a CryptPad websocket?)"))?
            .map_err(|_| anyhow!("connection closed during handshake"))?;
        Ok((Client { out: out_tx, inner }, ev_rx))
    }

    fn next_seq(&self) -> u64 {
        let mut i = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        i.seq += 1;
        i.seq
    }

    fn send(&self, v: Value) -> Result<()> {
        self.out
            .send(Message::text(v.to_string()))
            .map_err(|_| anyhow!("disconnected"))
    }

    pub async fn join(&self, channel: &str) -> Result<()> {
        let seq = self.next_seq();
        let (tx, rx) = oneshot::channel();
        {
            let mut i = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            i.joins.insert(channel.to_string(), tx);
            i.join_seqs.insert(seq, channel.to_string());
        }
        self.send(json!([seq, "JOIN", channel]))?;
        tokio::time::timeout(Duration::from_secs(30), rx)
            .await
            .map_err(|_| anyhow!("timed out joining channel"))?
            .map_err(|_| anyhow!("disconnected"))?
    }

    /// Send a message to everyone in a channel we have joined, and wait for
    /// the server to accept it (it checks the signature and stores it)
    pub async fn broadcast(&self, channel: &str, payload: &str) -> Result<()> {
        let seq = self.next_seq();
        let (tx, rx) = oneshot::channel();
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .acks
            .insert(seq, tx);
        self.send(json!([seq, "MSG", channel, payload]))?;
        let res = tokio::time::timeout(patience(payload.len()), rx).await;
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .acks
            .remove(&seq);
        res.map_err(|_| anyhow!("the server didn't confirm the change in time"))?
            .map_err(|_| anyhow!("disconnected"))?
    }

    /// Send an RPC to the server (`[txid, data]` to the history keeper) and
    /// return its whole answer (`[txid, ...]`)
    pub async fn rpc_raw(&self, data: Value) -> Result<Vec<Value>> {
        let hk = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .history_keeper
            .clone()
            .ok_or_else(|| anyhow!("no history keeper on this server"))?;
        let txid = format!("{:x}", rand_u64());
        let (tx, rx) = oneshot::channel();
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rpcs
            .insert(txid.clone(), tx);
        let payload = json!([txid, data]).to_string();
        let seq = self.next_seq();
        let wait = patience(payload.len()) + Duration::from_secs(30);
        self.send(json!([seq, "MSG", hk, payload]))?;
        let res = tokio::time::timeout(wait, rx).await;
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rpcs
            .remove(&txid);
        res.map_err(|_| anyhow!("the server didn't answer in time"))?
            .map_err(|_| anyhow!("disconnected"))
    }

    /// Fetch the full history of a channel we have joined
    pub async fn history(&self, channel: &str) -> Result<History> {
        let hk = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .history_keeper
            .clone()
            .ok_or_else(|| anyhow!("no history keeper on this server"))?;
        let txid = format!("{:x}", rand_u64());
        let (tx, rx) = oneshot::channel();
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .histories
            .insert(
                channel.to_string(),
                Hist {
                    txid: txid.clone(),
                    messages: Vec::new(),
                    metadata: None,
                    done: Some(tx),
                },
            );
        let payload = json!(["GET_HISTORY", channel, { "txid": txid }]).to_string();
        let seq = self.next_seq();
        self.send(json!([seq, "MSG", hk, payload]))?;
        // As long as it takes: a connection that goes quiet is closed, which
        // ends this too
        rx.await.map_err(|_| anyhow!("disconnected"))?
    }

    /// Sizes of stored files (encrypted, as on the server), by channel;
    /// missing ones are left out or 0
    pub async fn file_sizes(&self, channels: &[String]) -> Result<HashMap<String, u64>> {
        let resp = self.rpc_raw(json!(["GET_MULTIPLE_FILE_SIZE", channels])).await?;
        // [txid, error, {channel: size}], or the sizes wherever they are
        resp.iter()
            .find_map(Value::as_object)
            .map(|o| o.iter().filter_map(|(c, n)| Some((c.clone(), n.as_u64()?))).collect())
            .ok_or_else(|| anyhow!("the server didn't give file sizes: {}", Value::Array(resp.into_iter().skip(1).collect())))
    }
}

fn rand_u64() -> u64 {
    let mut b = [0u8; 8];
    // Not security relevant: only used to match our own history requests
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))
        .is_err()
    {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        return t.as_nanos() as u64;
    }
    u64::from_le_bytes(b)
}

fn s(v: Option<&Value>) -> Option<&str> {
    v.and_then(|v| v.as_str())
}

fn handle_frame(
    inner: &Arc<Mutex<Inner>>,
    out: &mpsc::UnboundedSender<Message>,
    events: &mpsc::UnboundedSender<Event>,
    ident_tx: &mut Option<oneshot::Sender<()>>,
    mut msg: Vec<Value>,
) {
    let seq = msg.first().and_then(|v| v.as_u64()).unwrap_or(0);
    if seq != 0 {
        // Replies to our own requests
        let mut i = inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match s(msg.get(1)) {
            Some("JACK") => {}
            Some("ACK") => {
                if let Some(tx) = i.acks.remove(&seq) {
                    let _ = tx.send(Ok(()));
                }
            }
            Some("ERROR") => {
                if let Some(tx) = i.acks.remove(&seq) {
                    let kind = s(msg.get(2)).unwrap_or("ERROR");
                    let info = msg.get(3).map(|v| v.to_string()).unwrap_or_default();
                    let _ = tx.send(Err(anyhow!("the server refused the change: {kind} {info}")));
                    return;
                }
                if let Some(chan) = i.join_seqs.remove(&seq) {
                    let kind = s(msg.get(2)).unwrap_or("ERROR").to_string();
                    if let Some(tx) = i.joins.remove(&chan) {
                        // Already joined is fine
                        let _ = tx.send(if kind == "EJOINED" {
                            Ok(())
                        } else {
                            Err(anyhow!("join failed: {kind}"))
                        });
                    }
                }
            }
            _ => {}
        }
        return;
    }

    match s(msg.get(2)) {
        Some("IDENT") => {
            inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .uid = s(msg.get(3)).map(str::to_string);
            if let Some(tx) = ident_tx.take() {
                let _ = tx.send(());
            }
        }
        Some("PING") => {
            msg[2] = Value::String("PONG".into());
            let _ = out.send(Message::text(Value::Array(msg).to_string()));
        }
        Some("JOIN") => {
            let peer = s(msg.get(1)).unwrap_or("").to_string();
            let chan = s(msg.get(3)).unwrap_or("").to_string();
            let mut i = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if peer.len() == 16 {
                i.history_keeper = Some(peer.clone());
            }
            if i.uid.as_deref() == Some(peer.as_str()) {
                i.join_seqs.retain(|_, c| *c != chan);
                if let Some(tx) = i.joins.remove(&chan) {
                    let _ = tx.send(Ok(()));
                }
            }
        }
        Some("MSG") => {
            let peer = s(msg.get(1)).unwrap_or("");
            let target = s(msg.get(3)).unwrap_or("");
            let payload = s(msg.get(4)).unwrap_or("");
            let mut i = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let to_me = i.uid.as_deref() == Some(target);
            let from_hk = i.history_keeper.as_deref() == Some(peer);
            if to_me && from_hk {
                handle_hk(&mut i, payload);
            } else if !to_me && !target.is_empty() {
                let _ = events.send(Event::Live {
                    channel: target.to_string(),
                    msg: payload.to_string(),
                });
            }
        }
        _ => {}
    }
}

fn handle_hk(i: &mut Inner, payload: &str) {
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        return;
    };
    match &v {
        Value::Object(o) => {
            let Some(chan) = s(o.get("channel")) else {
                return;
            };
            let Some(h) = i.histories.get_mut(chan) else {
                return;
            };
            if let Some(t) = o.get("txid").and_then(|t| t.as_str())
                && t != h.txid
            {
                return;
            }
            if let Some(err) = o.get("error") {
                let err = err.as_str().unwrap_or("error").to_string();
                if let Some(mut h) = i.histories.remove(chan)
                    && let Some(tx) = h.done.take()
                {
                    let _ = tx.send(Err(anyhow!("server refused channel: {err}")));
                }
            } else if o.get("state").and_then(|s| s.as_u64()) == Some(1) {
                if let Some(mut h) = i.histories.remove(chan)
                    && let Some(tx) = h.done.take()
                {
                    let _ = tx.send(Ok(History {
                        messages: std::mem::take(&mut h.messages),
                        metadata: h.metadata.take(),
                    }));
                }
            } else if o.contains_key("validateKey") || o.contains_key("owners") {
                h.metadata = Some(v.clone());
            }
        }
        Value::Array(a) => {
            if let Some(tx) = s(a.first()).and_then(|t| i.rpcs.remove(t)) {
                let _ = tx.send(a.clone());
                return;
            }
            let Some(chan) = s(a.get(3)) else { return };
            let Some(h) = i.histories.get_mut(chan) else {
                return;
            };
            if let Some(t) = a.first().and_then(|t| t.as_str())
                && !t.is_empty()
                && t != h.txid
            {
                return;
            }
            if let Some(m) = s(a.get(4)) {
                h.messages.push(m.to_string());
            }
        }
        _ => {}
    }
}

/// Strip the `cp|<id>|` checkpoint prefix the web client adds
pub fn remove_cp(msg: &str) -> &str {
    let Some(rest) = msg.strip_prefix("cp|") else {
        return msg;
    };
    if let Some(idx) = rest.find('|') {
        let id = &rest[..idx];
        if id.len() <= 20
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
        {
            return &rest[idx + 1..];
        }
    }
    rest
}

/// Strip the old bencode-style `<len>:` prefix
pub fn un_bencode(msg: &str) -> &str {
    let digits = msg.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && msg.as_bytes().get(digits) == Some(&b':') {
        &msg[digits + 1..]
    } else {
        msg
    }
}

/// Derive the websocket URL like `network-config.js`
pub fn websocket_url(origin: &str, websocket_path: Option<&str>) -> Result<String> {
    let path = websocket_path.unwrap_or("/cryptpad_websocket");
    if path.starts_with("ws://") || path.starts_with("wss://") {
        return Ok(path.to_string());
    }
    let ws = if let Some(r) = origin.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = origin.strip_prefix("http://") {
        format!("ws://{r}")
    } else {
        bail!("origin must be http(s)");
    };
    Ok(format!("{}{}", ws.trim_end_matches('/'), path))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefixes() {
        assert_eq!(remove_cp("cp|abc123|XYZ"), "XYZ");
        assert_eq!(remove_cp("XYZ"), "XYZ");
        assert_eq!(un_bencode("12:[2,[]]"), "[2,[]]");
        assert_eq!(un_bencode("[2,[]]"), "[2,[]]");
        assert_eq!(
            websocket_url("https://a.b", None).unwrap(),
            "wss://a.b/cryptpad_websocket"
        );
    }
}
