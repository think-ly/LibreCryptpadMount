//! Minimal, read-only ChainPad: replays the (already decrypted) patch history
//! of a channel and yields the current document, choosing the same "best
//! chain" the JavaScript implementation would
//!
//! Message format (`Message.toString`):
//!     [messageType, [[offset, toRemove, toInsert], ..., parentContentHash], lastMsgHash]
//! with messageType 2 = PATCH, 4 = CHECKPOINT. Offsets count UTF-16 code units
//! and hashes are SHA-256 over the low byte of every UTF-16 unit (ChainPad's
//! `brokenTextEncode`), so documents are kept as `Vec<u16>` here

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use sha2::{Digest, Sha256};

const ZERO: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const EMPTY_STR_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// How many recent messages can still be gone back over to resolve forks
const KEEP_STATES: u64 = 64;

fn broken_hash(units: &[u16]) -> String {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    for part in units.chunks(buf.len()) {
        for (b, u) in buf.iter_mut().zip(part) {
            *b = (*u & 0xff) as u8;
        }
        hasher.update(&buf[..part.len()]);
    }
    hex::encode(hasher.finalize())
}

fn hash_str(s: &str) -> String {
    if s.is_ascii() {
        return hex::encode(Sha256::digest(s.as_bytes()));
    }
    broken_hash(&s.encode_utf16().collect::<Vec<_>>())
}

/// One message of the chain. Only the best one's document is kept whole;
/// the others are reached by undoing and redoing messages, so memory use
/// doesn't multiply with the size of the drive
struct Node {
    depth: u64,
    parent: Option<String>,
    /// Turns the parent's document into this one, applied in order
    redo: Vec<Op>,
    /// Turns this document back into the parent's, applied in order
    undo: Vec<Op>,
    /// The document's hash, as the next message refers to it
    content_hash: String,
    /// Too old: `redo` and `undo` were dropped
    pruned: bool,
}

pub struct ChainState {
    nodes: HashMap<String, Node>,
    best: String,
    /// The best message's document
    content: Arc<Vec<u16>>,
    /// Patches whose parent we have not seen (yet), keyed by parent hash
    orphans: HashMap<String, Vec<String>>,
    /// True while only the synthetic initial state is known
    pristine: bool,
    /// Messages by depth, to prune old ones
    by_depth: std::collections::BTreeMap<u64, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
struct Op {
    offset: usize,
    remove: usize,
    insert: Vec<u16>,
}

struct Parsed {
    checkpoint: bool,
    ops: Vec<Op>,
    parent_content_hash: String,
    last_msg_hash: String,
}

fn parse(msg: &str) -> Option<Parsed> {
    let v: Value = serde_json::from_str(msg).ok()?;
    let a = v.as_array()?;
    let kind = a.first()?.as_u64()?;
    if kind != 2 && kind != 4 {
        return None;
    }
    let patch = a.get(1)?.as_array()?;
    let (hash, ops) = patch.split_last()?;
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        let o = op.as_array()?;
        out.push(Op {
            offset: o.first()?.as_u64()? as usize,
            remove: o.get(1)?.as_u64()? as usize,
            insert: o.get(2)?.as_str()?.encode_utf16().collect(),
        });
    }
    Some(Parsed {
        checkpoint: kind == 4,
        ops: out,
        parent_content_hash: hash.as_str()?.to_string(),
        last_msg_hash: a.get(2)?.as_str()?.to_string(),
    })
}

/// Apply `steps` in order; returns the steps that undo them (in order).
/// `None`, with the document as it was, if one doesn't fit
fn apply(steps: &[Op], doc: &mut Vec<u16>) -> Option<Vec<Op>> {
    let mut undo = Vec::with_capacity(steps.len());
    for op in steps {
        let end = op.offset.checked_add(op.remove).filter(|e| *e <= doc.len());
        let Some(end) = end else {
            undo.reverse();
            apply(&undo, doc);
            return None;
        };
        let removed: Vec<u16> = doc.splice(op.offset..end, op.insert.iter().copied()).collect();
        undo.push(Op {
            offset: op.offset,
            remove: op.insert.len(),
            insert: removed,
        });
    }
    undo.reverse();
    Some(undo)
}

