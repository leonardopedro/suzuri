//! Port of the Typst-free Loro document and sync primitives from
//! `velysterm/crates/mathed_core/src/{doc.rs,sync.rs}`.
//!
//! Public text offsets are UTF-8 byte offsets. The Loro text container keeps
//! the upstream `source` id so a Suzuri note and an `emthin` document share
//! the same CRDT container.

use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};

use loro::awareness::EphemeralStore;
use loro::cursor::{Cursor, Side};
use loro::{
    ExpandType, ExportMode, LoroDoc, LoroMapValue, LoroText, LoroValue, StyleConfig, UndoManager,
    VersionVector,
};

use crate::ReplaceOp;

/// One contiguous text replacement, expressed against the pre-edit text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteDelta {
    pub range: Range<usize>,
    pub inserted: String,
}

impl ByteDelta {
    /// Bytes added minus bytes removed.
    pub fn len_change(&self) -> isize {
        self.inserted.len() as isize - self.range.len() as isize
    }
}

/// A stable Loro position encoded for persistence and transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocAnchor {
    pub encoded: Vec<u8>,
    /// -1 keeps the position before an insertion at the anchor, 1 after it.
    pub side: i32,
    pub fallback: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocError {
    BadSnapshot(String),
    Loro(String),
    BadVersion(String),
    BadRange(String),
}

impl fmt::Display for DocError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadSnapshot(message) => write!(formatter, "invalid snapshot: {message}"),
            Self::Loro(message) => write!(formatter, "loro error: {message}"),
            Self::BadVersion(message) => write!(formatter, "invalid version token: {message}"),
            Self::BadRange(message) => write!(formatter, "invalid text range: {message}"),
        }
    }
}

impl std::error::Error for DocError {}

const TEXT_ID: &str = "source";

pub struct MathDoc {
    doc: LoroDoc,
    text: LoroText,
    undo: UndoManager,
    mirror: String,
    revision: u64,
}

impl Default for MathDoc {
    fn default() -> Self {
        Self::new()
    }
}

impl MathDoc {
    pub fn new() -> Self {
        Self::from_doc(LoroDoc::new())
    }

    fn from_doc(doc: LoroDoc) -> Self {
        doc.config_default_text_style(Some(StyleConfig {
            expand: ExpandType::None,
        }));
        let text = doc.get_text(TEXT_ID);
        let mirror = text.to_string();
        let mut undo = UndoManager::new(&doc);
        undo.set_merge_interval(400);
        Self {
            doc,
            text,
            undo,
            mirror,
            revision: 0,
        }
    }

    pub fn with_text(source: &str) -> Result<Self, DocError> {
        let mut this = Self::new();
        if !source.is_empty() {
            this.insert(0, source)?;
            this.commit();
            this.undo.clear();
        }
        Ok(this)
    }

    pub fn from_snapshot(bytes: &[u8]) -> Result<Self, DocError> {
        let doc = LoroDoc::new();
        doc.import(bytes)
            .map_err(|error| DocError::BadSnapshot(error.to_string()))?;
        Ok(Self::from_doc(doc))
    }

    pub fn snapshot(&self) -> Result<Vec<u8>, DocError> {
        self.doc
            .export(ExportMode::Snapshot)
            .map_err(|error| DocError::Loro(error.to_string()))
    }

    pub fn text(&self) -> &str {
        &self.mirror
    }

    pub fn len(&self) -> usize {
        self.mirror.len()
    }

