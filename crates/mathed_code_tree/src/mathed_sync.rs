//! Port of the Typst-free Loro document and sync primitives from
//! `velysterm/crates/mathed_core/src/{doc.rs,sync.rs}`.
//!
//! Public text offsets are UTF-8 byte offsets. The Loro text container keeps
//! the upstream `source` id so a Suzuri note and an `emthin` document share
//! the same CRDT container.

use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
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
    Io(String),
}

impl fmt::Display for DocError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadSnapshot(message) => write!(formatter, "invalid snapshot: {message}"),
            Self::Loro(message) => write!(formatter, "loro error: {message}"),
            Self::BadVersion(message) => write!(formatter, "invalid version token: {message}"),
            Self::BadRange(message) => write!(formatter, "invalid text range: {message}"),
            Self::Io(message) => write!(formatter, "sidecar io error: {message}"),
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

    /// Ingest an external disk edit as one prefix/suffix-trimmed byte delta.
    pub fn sync_external_text(&mut self, disk_text: &str) -> Result<Option<ByteDelta>, DocError> {
        let Some(diff) = diff_delta(self.text(), disk_text) else {
            return Ok(None);
        };
        let delta = self.replace(diff.range, &diff.inserted)?;
        self.commit();
        Ok(Some(delta))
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


/// `<data_dir>/mathed/loro/<blake3(path)>.loro`.
pub fn sidecar_path(data_dir: &Path, document_path: &Path) -> PathBuf {
    let hash = blake3::hash(document_path.as_os_str().as_encoded_bytes());
    data_dir
        .join("mathed")
        .join("loro")
        .join(format!("{}.loro", hash.to_hex()))
}

pub fn save_sidecar(
    data_dir: &Path,
    document_path: &Path,
    doc: &MathDoc,
) -> Result<PathBuf, DocError> {
    let path = sidecar_path(data_dir, document_path);
    let parent = path
        .parent()
        .ok_or_else(|| DocError::Io(format!("no parent directory for {}", path.display())))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| DocError::Io(format!("{}: {error}", parent.display())))?;
    let bytes = doc.snapshot()?;
    let temporary = path.with_extension("loro.tmp");
    std::fs::write(&temporary, bytes)
        .map_err(|error| DocError::Io(format!("{}: {error}", temporary.display())))?;
    std::fs::rename(&temporary, &path)
        .map_err(|error| DocError::Io(format!("{}: {error}", path.display())))?;
    Ok(path)
}

pub fn load_sidecar(data_dir: &Path, document_path: &Path) -> Result<Option<MathDoc>, DocError> {
    let path = sidecar_path(data_dir, document_path);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(DocError::Io(format!("{}: {error}", path.display()))),
    };
    match MathDoc::from_snapshot(&bytes) {
        Ok(doc) => Ok(Some(doc)),
        Err(DocError::BadSnapshot(message)) => {
            Err(DocError::BadSnapshot(format!("{}: {message}", path.display())))
        }
        Err(error) => Err(error),
    }
}

pub struct SidecarSession {
    pub doc: MathDoc,
    pub external_edit: Option<ByteDelta>,
}

/// Open from the sidecar, or create one from `disk_text`. An external disk
/// change is ingested as one delta and saved back to the sidecar.
pub fn open_sidecar_document(
    data_dir: &Path,
    document_path: &Path,
    disk_text: &str,
) -> Result<SidecarSession, DocError> {
    let (doc, external_edit) = match load_sidecar(data_dir, document_path)? {
        Some(mut doc) => {
            let external_edit = doc.sync_external_text(disk_text)?;
            (doc, external_edit)
        }
        None => (MathDoc::with_text(disk_text)?, None),
    };
    save_sidecar(data_dir, document_path, &doc)?;
    Ok(SidecarSession { doc, external_edit })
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


/// A block range in byte offsets, as `[start, end)`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct BlockRange {
    pub start: usize,
    pub end: usize,
}

impl BlockRange {
    pub fn new(start: usize, end: usize) -> BlockRange {
        BlockRange { start, end }
    }