impl ChainState {
    /// `initial_state` is what the listmap starts from (`"{}"` for drives)
    pub fn new(initial_state: &str) -> Self {
        let mut s = ChainState {
            nodes: HashMap::new(),
            best: String::new(),
            content: Arc::default(),
            orphans: HashMap::new(),
            pristine: true,
            by_depth: Default::default(),
        };
        let zero = format!("[2,[\"{EMPTY_STR_HASH}\"],\"{ZERO}\"]");
        let zero_hash = hash_str(&zero);
        s.adopt(zero_hash.clone(), 0, Vec::new());
        if !initial_state.is_empty() {
            let init = format!(
                "[2,[[0,0,{}],\"{EMPTY_STR_HASH}\"],\"{zero_hash}\"]",
                serde_json::to_string(initial_state).unwrap()
            );
            // ChainPad counts the zero message as 0 and this one as 1
            s.adopt(hash_str(&init), 1, initial_state.encode_utf16().collect());
        }
        s
    }

    /// Make `hash`, a message with nothing before it, the best one
    fn adopt(&mut self, hash: String, depth: u64, content: Vec<u16>) {
        self.by_depth.entry(depth).or_default().push(hash.clone());
        self.nodes.insert(
            hash.clone(),
            Node {
                depth,
                parent: None,
                redo: Vec::new(),
                undo: Vec::new(),
                content_hash: broken_hash(&content),
                pruned: false,
            },
        );
        self.best = hash;
        self.content = Arc::new(content);
    }

    /// Forget how to go back to messages far behind the best one
    fn prune(&mut self) {
        let Some(keep_from) = self.nodes.get(&self.best).and_then(|n| n.depth.checked_sub(KEEP_STATES)) else {
            return;
        };
        while let Some(old) = self.by_depth.first_entry().filter(|e| *e.key() < keep_from) {
            for hash in old.remove() {
                if let Some(n) = self.nodes.get_mut(&hash) {
                    n.redo = Vec::new();
                    n.undo = Vec::new();
                    n.pruned = true;
                }
            }
        }
    }

    /// The document after message `hash` (`None` if that's too long ago)
    fn content_of(&self, hash: &str) -> Option<Vec<u16>> {
        // From the best message back to where the two branches meet, then
        // forward to the one asked for
        let (mut back, mut to) = (self.best.as_str(), hash);
        let mut doc = self.content.to_vec();
        let mut forward = Vec::new();
        while back != to {
            let (b, t) = (self.nodes.get(back)?, self.nodes.get(to)?);
            if b.depth >= t.depth {
                if b.pruned {
                    return None;
                }
                apply(&b.undo, &mut doc)?;
                back = b.parent.as_deref()?;
            } else {
                if t.pruned {
                    return None;
                }
                forward.push(&t.redo);
                to = t.parent.as_deref()?;
            }
        }
        for redo in forward.into_iter().rev() {
            apply(redo, &mut doc)?;
        }
        Some(doc)
    }

    /// Feed one decrypted message. Returns true if the best document changed
    pub fn push(&mut self, msg: &str) -> bool {
        let mut changed = false;
        // A newly linked message may unblock orphans waiting for it
        let mut waiting = vec![msg.to_string()];
        while let Some(msg) = waiting.pop() {
            let hash = hash_str(&msg);
            if self.nodes.contains_key(&hash) {
                continue;
            }
            let Some(p) = parse(&msg) else {
                log::debug!("ignoring unparsable chainpad message");
                continue;
            };
            changed |= self.accept(&hash, &msg, p);
            if self.nodes.contains_key(&hash)
                && let Some(children) = self.orphans.remove(&hash)
            {
                waiting.extend(children);
            }
        }
        changed
    }