    pub fn is_empty(&self) -> bool {
        self.mirror.is_empty()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Capture a stable Loro cursor at a UTF-8 byte offset. Offsets on a
    /// non-character boundary snap back to the containing code point.
    pub fn create_anchor(&self, byte: usize, side: i32) -> Option<DocAnchor> {
        let byte = self.snap_char_start(byte.min(self.mirror.len()));
        let unicode = self.mirror[..byte].chars().count();
        let side = Side::from_i32(side.clamp(-1, 1))?;
        let cursor = self.text.get_cursor(unicode, side)?;
        Some(DocAnchor {
            encoded: cursor.encode(),
            side: side.to_i32(),
            fallback: byte,
        })
    }

    /// Resolve an encoded cursor against the current text. Invalid cursors
    /// clamp the fallback to a UTF-8 character boundary.
    pub fn resolve_anchor(&self, encoded: &[u8], fallback: usize) -> usize {
        let fallback = self.snap_char_start(fallback.min(self.mirror.len()));
        let Ok(cursor) = Cursor::decode(encoded) else {
            return fallback;
        };
        let Ok(position) = self.doc.get_cursor_pos(&cursor) else {
            return fallback;
        };
        self.mirror
            .char_indices()
            .nth(position.current.pos)
            .map(|(byte, _)| byte)
            .unwrap_or(self.mirror.len())
    }

    fn snap_char_start(&self, mut byte: usize) -> usize {
        while byte > 0 && !self.mirror.is_char_boundary(byte) {
            byte -= 1;
        }
        byte
    }

    pub fn insert(&mut self, at: usize, source: &str) -> Result<ByteDelta, DocError> {
        if !self.mirror.is_char_boundary(at) {
            return Err(DocError::BadRange(format!(
                "insert position {at} is not a char boundary"
            )));
        }
        if !source.is_empty() {
            self.text
                .insert_utf8(at, source)
                .map_err(|error| DocError::Loro(error.to_string()))?;
            self.mirror.insert_str(at, source);
            self.validate_mirror();
            self.revision += 1;
        }
        Ok(ByteDelta {
            range: at..at,
            inserted: source.to_owned(),
        })
    }

    pub fn delete(&mut self, range: Range<usize>) -> Result<ByteDelta, DocError> {
        if !self.mirror.is_char_boundary(range.start)
            || !self.mirror.is_char_boundary(range.end)
            || range.start > range.end
        {
            return Err(DocError::BadRange(format!(
                "delete range {range:?} is not valid"
            )));
        }
        if !range.is_empty() {
            self.text
                .delete_utf8(range.start, range.len())
                .map_err(|error| DocError::Loro(error.to_string()))?;
            self.mirror.replace_range(range.clone(), "");
            self.validate_mirror();
            self.revision += 1;
        }
        Ok(ByteDelta {
            range,
            inserted: String::new(),
        })
    }

    pub fn replace(&mut self, range: Range<usize>, with: &str) -> Result<ByteDelta, DocError> {
        self.delete(range.clone())?;
        self.insert(range.start, with)?;
        Ok(ByteDelta {
            range,
            inserted: with.to_owned(),
        })
    }

    pub fn replace_many(&mut self, mut ops: Vec<ReplaceOp>) -> Result<Vec<ByteDelta>, DocError> {
        ops.sort_by_key(|op| std::cmp::Reverse(op.range.start));
        for pair in ops.windows(2) {
            if pair[1].range.end > pair[0].range.start {
                return Err(DocError::BadRange(format!(
                    "replace_many ops overlap: {:?} and {:?}",
                    pair[1].range, pair[0].range
                )));
            }
        }
        self.undo
            .group_start()
            .map_err(|error| DocError::Loro(error.to_string()))?;
        let mut deltas = Vec::with_capacity(ops.len());
        for op in ops {
            deltas.push(self.replace(op.range, &op.with)?);
        }
        self.commit();
        self.undo.group_end();
        deltas.reverse();
        Ok(deltas)
    }

    pub fn commit(&mut self) {
        self.doc.commit();
    }

    pub fn can_undo(&self) -> bool {
        self.undo.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.undo.can_redo()
    }

    pub fn undo(&mut self) -> Option<ByteDelta> {
        self.commit();
        let before = std::mem::take(&mut self.mirror);
        let did = self.undo.undo().unwrap_or(false);
        self.mirror = self.text.to_string();
        if did {
            self.revision += 1;
            diff_delta(&before, &self.mirror)
        } else {
            None
        }
    }

    pub fn redo(&mut self) -> Option<ByteDelta> {
        self.commit();
        let before = std::mem::take(&mut self.mirror);
        let did = self.undo.redo().unwrap_or(false);
        self.mirror = self.text.to_string();
        if did {
            self.revision += 1;
            diff_delta(&before, &self.mirror)
        } else {
            None
        }
    }

    pub fn mark_segment(&mut self, range: Range<usize>, key: &str, value: &str) -> Result<(), DocError> {
        if range.is_empty() {
            return Ok(());
        }
        self.text
            .mark_utf8(range, key, value)
            .map_err(|error| DocError::Loro(error.to_string()))
    }

    pub fn unmark_segment(&mut self, range: Range<usize>, key: &str) -> Result<(), DocError> {
        if range.is_empty() {
            return Ok(());
        }
        self.text
            .unmark(byte_to_unicode_range(&self.mirror, range), key)
            .map_err(|error| DocError::Loro(error.to_string()))
    }

    /// All current `prop:*` marks as (byte range, key), sorted by start.
    pub fn segment_marks(&self) -> Vec<(Range<usize>, String)> {
        let mut marks: Vec<(Range<usize>, String)> = Vec::new();
        let mut open: Vec<(Range<usize>, String)> = Vec::new();

        let value = self.text.get_richtext_value();
        let Some(deltas) = value.as_list() else {
            return marks;
        };
        let mut offset = 0;
        for delta in deltas.iter() {
            let Some(map) = delta.as_map() else {
                continue;
            };
            let len = map
                .get("insert")
                .and_then(|value| value.as_string())
                .map(|text| text.len())
                .unwrap_or(0);
            let keys: Vec<String> = map
                .get("attributes")
                .and_then(|value| value.as_map())
                .map(|attributes| {
                    attributes
                        .keys()
                        .filter(|key| key.starts_with("prop:"))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let (kept, closed): (Vec<_>, Vec<_>) =
                open.drain(..).partition(|(_, key)| keys.contains(key));
            marks.extend(closed);
            open = kept;
            for key in keys {
                match open.iter_mut().find(|(_, open_key)| *open_key == key) {
                    Some(run) => run.0.end = offset + len,
                    None => open.push((offset..offset + len, key)),
                }
            }
            offset += len;
        }
        marks.extend(open);
        marks.sort_by(|a, b| (a.0.start, &a.1).cmp(&(b.0.start, &b.1)));
        marks
    }

    pub fn clear_segment_marks(&mut self) -> Result<(), DocError> {
        let marks = self.segment_marks();
        for (range, key) in marks {
            self.unmark_segment(range, &key)?;
        }
        Ok(())
    }

    /// Export every operation in the document as a compact binary patch.
    pub fn export_delta(&self) -> Result<Vec<u8>, DocError> {
        self.doc
            .export(ExportMode::all_updates())
            .map_err(|error| DocError::Loro(error.to_string()))
    }

    /// Encode the document's current oplog version as an opaque token.
    pub fn version_vector(&self) -> Vec<u8> {
        self.doc.oplog_vv().encode()
    }

    /// Export the operations added since `version`.
    pub fn export_delta_since(&self, version: &[u8]) -> Result<Vec<u8>, DocError> {
        let from = if version.is_empty() {
            VersionVector::default()
        } else {
            VersionVector::decode(version)
                .map_err(|error| DocError::BadVersion(error.to_string()))?
        };
        self.doc
            .export(ExportMode::updates(&from))
            .map_err(|error| DocError::Loro(error.to_string()))
    }

    /// Import a remote delta patch, merging concurrent operations.
    pub fn import_delta(&mut self, delta: &[u8]) -> Result<(), DocError> {
        self.doc
            .import(delta)
            .map_err(|error| DocError::Loro(error.to_string()))?;
        self.mirror = self.text.to_string();
        Ok(())
    }

    #[cfg(debug_assertions)]
    fn validate_mirror(&self) {
        debug_assert_eq!(
            self.mirror,
            self.text.to_string(),
            "mirror diverged from loro text"
        );
    }

    #[cfg(not(debug_assertions))]
    fn validate_mirror(&self) {}
}

fn diff_delta(before: &str, after: &str) -> Option<ByteDelta> {
    if before == after {
        return None;
    }
    let prefix = before
        .as_bytes()
        .iter()
        .zip(after.as_bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let mut start = prefix;
    while !(before.is_char_boundary(start) && after.is_char_boundary(start)) {
        start -= 1;
    }
    let max_suffix = before.len().min(after.len()) - start;
    let suffix = before
        .as_bytes()
        .iter()
        .rev()
        .zip(after.as_bytes().iter().rev())
        .take_while(|(a, b)| a == b)
        .count()
        .min(max_suffix);
    let mut suffix = suffix;
    while !(before.is_char_boundary(before.len() - suffix)
        && after.is_char_boundary(after.len() - suffix))
    {
        suffix -= 1;
    }
    Some(ByteDelta {
        range: start..before.len() - suffix,
        inserted: after[start..after.len() - suffix].to_owned(),
    })
}

fn byte_to_unicode_range(text: &str, range: Range<usize>) -> Range<usize> {
    let start = text[..range.start].chars().count();
    let len = text[range].chars().count();
    start..start + len
}

/// A live collaborator: who they are, where their caret is, and when they
/// were last heard from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presence {
    pub peer: String,
    pub name: String,
    pub cursor: Option<usize>,
    pub last_seen_ms: i64,
}

/// Ephemeral presence channel for a shared document.
#[derive(Debug)]
pub struct PresenceStore {
    store: EphemeralStore,
    peer: String,
    local: Arc<RwLock<LocalPresence>>,
    last_set_ms: AtomicI64,
    timeout_ms: i64,
}

impl Clone for PresenceStore {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            peer: self.peer.clone(),
            local: Arc::clone(&self.local),
            last_set_ms: AtomicI64::new(self.last_set_ms.load(Ordering::Relaxed)),
            timeout_ms: self.timeout_ms,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct LocalPresence {
    name: String,
    cursor: Option<usize>,
}

const KEY_NAME: &str = "name";
const KEY_CURSOR: &str = "cursor";
const KEY_SEEN: &str = "seen";

impl PresenceStore {
    pub fn new(peer: impl Into<String>, name: impl Into<String>, timeout_ms: i64) -> Self {
        Self {
            store: EphemeralStore::new(timeout_ms),
            peer: peer.into(),
            local: Arc::new(RwLock::new(LocalPresence {
                name: name.into(),
                cursor: None,
            })),
            last_set_ms: AtomicI64::new(0),
            timeout_ms,
        }
    }

    pub fn peer(&self) -> &str {
        &self.peer
    }

    fn publish(&self) {
        let local = match self.local.read() {
            Ok(local) => local,
            Err(poisoned) => poisoned.into_inner(),
        };
        let seen = self.reserve_timestamp();
        let mut fields = vec![
            (KEY_NAME.to_string(), LoroValue::from(local.name.clone())),
            (KEY_SEEN.to_string(), LoroValue::from(seen)),
        ];
        if let Some(cursor) = local.cursor {
            fields.push((KEY_CURSOR.to_string(), LoroValue::from(cursor as i64)));
        }
        self.store
            .set(&self.peer, LoroValue::Map(LoroMapValue::from(fields)));
    }

    /// Reserve a millisecond strictly greater than every previously reserved
    /// one so two publishes in one millisecond are not deduplicated.
    fn reserve_timestamp(&self) -> i64 {
        loop {
            let seen = now_ms();
            let last = self.last_set_ms.load(Ordering::Relaxed);
            if seen > last {
                if self
                    .last_set_ms
                    .compare_exchange(last, seen, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    return seen;
                }
            } else {
                std::hint::spin_loop();
            }
        }
    }

    pub fn set_name(&self, name: impl Into<String>) {
        match self.local.write() {
            Ok(mut local) => local.name = name.into(),
            Err(poisoned) => poisoned.into_inner().name = name.into(),
        }
        self.publish();
    }

    pub fn set_cursor(&self, cursor: Option<usize>) {
        match self.local.write() {
            Ok(mut local) => local.cursor = cursor,
            Err(poisoned) => poisoned.into_inner().cursor = cursor,
        }
        self.publish();
    }

    pub fn encode(&self) -> Vec<u8> {
        self.store.encode(&self.peer)
    }

    pub fn encode_all(&self) -> Vec<u8> {
        self.store.encode_all()
    }

    pub fn apply(&self, blob: &[u8]) -> Result<(), Box<str>> {
        self.store.apply(blob)
    }

    pub fn remove_outdated(&self) {
        self.store.remove_outdated();
    }

    /// The live peer list, self excluded, sorted by peer id.
    pub fn peers(&self) -> Vec<Presence> {
        let mut peers: Vec<Presence> = self
            .store
            .get_all_states()
            .iter()
            .filter(|(id, _)| id.as_str() != self.peer)
            .filter_map(|(id, value)| decode_presence(id, value))
            .filter(|presence| !self.expired(presence.last_seen_ms))
            .collect();
        peers.sort_by(|a, b| a.peer.cmp(&b.peer));
        peers
    }

    fn expired(&self, last_seen_ms: i64) -> bool {
        now_ms().saturating_sub(last_seen_ms) > self.timeout_ms
    }

    pub fn subscribe_local_updates(
        &self,
        callback: loro::awareness::LocalEphemeralCallback,
    ) -> loro::Subscription {
        self.store.subscribe_local_updates(callback)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn decode_presence(peer: &str, value: &LoroValue) -> Option<Presence> {
    let LoroValue::Map(map) = value else {
        return None;
    };
    let name = match map.get(KEY_NAME) {
        Some(LoroValue::String(name)) => name.to_string(),
        _ => return None,
    };
    let cursor = match map.get(KEY_CURSOR) {
        Some(LoroValue::I64(cursor)) if *cursor >= 0 => Some(*cursor as usize),
        _ => None,
    };
    let last_seen_ms = match map.get(KEY_SEEN) {
        Some(LoroValue::I64(seen)) => *seen,
        _ => 0,
    };
    Some(Presence {
        peer: peer.to_string(),
        name,
        cursor,
        last_seen_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_delete_and_anchors_roundtrip() {
        let mut doc = MathDoc::with_text("hello 👋 world").expect("doc");
        let world = doc.text().find("world").expect("world offset");
        let anchor = doc.create_anchor(world, -1).expect("anchor");
        doc.insert(0, "> inserted 👋\n").expect("insert");
        let shifted = doc.text().find("world").expect("shifted world");
        assert_eq!(doc.resolve_anchor(&anchor.encoded, anchor.fallback), shifted);
        assert_eq!(doc.text(), "> inserted 👋\nhello 👋 world");
        let hello = doc.text().find("hello").expect("hello offset");
        doc.delete(0..hello).expect("delete");
        assert_eq!(doc.text(), "hello 👋 world");
    }

    #[test]
    fn snapshot_roundtrip_preserves_text_and_marks() {
        let mut doc = MathDoc::with_text("f(x) is nice").expect("doc");
        doc.mark_segment(0..4, "prop:function", "seg1").expect("mark");
        doc.commit();
        let bytes = doc.snapshot().expect("snapshot");
        let restored = MathDoc::from_snapshot(&bytes).expect("restore");
        assert_eq!(restored.text(), "f(x) is nice");
        assert_eq!(
            restored.segment_marks(),
            vec![(0..4, "prop:function".to_string())]
        );
    }

    #[test]
    fn replace_many_returns_ascending_deltas() {
        let mut doc = MathDoc::with_text("aaa bbb ccc").expect("doc");
        let deltas = doc
            .replace_many(vec![
                ReplaceOp {
                    range: 8..11,
                    with: "C".to_string(),
                },
                ReplaceOp {
                    range: 0..3,
                    with: "AA".to_string(),
                },
            ])
            .expect("replace");
        assert_eq!(doc.text(), "AA bbb C");
        assert_eq!(deltas[0].range, 0..3);
        assert_eq!(deltas[0].inserted, "AA");
        assert_eq!(deltas[1].range, 8..11);
        assert_eq!(deltas[1].inserted, "C");
    }

    #[test]
    fn undo_redo_reports_deltas() {
        let mut doc = MathDoc::with_text("base").expect("doc");
        doc.commit();
        doc.insert(4, " plus").expect("insert");
        doc.commit();
        let delta = doc.undo().expect("undo change");
        assert_eq!(doc.text(), "base");
        assert_eq!(delta.range, 4..9);
        let delta = doc.redo().expect("redo change");
        assert_eq!(doc.text(), "base plus");
        assert_eq!(delta.range, 4..4);
        assert_eq!(delta.inserted, " plus");
    }

    #[test]
    fn invalid_range_is_reported_not_panicked() {
        let mut doc = MathDoc::with_text("a👋b").expect("doc");
        assert!(matches!(doc.insert(2, "x"), Err(DocError::BadRange(_))));
        assert!(matches!(doc.delete(3..4), Err(DocError::BadRange(_))));
        assert_eq!(doc.text(), "a👋b");
    }

    #[test]
    fn two_docs_converge_after_delta_exchange() {
        let mut doc_a = MathDoc::new();
        let mut doc_b = MathDoc::new();
        doc_a.insert(0, "hello from A").expect("insert a");
        doc_b.insert(0, "hello from B").expect("insert b");
        let delta_a = doc_a.export_delta().expect("delta a");
        let delta_b = doc_b.export_delta().expect("delta b");
        doc_a.import_delta(&delta_b).expect("import b");
        doc_b.import_delta(&delta_a).expect("import a");
        assert_eq!(doc_a.text(), doc_b.text());
    }

    #[test]
    fn late_joiner_receives_only_missing_operations() {
        let source = MathDoc::with_text("shared base").expect("source");
        let mut late = MathDoc::new();
        let all = source
            .export_delta_since(&late.version_vector())
            .expect("all updates");
        late.import_delta(&all).expect("import");
        assert_eq!(late.text(), source.text());

        let caught_up = late.version_vector();
        let no_ops = source
            .export_delta_since(&caught_up)
            .expect("caught up");
        let before = late.text().to_string();
        late.import_delta(&no_ops).expect("no-op import");
        assert_eq!(late.text(), before);
    }

    #[test]
    fn malformed_version_token_is_rejected() {
        let doc = MathDoc::with_text("content").expect("doc");
        let error = doc
            .export_delta_since(b"not a version vector")
            .expect_err("garbage must not be treated as empty");
        assert!(matches!(error, DocError::BadVersion(_)));
    }

    #[test]
    fn presence_roundtrips_and_expires() {
        let alice = PresenceStore::new("peer-a", "Alice", 60_000);
        let bob = PresenceStore::new("peer-b", "Bob", 60_000);
        alice.set_cursor(Some(12));
        bob.apply(&alice.encode()).expect("apply");
        let peers = bob.peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].peer, "peer-a");
        assert_eq!(peers[0].name, "Alice");
        assert_eq!(peers[0].cursor, Some(12));
        alice.set_cursor(None);
        bob.apply(&alice.encode()).expect("apply leave");
        assert_eq!(bob.peers()[0].cursor, None);

        let short = PresenceStore::new("peer-c", "Carol", 1);
        let short_observer = PresenceStore::new("peer-d", "Dan", 1);
        short.set_cursor(Some(1));
        short_observer.apply(&short.encode()).expect("apply short");
        assert_eq!(short_observer.peers().len(), 1);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(short_observer.peers().is_empty());
    }

    #[test]
    fn extreme_peer_timestamp_does_not_overflow() {
        let store = PresenceStore::new("peer-a", "Alice", 60_000);
        for hostile in [i64::MIN, i64::MIN + 1, -1, 0] {
            assert!(store.expired(hostile), "{hostile} must read as expired");
        }
        assert!(!store.expired(i64::MAX));
    }
}