    pub fn overlaps(&self, other: &BlockRange) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        self.start < other.end && other.start < self.end
    }

    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    /// An insertion at the edge of someone else's edit is a conflict in
    /// practice, even though the byte ranges are disjoint.
    pub fn overlaps_with(&self, other: &BlockRange) -> bool {
        if self.overlaps(other) {
            return true;
        }
        if self.is_empty() && !other.is_empty() {
            return other.start <= self.start && self.start <= other.end;
        }
        if other.is_empty() && !self.is_empty() {
            return self.start <= other.start && other.start <= self.end;
        }
        false
    }

    fn union(&self, other: &BlockRange) -> BlockRange {
        BlockRange::new(self.start.min(other.start), self.end.max(other.end))
    }
}

pub fn footprints_overlap(a: &[BlockRange], b: &[BlockRange]) -> bool {
    a.iter().any(|x| b.iter().any(|y| x.overlaps_with(y)))
}

pub fn overlapping_pairs(a: &[BlockRange], b: &[BlockRange]) -> Vec<(BlockRange, BlockRange)> {
    let mut out = Vec::new();
    for x in a {
        for y in b {
            if x.overlaps_with(y) {
                out.push((*x, *y));
            }
        }
    }
    out
}

/// A delta plus what the sender says it touched.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DeltaPacket {
    pub revision: u64,
    pub base_revision: u64,
    pub blocks: Vec<BlockRange>,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ConflictRecord {
    pub peer: String,
    pub their_revision: u64,
    pub their_base: u64,
    pub my_revision: u64,
    pub their_blocks: Vec<BlockRange>,
    pub my_blocks: Vec<BlockRange>,
    pub overlaps: Vec<(BlockRange, BlockRange)>,
}