    fn accept(&mut self, hash: &str, raw: &str, mut p: Parsed) -> bool {
        // A history that starts at a checkpoint: adopt it as the root, as
        // ChainPad does when its best message is still the initial one
        if p.checkpoint && self.pristine && !self.nodes.contains_key(&p.last_msg_hash) {
            if p.ops.is_empty() || !valid_json(&p.ops[0].insert) {
                return false;
            }
            let content = p.ops.swap_remove(0).insert;
            self.adopt(hash.to_string(), 0, content);
            self.pristine = false;
            return true;
        }

        let Some(parent) = self.nodes.get(&p.last_msg_hash) else {
            if self.orphans.len() > 1000 {
                self.orphans.clear();
            }
            self.orphans
                .entry(p.last_msg_hash.clone())
                .or_default()
                .push(raw.to_string());
            return false;
        };
        // The patch must apply on top of exactly the parent's content
        if parent.content_hash != p.parent_content_hash {
            log::debug!("patch parentHash mismatch; ignoring");
            return false;
        }
        let depth = parent.depth + 1;
        let on_best = p.last_msg_hash == self.best;

        // `Operation.applyMulti`: operations are applied last to first
        let mut redo = p.ops;
        redo.reverse();
        // Usually on top of the best message: its document is changed in
        // place, without a copy
        let mut other;
        let doc = if on_best {
            Arc::make_mut(&mut self.content)
        } else {
            let Some(d) = self.content_of(&p.last_msg_hash) else {
                log::debug!("patch references a pruned state; ignoring");
                return false;
            };
            other = d;
            &mut other
        };
        // A checkpoint normally repeats the document as it is
        let repeats = |op: &Op| op.offset == 0 && op.remove == doc.len() && op.insert == *doc;
        let undo = if matches!(&redo[..], [op] if repeats(op)) {
            redo = Vec::new();
            Vec::new()
        } else {
            let Some(undo) = apply(&redo, doc) else {
                return false;
            };
            if p.checkpoint && !valid_json(doc) {
                apply(&undo, doc);
                return false;
            }
            undo
        };
        let content_hash = match redo.is_empty() {
            true => p.parent_content_hash,
            false => broken_hash(doc),
        };

        let best_depth = self.nodes.get(&self.best).map(|n| n.depth).unwrap_or(0);
        // Longest chain wins; ties go to the lexicographically smaller hash.
        // (On top of the best message it's always longer)
        let better = depth > best_depth || (depth == best_depth && hash < self.best.as_str());
        if better && !on_best {
            let doc = std::mem::take(doc);
            self.content = Arc::new(doc);
        }
        self.by_depth.entry(depth).or_default().push(hash.to_string());
        self.nodes.insert(
            hash.to_string(),
            Node {
                depth,
                parent: Some(p.last_msg_hash),
                redo,
                undo,
                content_hash,
                pruned: false,
            },
        );
        self.pristine = false;
        if better {
            self.best = hash.to_string();
            self.prune();
        }
        better
    }

    /// Identifies the current document: the hash of the message that made it
    pub fn best(&self) -> &str {
        &self.best
    }

    /// The message that `hash` follows
    pub fn parent(&self, hash: &str) -> Option<&str> {
        self.nodes.get(hash)?.parent.as_deref()
    }

    pub fn knows(&self, hash: &str) -> bool {
        self.nodes.contains_key(hash)
    }

    /// Whether message `hash` is part of the current document's history (as
    /// far as that's remembered), and how many came after it
    pub fn messages_since(&self, hash: &str) -> Option<u64> {
        let depth = self.nodes.get(hash)?.depth;
        let mut at = self.best.as_str();
        let top = self.nodes.get(at)?.depth;
        loop {
            if at == hash {
                return Some(top - depth);
            }
            let n = self.nodes.get(at)?;
            if n.depth <= depth {
                return None;
            }
            at = n.parent.as_deref()?;
        }
    }

    /// Current document
    pub fn document(&self) -> Option<String> {
        String::from_utf16(&self.content).ok()
    }

    pub fn json(&self) -> Option<Value> {
        serde_json::from_str(&self.document()?).ok()
    }
}

// --- writing ----------------------------------------------------------------

/// ChainPad sends a checkpoint instead of the next patch whenever the
/// chain's next message would be a multiple of this
pub const CHECKPOINT_INTERVAL: u64 = 50;

fn is_surrogate(u: u16) -> bool {
    (0xd800..=0xdfff).contains(&u)
}

/// The single operation turning `old` into `new`, exactly as ChainPad's
/// `Operation.simplify` would leave it (receivers drop patches that could
/// still be simplified). `None` if they are equal
fn diff(old: &[u16], new: &[u16]) -> Option<Op> {
    if old == new {
        return None;
    }
    // Common start, with simplify's rule for surrogate pairs: an equal
    // surrogate only counts if the unit after it is equal too
    let min = old.len().min(new.len());
    let mut i = 0;
    while i < min && old[i] == new[i] {
        if is_surrogate(old[i]) {
            if old.get(i + 1) == new.get(i + 1) {
                i += 1;
            } else {
                break;
            }
        }
        i += 1;
    }
    let i = i.min(min);
    let (old_rest, new_rest) = (&old[i..], &new[i..]);
    // Common end. Simplify trims it unit by unit when both sides are the
    // same length, and not at all otherwise; there it's trimmed here (for a
    // small patch) without splitting a surrogate pair
    let mut end = 0;
    let max_end = old_rest.len().min(new_rest.len());
    while end < max_end && old_rest[old_rest.len() - 1 - end] == new_rest[new_rest.len() - 1 - end] {
        end += 1;
    }
    if old_rest.len() != new_rest.len()
        && end > 0
        && (0xdc00..=0xdfff).contains(&old_rest[old_rest.len() - end])
    {
        end -= 1;
    }
    let op = Op {
        offset: i,
        remove: old_rest.len() - end,
        insert: new_rest[..new_rest.len() - end].to_vec(),
    };
    (op.remove > 0 || !op.insert.is_empty()).then_some(op)
}

/// Most operations in a patch. (For each one, browsers rewrite the document)
const MOST_OPS: usize = 128;

/// A place that changed: where it is in the old and in the new document
type Place = (std::ops::Range<usize>, std::ops::Range<usize>);

const QUOTE: u16 = b'"' as u16;
const BACKSLASH: u16 = b'\\' as u16;
const OPEN: u16 = b'{' as u16;
const CLOSE: u16 = b'}' as u16;
const COMMA: u16 = b',' as u16;

/// The end of the JSON string that starts at `i`
fn string_end(s: &[u16], i: usize) -> Option<usize> {
    let mut i = i + 1;
    loop {
        match *s.get(i)? {
            QUOTE => return Some(i + 1),
            BACKSLASH => i += 2,
            _ => i += 1,
        }
    }
}

/// The end of the JSON value that starts at `i`
fn value_end(s: &[u16], mut i: usize) -> Option<usize> {
    const OPEN_LIST: u16 = b'[' as u16;
    const CLOSE_LIST: u16 = b']' as u16;
    let mut depth = 0usize;
    loop {
        match *s.get(i)? {
            QUOTE => i = string_end(s, i)?,
            OPEN | OPEN_LIST => {
                depth += 1;
                i += 1;
            }
            CLOSE | CLOSE_LIST => {
                depth = depth.checked_sub(1)?;
                i += 1;
            }
            // A number, true, false or null
            _ if depth == 0 => {
                while !matches!(s.get(i), None | Some(&(COMMA | CLOSE | CLOSE_LIST))) {
                    i += 1;
                }
            }
            _ => i += 1,
        }
        if depth == 0 {
            return Some(i);
        }
    }
}