impl ConflictRecord {
    pub fn explain(&self) -> String {
        let pairs = self
            .overlaps
            .iter()
            .map(|(t, m)| format!("{}..{} vs {}..{}", t.start, t.end, m.start, m.end))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{} edited the same block{} as this document since revision {} (now at \
             revision {}): {}. The edits were merged; re-check the acceptance \
             criteria for both sides before keeping the result.",
            self.peer,
            if self.overlaps.len() == 1 { "" } else { "s" },
            self.their_base,
            self.my_revision,
            pairs
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ImportOutcome {
    Clean,
    Conflicted(ConflictRecord),
}

impl ImportOutcome {
    pub fn conflict(&self) -> Option<&ConflictRecord> {
        match self {
            ImportOutcome::Clean => None,
            ImportOutcome::Conflicted(conflict) => Some(conflict),
        }
    }

    pub fn is_clean(&self) -> bool {
        matches!(self, ImportOutcome::Clean)
    }
}

/// Ranges per revision, not one merged set: "changed since revision R" has to
/// be answerable for each incoming packet's base.
#[derive(Debug, Clone, Default)]
pub struct Footprint {
    history: Vec<Vec<BlockRange>>,
    /// Absolute revision of `history[0]`, so trimming never rewinds `revision()`.
    base_revision: u64,
}

impl Footprint {
    pub fn new() -> Footprint {
        Footprint::default()
    }

    pub fn revision(&self) -> u64 {
        self.base_revision + self.history.len() as u64
    }

    pub fn record(&mut self, blocks: Vec<BlockRange>) -> u64 {
        self.history.push(blocks);
        self.revision()
    }

    /// Unknown bases fail closed: false positives are recoverable, a missed
    /// collision is not.
    pub fn since(&self, base: u64) -> Vec<BlockRange> {
        if base == self.revision() {
            return Vec::new();
        }
        let from = if base > self.revision() {
            0
        } else {
            base.saturating_sub(self.base_revision) as usize
        };
        let mut out: Vec<BlockRange> = Vec::new();
        for revs in &self.history[from.min(self.history.len())..] {
            for range in revs {
                match out.iter_mut().find(|entry: &&mut BlockRange| entry.overlaps(range)) {
                    Some(entry) => *entry = entry.union(range),
                    None => out.push(*range),
                }
            }
        }
        out
    }

    pub fn truncate_below(&mut self, keep_from: u64) {
        let drop_count = keep_from
            .saturating_sub(self.base_revision + 1)
            .min(self.history.len() as u64) as usize;
        if drop_count > 0 {
            self.history.drain(..drop_count);
            self.base_revision += drop_count as u64;
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ConflictTracker {
    peer: String,
    mine: Footprint,
    theirs: std::collections::BTreeMap<u64, Vec<BlockRange>>,
}

impl ConflictTracker {
    pub fn new(peer: impl Into<String>) -> ConflictTracker {
        ConflictTracker {
            peer: peer.into(),
            mine: Footprint::new(),
            theirs: std::collections::BTreeMap::new(),
        }
    }

    pub fn anonymous() -> ConflictTracker {
        ConflictTracker {
            peer: String::new(),
            mine: Footprint::new(),
            theirs: std::collections::BTreeMap::new(),
        }
    }

    pub fn revision(&self) -> u64 {
        self.mine.revision()
    }

    pub fn local_edit(&mut self, blocks: Vec<BlockRange>, bytes: Vec<u8>) -> DeltaPacket {
        let base = self.mine.revision();
        let revision = self.mine.record(blocks.clone());
        self.theirs.insert(revision, blocks.clone());
        DeltaPacket {
            revision,
            base_revision: base,
            blocks,
            bytes,
        }
    }

    pub fn classify(&self, packet: &DeltaPacket) -> ImportOutcome {
        self.classify_from(&self.peer, packet)
    }

    pub fn classify_from(&self, peer: &str, packet: &DeltaPacket) -> ImportOutcome {
        let mine_since = self.mine.since(packet.base_revision);
        if !footprints_overlap(&packet.blocks, &mine_since) {
            return ImportOutcome::Clean;
        }
        let overlaps = overlapping_pairs(&packet.blocks, &mine_since);
        ImportOutcome::Conflicted(ConflictRecord {
            peer: peer.to_string(),
            their_revision: packet.revision,
            their_base: packet.base_revision,
            my_revision: self.mine.revision(),
            their_blocks: packet.blocks.clone(),
            my_blocks: mine_since,
            overlaps,
        })
    }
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

#[cfg(test)]
mod conflict_tests {
    use super::*;

    fn range(start: usize, end: usize) -> BlockRange {
        BlockRange::new(start, end)
    }

    fn packet(base: u64, revision: u64, blocks: Vec<BlockRange>) -> DeltaPacket {
        DeltaPacket {
            revision,
            base_revision: base,
            blocks,
            bytes: Vec::new(),
        }
    }

    #[test]
    fn overlapping_ranges_are_detected() {
        assert!(range(0, 10).overlaps(&range(5, 15)));
        assert!(range(5, 15).overlaps(&range(0, 10)));
        assert!(range(0, 10).overlaps(&range(0, 10)));
        assert!(!range(0, 10).overlaps(&range(10, 20)));
    }

    #[test]
    fn an_empty_range_never_overlaps_another_empty_range() {
        assert!(!range(5, 5).overlaps(&range(5, 5)));
        assert!(range(5, 5).is_empty());
    }

    #[test]
    fn an_insertion_at_the_edge_of_someone_elses_edit_is_a_conflict() {
        assert!(!range(5, 5).overlaps(&range(0, 10)));
        assert!(range(5, 5).overlaps_with(&range(0, 10)));
        assert!(range(0, 10).overlaps_with(&range(5, 5)));
        assert!(range(0, 10).overlaps_with(&range(10, 10)));
        assert!(!range(0, 10).overlaps_with(&range(11, 11)));
    }

    #[test]
    fn overlapping_pairs_name_both_sides() {
        let pairs = overlapping_pairs(&[range(0, 10), range(100, 110)], &[range(5, 15)]);
        assert_eq!(pairs, vec![(range(0, 10), range(5, 15))]);
    }

    #[test]
    fn an_untouched_document_is_at_revision_zero() {
        let footprint = Footprint::new();
        assert_eq!(footprint.revision(), 0);
        assert!(footprint.since(0).is_empty());
    }

    #[test]
    fn since_excludes_the_base_revision_itself() {
        let mut footprint = Footprint::new();
        footprint.record(vec![range(0, 10)]);
        footprint.record(vec![range(50, 60)]);
        assert!(footprint.since(2).is_empty());
        assert_eq!(footprint.since(1), vec![range(50, 60)]);
        assert_eq!(footprint.since(0).len(), 2);
    }

    #[test]
    fn since_merges_touching_ranges() {
        let mut footprint = Footprint::new();
        footprint.record(vec![range(0, 10)]);
        footprint.record(vec![range(8, 20)]);
        let since = footprint.since(0);
        assert_eq!(since, vec![range(0, 20)]);
    }

    #[test]
    fn an_unknown_base_fails_closed() {
        let mut footprint = Footprint::new();
        footprint.record(vec![range(0, 10)]);
        assert_eq!(footprint.since(9999), vec![range(0, 10)]);
    }

    #[test]
    fn truncating_history_degrades_to_the_fail_closed_answer() {
        let mut footprint = Footprint::new();
        footprint.record(vec![range(0, 10)]);
        footprint.record(vec![range(20, 30)]);
        footprint.truncate_below(2);
        assert_eq!(footprint.revision(), 2);
        assert_eq!(footprint.since(0), vec![range(20, 30)]);
    }

    #[test]
    fn classify_from_names_the_sender_rather_than_a_default_peer() {
        let mut tracker = ConflictTracker::anonymous();
        tracker.local_edit(vec![range(0, 10)], Vec::new());
        let from = tracker
            .classify_from("w7", &packet(0, 2, vec![range(5, 15)]))
            .conflict()
            .expect("conflict")
            .peer
            .clone();
        assert_eq!(from, "w7");

        let mut named = ConflictTracker::new("w2");
        named.local_edit(vec![range(0, 10)], Vec::new());
        let peer = named
            .classify(&packet(0, 2, vec![range(5, 15)]))
            .conflict()
            .expect("conflict")
            .peer
            .clone();
        assert_eq!(peer, "w2");
    }

    #[test]
    fn a_peer_working_on_disjoint_blocks_imports_clean() {
        let mut tracker = ConflictTracker::new("w2");
        tracker.local_edit(vec![range(0, 10)], Vec::new());
        assert!(tracker.classify(&packet(0, 2, vec![range(100, 110)])).is_clean());
    }

    #[test]
    fn a_peer_touching_the_same_block_is_reported() {
        let mut tracker = ConflictTracker::new("w2");
        tracker.local_edit(vec![range(0, 10)], Vec::new());
        let outcome = tracker.classify(&packet(0, 2, vec![range(5, 15)]));
        let conflict = outcome.conflict().expect("conflict");
        assert_eq!(conflict.peer, "w2");
        assert_eq!(conflict.their_base, 0);
        assert_eq!(conflict.overlaps, vec![(range(5, 15), range(0, 10))]);
    }

    #[test]
    fn work_done_before_the_peers_base_is_not_a_conflict() {
        let mut tracker = ConflictTracker::new("w2");
        tracker.local_edit(vec![range(0, 10)], Vec::new());
        assert!(tracker.classify(&packet(1, 2, vec![range(0, 10)])).is_clean());
    }

    #[test]
    fn an_undeclared_footprint_is_treated_as_clean_but_says_nothing() {
        let mut tracker = ConflictTracker::new("legacy");
        tracker.local_edit(vec![range(0, 10)], Vec::new());
        assert!(tracker.classify(&packet(0, 1, Vec::new())).is_clean());
    }

    #[test]
    fn a_conflict_record_explains_itself() {
        let mut tracker = ConflictTracker::new("w2");
        tracker.local_edit(vec![range(0, 10)], Vec::new());
        let conflict = tracker
            .classify(&packet(0, 2, vec![range(5, 15)]))
            .conflict()
            .expect("conflict")
            .clone();
        let text = conflict.explain();
        assert!(text.contains("w2"), "{text}");
        assert!(text.contains("re-check"), "{text}");
        assert!(text.contains("merged"), "{text}");
    }

    #[test]
    fn delta_packet_roundtrips_through_json() {
        let packet = packet(0, 1, vec![range(0, 4)]);
        let json = serde_json::to_string(&packet).expect("serialize");
        let restored: DeltaPacket = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored, packet);
    }

    #[test]
    fn two_agents_editing_one_block_converge_and_the_collision_is_surfaced() {
        let mut doc_a = MathDoc::new();
        let mut doc_b = MathDoc::new();
        doc_a.insert(0, "shared block").expect("insert");
        doc_b
            .import_delta(&doc_a.export_delta().expect("delta"))
            .expect("import");

        let mut tracker_a = ConflictTracker::new("doc_b");
        let mut tracker_b = ConflictTracker::new("doc_a");

        let len = doc_a.text().len();
        doc_a.insert(len, " A edit").expect("insert");
        let packet_a = tracker_a.local_edit(
            vec![range(0, doc_a.text().len())],
            doc_a.export_delta().expect("delta"),
        );

        let len = doc_b.text().len();
        doc_b.insert(len, " B edit").expect("insert");
        let packet_b = tracker_b.local_edit(
            vec![range(0, doc_b.text().len())],
            doc_b.export_delta().expect("delta"),
        );

        assert!(tracker_a.classify(&packet_b).conflict().is_some());
        assert!(tracker_b.classify(&packet_a).conflict().is_some());

        doc_a.import_delta(&packet_b.bytes).expect("import");
        doc_b.import_delta(&packet_a.bytes).expect("import");
        assert_eq!(doc_a.text(), doc_b.text());
    }

    #[test]
    fn two_agents_editing_different_blocks_converge_without_a_conflict() {
        let mut doc_a = MathDoc::new();
        let mut doc_b = MathDoc::new();
        doc_a.insert(0, "AAAA\nBBBB").expect("insert");
        doc_b
            .import_delta(&doc_a.export_delta().expect("delta"))
            .expect("import");

        let mut tracker_a = ConflictTracker::new("doc_b");
        let mut tracker_b = ConflictTracker::new("doc_a");

        let len = doc_a.text().len();
        doc_a.insert(len, " more A").expect("insert");
        let packet_a = tracker_a.local_edit(
            vec![range(0, 4)],
            doc_a.export_delta().expect("delta"),
        );

        doc_b.insert(0, "more B ").expect("insert");
        let packet_b = tracker_b.local_edit(
            vec![range(5, 9)],
            doc_b.export_delta().expect("delta"),
        );

        assert!(tracker_a.classify(&packet_b).is_clean());
        assert!(tracker_b.classify(&packet_a).is_clean());

        doc_a.import_delta(&packet_b.bytes).expect("import");
        doc_b.import_delta(&packet_a.bytes).expect("import");
        assert_eq!(doc_a.text(), doc_b.text());
    }
}

#[cfg(test)]
mod sidecar_tests {
    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "suzuri_mathed_sidecar_{name}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn sidecar_path_is_stable_and_distinct_per_document() {
        let data_dir = Path::new("/data/user/0/app/files");
        let first = sidecar_path(data_dir, Path::new("/notes/math.md"));
        let again = sidecar_path(data_dir, Path::new("/notes/math.md"));
        let other = sidecar_path(data_dir, Path::new("/notes/other.md"));
        assert_eq!(first, again);
        assert_ne!(first, other);
        assert!(first.starts_with(data_dir.join("mathed").join("loro")));
        assert_eq!(first.extension().and_then(|value| value.to_str()), Some("loro"));
    }

    #[test]
    fn sidecar_round_trip_and_external_edit_ingest() {
        let dir = scratch_dir("roundtrip");
        let data_dir = dir.join("data");
        let document = dir.join("note.md");

        let first = open_sidecar_document(&data_dir, &document, "alpha beta").expect("open");
        assert!(first.external_edit.is_none());
        assert_eq!(first.doc.text(), "alpha beta");
        assert!(sidecar_path(&data_dir, &document).is_file());

        let resumed = open_sidecar_document(&data_dir, &document, "alpha beta").expect("resume");
        assert!(resumed.external_edit.is_none());
        assert_eq!(resumed.doc.text(), "alpha beta");

        let changed =
            open_sidecar_document(&data_dir, &document, "alpha gamma").expect("external edit");
        let delta = changed.external_edit.expect("external edit delta");
        assert_eq!(delta.range, 6..9);
        assert_eq!(delta.inserted, "gamm");
        assert_eq!(changed.doc.text(), "alpha gamma");
        let stored = load_sidecar(&data_dir, &document)
            .expect("load")
            .expect("sidecar exists");
        assert_eq!(stored.text(), "alpha gamma");

        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }

    #[test]
    fn sync_external_text_keeps_utf8_boundaries() {
        let mut doc = MathDoc::with_text("a 👋 b").expect("doc");
        let delta = doc.sync_external_text("a 🙏 b").expect("sync").expect("delta");
        assert_eq!(doc.text(), "a 🙏 b");
        assert_eq!(delta.range, 2..6);
        assert_eq!(delta.inserted, "🙏");
    }
}