/// How two keys (as written, with quotes) are ordered; see
/// `jsjson::sortify`. (If it were wrong, the patch would only be bigger)
fn key_order(a: &[u16], b: &[u16]) -> std::cmp::Ordering {
    let number = |k: &[u16]| k.len() > 2 && k[1..k.len() - 1].iter().all(|u| (48..58).contains(u));
    match (number(a), number(b)) {
        (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}

/// Compares two JSON documents whose objects are sorted, member by member
struct Compare<'a> {
    old: &'a [u16],
    new: &'a [u16],
    places: Vec<Place>,
}

impl Compare<'_> {
    fn changed(&mut self, (a, b): Place) {
        match self.places.last_mut() {
            // Right after the one before: the same place
            Some((x, y)) if x.end == a.start && y.end == b.start => (x.end, y.end) = (a.end, b.end),
            _ => self.places.push((a, b)),
        }
    }

    /// `None` if this isn't JSON after all
    fn values(&mut self, (a, b): Place) -> Option<()> {
        let (old, new) = (self.old, self.new);
        if old[a.clone()] == new[b.clone()] {
            return Some(());
        }
        if *old.get(a.start)? != OPEN || *new.get(b.start)? != OPEN {
            self.changed((a, b));
            return Some(());
        }
        // Where the braces close, and the first member (or that brace)
        let (end_a, end_b) = (a.end - 1, b.end - 1);
        if end_a <= a.start || end_b <= b.start || old[end_a] != CLOSE || new[end_b] != CLOSE {
            return None;
        }
        let (mut i, mut j) = (a.start + 1, b.start + 1);
        while i < end_a && j < end_b {
            if old[i] != QUOTE || new[j] != QUOTE {
                return None;
            }
            let (key_a, key_b) = (string_end(old, i)?, string_end(new, j)?);
            match key_order(&old[i..key_a], &new[j..key_b]) {
                std::cmp::Ordering::Equal => {
                    let (next_a, next_b) = (value_end(old, key_a + 1)?, value_end(new, key_b + 1)?);
                    if next_a > end_a || next_b > end_b {
                        return None;
                    }
                    self.values((key_a + 1..next_a, key_b + 1..next_b))?;
                    (i, j) = (next_a, next_b);
                    // Past the commas, unless one of them ends here
                    if i < end_a && j < end_b {
                        (i, j) = (i + 1, j + 1);
                    }
                }
                // Only in one of them: with the comma after it, unless it's
                // the last one there (then everything left is different)
                std::cmp::Ordering::Less => {
                    let next = value_end(old, key_a + 1)?;
                    if next >= end_a {
                        break;
                    }
                    self.changed((i..next + 1, j..j));
                    i = next + 1;
                }
                std::cmp::Ordering::Greater => {
                    let next = value_end(new, key_b + 1)?;
                    if next >= end_b {
                        break;
                    }
                    self.changed((i..i, j..next + 1));
                    j = next + 1;
                }
            }
        }
        if i < end_a || j < end_b {
            self.changed((i..end_a, j..end_b));
        }
        Some(())
    }
}

/// The operations turning `old` into `new`, in order: one for each place
/// that changed (a new file is in two places: its folder, and the list of
/// all files, which may be megabytes apart). Offsets are in `old`, as
/// ChainPad applies them last to first
fn diff_all(old: &[u16], new: &[u16]) -> Vec<Op> {
    if old == new {
        return Vec::new();
    }
    let mut compare = Compare {
        old,
        new,
        places: Vec::new(),
    };
    let json = compare.values((0..old.len(), 0..new.len())).is_some();
    let mut places = if json { compare.places } else { Vec::new() };
    // Join those closest together if there are too many
    if places.len() > MOST_OPS {
        let mut gaps: Vec<usize> = places.windows(2).map(|w| w[1].0.start - w[0].0.end).collect();
        gaps.sort_unstable_by(|a, b| b.cmp(a));
        let least = gaps[MOST_OPS - 1];
        let mut joined: Vec<Place> = Vec::new();
        for (a, b) in places {
            match joined.last_mut() {
                Some(l) if a.start - l.0.end <= least => {
                    l.0.end = a.end;
                    l.1.end = b.end;
                }
                _ => joined.push((a, b)),
            }
        }
        places = joined;
    }
    let op = |(a, b): Place| {
        let op = diff(&old[a.clone()], &new[b])?;
        Some(Op { offset: op.offset + a.start, ..op })
    };
    let ops: Vec<Op> = places.into_iter().filter_map(op).collect();
    // Make sure, or take the simple way: one big operation
    match leads_to(old, &ops, new) {
        true => ops,
        false => {
            log::warn!("the changed places didn't add up; sending one big change");
            diff(old, new).into_iter().collect()
        }
    }
}

/// Whether `ops` (in order, apart from each other) turn `old` into `new`
fn leads_to(old: &[u16], ops: &[Op], new: &[u16]) -> bool {
    let (mut i, mut rest) = (0, new);
    for (n, op) in ops.iter().enumerate() {
        if op.offset < i || (n > 0 && op.offset == i) || op.offset + op.remove > old.len() {
            return false;
        }
        for part in [&old[i..op.offset], &op.insert[..]] {
            let Some(r) = rest.strip_prefix(part) else { return false };
            rest = r;
        }
        i = op.offset + op.remove;
    }
    rest == &old[i..]
}

fn units(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// `JSON.stringify([type, [ops..., parentHash], lastMsgHash])`
fn message(kind: u8, ops: &[Op], parent_hash: &str, last_hash: &str) -> Option<String> {
    let mut out = format!("[{kind},[");
    for op in ops {
        out += &format!("[{},{},", op.offset, op.remove);
        match String::from_utf16(&op.insert) {
            Ok(text) => crate::jsjson::string_utf8(&text, &mut out),
            // Part of a surrogate pair
            Err(_) => {
                let mut units = Vec::new();
                crate::jsjson::string(&op.insert, &mut units);
                out += &String::from_utf16(&units).ok()?;
            }
        }
        out += "],";
    }
    out += &format!("\"{parent_hash}\"],\"{last_hash}\"]");
    Some(out)
}

impl ChainState {
    /// The next message must be a checkpoint
    pub fn checkpoint_due(&self) -> bool {
        self.nodes
            .get(&self.best)
            .is_some_and(|n| (n.depth + 1) % CHECKPOINT_INTERVAL == 0)
    }

    /// A patch message changing the current document into `new_doc`
    /// (`None` if there is nothing to change)
    pub fn patch_to(&self, new_doc: &str) -> Option<String> {
        let ops = diff_all(&self.content, &units(new_doc));
        if ops.is_empty() {
            return None;
        }
        message(2, &ops, &self.nodes.get(&self.best)?.content_hash, &self.best)
    }

    /// A checkpoint of the current document (`Patch.createCheckpoint`)
    pub fn checkpoint(&self) -> Option<String> {
        let op = Op {
            offset: 0,
            remove: self.content.len(),
            insert: self.content.to_vec(),
        };
        message(4, &[op], &self.nodes.get(&self.best)?.content_hash, &self.best)
    }
}

/// Hash of a message, as ChainPad identifies it
pub fn message_hash(msg: &str) -> String {
    hash_str(msg)
}

fn valid_json(units: &[u16]) -> bool {
    String::from_utf16(units)
        .ok()
        .map(|s| serde_json::from_str::<serde::de::IgnoredAny>(&s).is_ok())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(kind: u8, ops: &[(usize, usize, &str)], parent_doc: &str, last: &str) -> String {
        let mut arr: Vec<Value> = ops
            .iter()
            .map(|(o, r, i)| serde_json::json!([o, r, i]))
            .collect();
        arr.push(Value::String(hash_str(parent_doc)));
        serde_json::to_string(&serde_json::json!([kind, arr, last])).unwrap()
    }

    #[test]
    fn replays_patches_from_initial_state() {
        let mut c = ChainState::new("{}");
        let init = c.best.clone();
        let m1 = mk(2, &[(1, 0, "\"a\":1")], "{}", &init);
        assert!(c.push(&m1));
        assert_eq!(c.document().unwrap(), "{\"a\":1}");
        let m2 = mk(2, &[(5, 1, "2")], "{\"a\":1}", &hash_str(&m1));
        assert!(c.push(&m2));
        assert_eq!(c.document().unwrap(), "{\"a\":2}");
    }

    #[test]
    fn starts_from_checkpoint() {
        let mut c = ChainState::new("{}");
        let cp = mk(4, &[(0, 10, "{\"x\":\"é\"}")], "whatever!!", "deadbeef");
        assert!(c.push(&cp));
        let m = mk(2, &[(6, 1, "ü")], "{\"x\":\"é\"}", &hash_str(&cp));
        assert!(c.push(&m));
        assert_eq!(c.document().unwrap(), "{\"x\":\"ü\"}");
    }

    #[test]
    fn rejects_wrong_parent_hash() {
        let mut c = ChainState::new("{}");
        let init = c.best.clone();
        let bad = mk(2, &[(1, 0, "\"a\":1")], "{\"nope\":1}", &init);
        assert!(!c.push(&bad));
        assert_eq!(c.document().unwrap(), "{}");
    }

    /// Two people editing at once: the losing branch can still win later,
    /// from states that are no longer kept whole
    #[test]
    fn forks_are_followed_from_older_states() {
        let mut c = ChainState::new("{}");
        let mut doc = String::from("{}");
        let mut last = c.best.clone();
        let mut msgs = Vec::new();
        for i in 0..5 {
            let m = mk(2, &[(1, 0, &format!("\"k{i}\":{i}{}", if i > 0 { "," } else { "" }))], &doc, &last);
            doc.insert_str(1, &format!("\"k{i}\":{i}{}", if i > 0 { "," } else { "" }));
            assert!(c.push(&m));
            last = hash_str(&m);
            msgs.push((last.clone(), doc.clone()));
        }
        assert_eq!(c.document().unwrap(), doc);
        // A branch from the second message, longer than what was there
        let (mut blast, mut bdoc) = msgs[1].clone();
        for i in 0..5 {
            let m = mk(2, &[(1, 0, "\"b\":0,"), (bdoc.len() - 1, 0, ",\"z\":1")], &bdoc, &blast);
            bdoc.insert_str(bdoc.len() - 1, ",\"z\":1");
            bdoc.insert_str(1, "\"b\":0,");
            blast = hash_str(&m);
            let better = c.push(&m);
            assert!(i >= 2 || !better || i == 2);
        }
        assert_eq!(c.document().unwrap(), bdoc);
        // And back: the first branch grows past it
        let (mut last, mut doc) = msgs[4].clone();
        for _ in 0..4 {
            let m = mk(2, &[(1, 4, "\"Q\"")], &doc, &last);
            doc.replace_range(1..5, "\"Q\"");
            last = hash_str(&m);
            c.push(&m);
        }
        assert_eq!(c.document().unwrap(), doc);
        // A patch that doesn't fit leaves everything as it was
        let bad = mk(2, &[(0, 1, "x"), (9999, 1, "y")], &doc, &last);
        assert!(!c.push(&bad));
        assert_eq!(c.document().unwrap(), doc);
    }

    /// Whatever the order of messages, every state is the one ChainPad had
    #[test]
    fn long_chains_stay_small() {
        let mut c = ChainState::new("{}");
        let mut doc = String::from("{}");
        for i in 0..500 {
            let new = format!("{{\"n\":{i},\"s\":\"{}\"}}", "é".repeat(i % 7));
            let m = match c.checkpoint_due() {
                true => c.checkpoint().unwrap(),
                false => {
                    doc = new.clone();
                    c.patch_to(&new).unwrap()
                }
            };
            assert!(c.push(&m));
            assert_eq!(c.document().unwrap(), doc);
        }
        assert!(c.nodes.values().filter(|n| !n.pruned).count() as u64 <= KEEP_STATES + 1);
    }

    #[test]
    fn orphans_are_resolved() {
        let mut c = ChainState::new("{}");
        let init = c.best.clone();
        let m1 = mk(2, &[(1, 0, "\"a\":1")], "{}", &init);
        let m2 = mk(2, &[(5, 1, "2")], "{\"a\":1}", &hash_str(&m1));
        assert!(!c.push(&m2));
        assert!(c.push(&m1));
        assert_eq!(c.document().unwrap(), "{\"a\":2}");
    }
}

#[cfg(test)]
mod write_tests {
    use super::*;

    #[test]
    fn diff_basics() {
        let op = diff(&units("{\"a\":1}"), &units("{\"a\":12}")).unwrap();
        assert_eq!((op.offset, op.remove, op.insert), (6, 0, units("2")));
        assert!(diff(&units("x"), &units("x")).is_none());
        // Same length: trimmed unit by unit, like Operation.simplify
        let op = diff(&units("a😀"), &units("a😁")).unwrap();
        assert_eq!((op.offset, op.remove), (1, 2));
    }

    /// Small changes to a big document make small patches
    #[test]
    fn patches_are_as_small_as_the_change() {
        let mut doc = crate::stress::document(50, 40);
        let before = crate::jsjson::sortify(&doc).unwrap();
        let file = |n: u64| crate::edit::file_entry("/file/#/2/file/AAAAAAAAAAAAAAAAAAAAAAAA/", &format!("{n:048x}"), "new file.txt", "text/plain", "O=");
        let main = crate::drive::Space::Main;
        for (folder, n) in [("folder 000003", 1_000_000_000_000_100u64), ("folder 000040", 1_000_000_000_009_000), ("folder 000041", 5)] {
            crate::edit::add_file(main.clone(), vec![folder.into()], format!("{n:032x}"), n, file(n))(&mut doc).unwrap();
        }
        crate::edit::remove(main.clone(), vec![], "folder 000020".into())(&mut doc).unwrap();
        crate::edit::mkdir(main, vec!["folder 000030".into()], "Ünï 😀".into())(&mut doc).unwrap();
        let after = crate::jsjson::sortify(&doc).unwrap();
        let ops = diff_all(&units(&before), &units(&after));
        let size: usize = ops.iter().map(|o| o.insert.len()).sum();
        assert!(leads_to(&units(&before), &ops, &units(&after)));
        // (The folder that went to the trash is in there once)
        assert!(size < 8_000, "{} operations, {size} units, for a document of {}", ops.len(), before.len());
        assert!((6..20).contains(&ops.len()), "{}", ops.len());
    }

    /// Many files added at once, in the middle of and around many others
    #[test]
    fn many_new_files_make_small_patches() {
        let mut doc = crate::stress::document(40, 50);
        let main = crate::drive::Space::Main;
        crate::edit::mkdir(main.clone(), vec![], "bulk".into())(&mut doc).unwrap();
        for n in 1..60 {
            let before = crate::jsjson::sortify(&doc).unwrap();
            for _ in 0..n {
                let (id, key) = (crate::edit::random_id(), crate::edit::random_key());
                let file = crate::edit::file_entry(&format!("/file/#/2/file/{key}/"), &format!("{key}{}", &key[..16]), "f0001.bin", "application/octet-stream", "OOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOO=");
                crate::edit::add_file(main.clone(), vec!["bulk".into()], key, id, file)(&mut doc).unwrap();
            }
            let after = crate::jsjson::sortify(&doc).unwrap();
            let ops = diff_all(&units(&before), &units(&after));
            let size: usize = ops.iter().map(|o| o.insert.len()).sum();
            let added = after.len() - before.len();
            assert!(size < added + 200, "{n} files: {} operations, {size} units for {added} new ones", ops.len());
        }
    }

    /// Any two texts, however odd
    #[test]
    fn differences_add_up() {
        let mut r = crate::sync::tests::Random(12345);
        let parts = ["{", "}", "\"a\":1,", "\"owners\":[\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"],\"type\":\"x\",", "😀", "😁", "é", "x", "0123456789"];
        for _ in 0..3000 {
            let mut a: Vec<&str> = (0..r.below(60)).map(|_| parts[r.below(parts.len())]).collect();
            let old = units(&a.concat());
            for _ in 0..r.below(8) {
                let at = r.below(a.len() + 1);
                match r.below(3) {
                    0 => a.insert(at, parts[r.below(parts.len())]),
                    1 if at < a.len() => drop(a.remove(at)),
                    _ if at < a.len() => a[at] = parts[r.below(parts.len())],
                    _ => {}
                }
            }
            let new = units(&a.concat());
            let ops = diff_all(&old, &new);
            assert!(leads_to(&old, &ops, &new));
            let mut doc = old.clone();
            let steps: Vec<Op> = ops.iter().rev().cloned().collect();
            apply(&steps, &mut doc).unwrap();
            assert_eq!(doc, new);
            for op in &ops {
                assert!(String::from_utf16(&op.insert).is_ok(), "a surrogate pair was split");
            }
        }
    }

    /// Checked by ChainPad itself: writes ops for node's check.mjs
    /// (`CPM_PAIRS=pairs.jsonl CPM_OPS=ops.jsonl cargo test diff_vectors`)
    #[test]
    fn diff_vectors() {
        let (Some(pairs), Some(out)) = (std::env::var_os("CPM_PAIRS"), std::env::var_os("CPM_OPS")) else {
            return;
        };
        let last = "f".repeat(64);
        let mut lines = Vec::new();
        for line in std::fs::read_to_string(pairs).unwrap().lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            let u = |k: &str| -> Vec<u16> {
                v[k].as_array().unwrap().iter().map(|x| x.as_u64().unwrap() as u16).collect()
            };
            let (old, new) = (u("oldU"), u("newU"));
            let ops = diff_all(&old, &new);
            let msg = (!ops.is_empty()).then(|| message(2, &ops, &broken_hash(&old), &last).unwrap());
            let hash = msg.as_deref().map(message_hash);
            lines.push(serde_json::json!({ "msg": msg, "hash": hash }).to_string());
        }
        std::fs::write(out, lines.join("\n") + "\n").unwrap();
    }
}
