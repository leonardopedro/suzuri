//! Port of the Typst-free Loro document and sync primitives from
//! `velysterm/crates/mathed_core/src/{doc.rs,sync.rs}`.
//!
//! Public text offsets are UTF-8 byte offsets. The Loro text container keeps
//! the upstream `source` id so a Suzuri note and an `emthin` document share
//! the same CRDT container.

use std::fmt;
use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};

use loro::awareness::EphemeralStore;
use loro::cursor::{Cursor, Side};
use loro::{
    ExpandType, ExportMode, ID, LoroDoc, LoroMapValue, LoroText, LoroValue, StyleConfig, UndoManager,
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
        // One commit per buffer transaction so history entries stay distinct
        // instead of merging inside Loro's default time window.
        doc.set_change_merge_interval(-1);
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

    /// Commit the pending edit with a local-only origin tag so event
    /// subscribers can attribute it to the editing replica.
    pub fn commit_with_origin(&mut self, origin: &str) {
        self.doc.set_next_commit_origin(origin);
        self.doc.set_next_commit_message(origin);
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
        self.segment_marks_with_values()
            .into_iter()
            .map(|(range, key, _value)| (range, key))
            .collect()
    }

    /// All current `prop:*` marks as `(byte range, key, value)`, sorted by
    /// start. A change of value closes the old run and starts a new one.
    pub fn segment_marks_with_values(&self) -> Vec<(Range<usize>, String, String)> {
        let mut marks: Vec<(Range<usize>, String, String)> = Vec::new();
        let mut open: Vec<(Range<usize>, String, String)> = Vec::new();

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
            let attributes: Vec<(String, String)> = map
                .get("attributes")
                .and_then(|value| value.as_map())
                .map(|attributes| {
                    attributes
                        .keys()
                        .filter(|key| key.starts_with("prop:"))
                        .map(|key| {
                            let attribute = attributes
                                .get(key)
                                .and_then(|value| value.as_string())
                                .map(|string| string.to_string())
                                .unwrap_or_default();
                            (key.clone(), attribute)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let (kept, closed): (Vec<_>, Vec<_>) = open
                .drain(..)
                .partition(|(_, key, value)| {
                    attributes
                        .iter()
                        .any(|(open_key, open_value)| open_key == key && open_value == value)
                });
            marks.extend(closed);
            open = kept;
            for (key, attribute) in attributes {
                match open
                    .iter_mut()
                    .find(|(_, open_key, open_value)| *open_key == key && *open_value == attribute)
                {
                    Some(run) => run.0.end = offset + len,
                    None => open.push((offset..offset + len, key, attribute)),
                }
            }
            offset += len;
        }
        marks.extend(open);
        marks.sort_by(|a, b| (a.0.start, &a.1, &a.2).cmp(&(b.0.start, &b.1, &b.2)));
        marks
    }

    /// Byte ranges and option strings of `prop:terminal` modifiers, in document
    /// order. Each option string is the mark value (for example `cols=80`).
    pub fn terminal_segments(&self) -> Vec<(Range<usize>, String)> {
        self.segment_marks_with_values()
            .into_iter()
            .filter(|(range, key, _)| key == "prop:terminal" && !range.is_empty())
            .map(|(range, _key, value)| (range, value))
            .collect()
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

    /// List the retained oplog commits, oldest first. Only the newest
    /// [`HISTORY_LIMIT`] commits are returned.
    pub fn history(&self) -> Result<Vec<HistoryEntry>, DocError> {
        let changes = self.history_changes()?;
        let start = changes.len().saturating_sub(HISTORY_LIMIT);
        let last = changes.len().saturating_sub(1);
        Ok(changes[start..]
            .iter()
            .enumerate()
            .map(|(offset, change)| HistoryEntry {
                seq: change.seq,
                version: change.version.clone(),
                timestamp: change.timestamp,
                owner: change.owner.clone(),
                is_current: start + offset == last,
            })
            .collect())
    }

    /// Read-only preview of one retained version. The live document is not
    /// changed.
    pub fn preview_version(&self, version: &[u8]) -> Result<HistoryPreview, HistoryStatus> {
        let unavailable = |reason: String| HistoryStatus::Unavailable { reason };
        let changes = self
            .history_changes()
            .map_err(|error| unavailable(error.to_string()))?;
        let change = changes
            .iter()
            .find(|change| change.version == version)
            .ok_or_else(|| unavailable("the requested version is not in this history".to_owned()))?;
        if change.seq + HISTORY_LIMIT as u64 <= changes.len() as u64 {
            return Err(unavailable(
                "the requested version is older than the retained history".to_owned(),
            ));
        }
        let decoded = VersionVector::decode(version)
            .map_err(|error| unavailable(format!("invalid version token: {error}")))?;
        let frontiers = self.doc.vv_to_frontiers(&decoded);
        let fork = self
            .doc
            .fork_at(&frontiers)
            .map_err(|error| unavailable(format!("retained version could not be read: {error}")))?;
        let fork = MathDoc::from_doc(fork);
        let text = fork.text().to_owned();
        let mut marks = fork.segment_marks();
        marks.sort_by(|a, b| (a.0.start, a.0.end, &a.1).cmp(&(b.0.start, b.0.end, &b.1)));
        let content_digest = content_digest(&text, &marks);
        Ok(HistoryPreview {
            seq: change.seq,
            version: change.version.clone(),
            owner: change.owner.clone(),
            timestamp: change.timestamp,
            text,
            marks,
            content_digest,
        })
    }

    /// Restore the document to `version` as a new forward commit. The returned
    /// delta is the single text replacement against the pre-restore text.
    pub fn restore_version(&mut self, version: &[u8]) -> Result<Option<ByteDelta>, DocError> {
        let decoded = VersionVector::decode(version)
            .map_err(|error| DocError::BadVersion(error.to_string()))?;
        let frontiers = self.doc.vv_to_frontiers(&decoded);
        let before = self.mirror.clone();
        self.doc.set_next_commit_origin("history-restore");
        self.doc.set_next_commit_message("history-restore");
        self.doc
            .revert_to(&frontiers)
            .map_err(|error| DocError::Loro(error.to_string()))?;
        self.doc.commit();
        self.mirror = self.text.to_string();
        self.validate_mirror();
        let delta = diff_delta(&before, &self.mirror);
        if delta.is_some() {
            self.revision += 1;
        }
        Ok(delta)
    }

    fn history_changes(&self) -> Result<Vec<HistoryChange>, DocError> {
        self.doc.commit();
        let frontiers = self.doc.oplog_frontiers();
        let ids: Vec<ID> = frontiers.iter().collect();
        let mut metas = Vec::new();
        if !ids.is_empty() {
            self.doc
                .travel_change_ancestors(&ids, &mut |meta| {
                    metas.push(meta);
                    ControlFlow::Continue(())
                })
                .map_err(|error| DocError::Loro(error.to_string()))?;
        }
        metas.reverse();
        let mut version = VersionVector::default();
        let mut changes = Vec::with_capacity(metas.len());
        for (index, meta) in metas.into_iter().enumerate() {
            let last_counter = meta.id.counter + meta.len as i32 - 1;
            version.set_last(ID {
                peer: meta.id.peer,
                counter: last_counter,
            });
            changes.push(HistoryChange {
                seq: index as u64 + 1,
                version: version.encode(),
                timestamp: meta.timestamp,
                owner: meta
                    .message
                    .as_ref()
                    .map(|message| message.to_string())
                    .unwrap_or_else(|| "local".to_owned()),
            });
        }
        Ok(changes)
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

/// The smallest single replacement that turns `before` into `after`.
/// Returns `None` when the text is unchanged.
pub fn diff_delta(before: &str, after: &str) -> Option<ByteDelta> {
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


/// How many newest oplog commits a history listing retains.
pub const HISTORY_LIMIT: usize = 30;

/// One oplog commit in the bounded history window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// 1-based index of the commit in the whole oplog.
    pub seq: u64,
    /// Opaque version token understood by [`MathDoc::preview_version`] and
    /// [`MathDoc::restore_version`].
    pub version: Vec<u8>,
    /// Unix seconds when the commit was written.
    pub timestamp: i64,
    /// The commit origin, or `local` when no origin was recorded.
    pub owner: String,
    pub is_current: bool,
}

/// Why a history preview is unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryStatus {
    Available,
    Unavailable { reason: String },
}

/// Read-only view of one retained oplog version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPreview {
    pub seq: u64,
    pub version: Vec<u8>,
    pub owner: String,
    pub timestamp: i64,
    pub text: String,
    /// Segment marks as `(byte range, key)`, sorted by range.
    pub marks: Vec<(Range<usize>, String)>,
    /// Digest of the text plus marks, so a marks-only change is visible.
    pub content_digest: String,
}

struct HistoryChange {
    seq: u64,
    version: Vec<u8>,
    timestamp: i64,
    owner: String,
}

fn content_digest(text: &str, marks: &[(Range<usize>, String)]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(text.as_bytes());
    for (range, key) in marks {
        hasher.update(&(range.start as u64).to_le_bytes());
        hasher.update(&(range.end as u64).to_le_bytes());
        hasher.update(key.as_bytes());
        hasher.update(b"\0");
    }
    hasher.finalize().to_hex().to_string()
}

/// Which side of a Zed collaboration session owns the Loro bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeRole {
    /// The worktree owner. Only the host writes to Loro and the sidecar.
    Host,
    /// A remote session peer. Guests never run the bridge on remote buffers.
    Guest,
}

/// Where a buffer transaction came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferEditOrigin {
    /// An edit made in the host's own buffer.
    Local,
    /// An edit that reached the host as a Zed operation from this guest
    /// replica ID.
    GuestReplica(u16),
    /// The synthetic buffer edit produced by importing a Loro delta.
    LoroImport,
    /// An agent edit the user accepted through an approval strip.
    Agent,
}

impl BufferEditOrigin {
    pub fn commit_origin(self) -> String {
        match self {
            Self::Local => "host-local".to_owned(),
            Self::GuestReplica(replica_id) => format!("guest-replica-{replica_id}"),
            Self::LoroImport => "loro-import".to_owned(),
            Self::Agent => "agent".to_owned(),
        }
    }
}

/// One buffer transaction to apply to Loro, or one buffer edit produced from
/// Loro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferEdit {
    pub origin: BufferEditOrigin,
    pub delta: ByteDelta,
}

/// Result of one bridge operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferBridgeStep {
    /// The bridge is off or is running on a guest.
    Inactive,
    /// A Loro import echo was ignored on the buffer-to-Loro path.
    EchoIgnored,
    /// A self-emitted or no-op Loro delta was ignored.
    ImportIgnored,
    /// A buffer transaction was committed into Loro.
    Committed {
        origin: BufferEditOrigin,
        delta: ByteDelta,
        version: Vec<u8>,
    },
    /// One incoming Loro delta became one host buffer transaction.
    Imported {
        edit: BufferEdit,
        version: Vec<u8>,
    },
}

enum SidecarLocation {
    AppData {
        data_dir: PathBuf,
        document_path: PathBuf,
    },
    Vault {
        vault_root: PathBuf,
        relative_path: PathBuf,
    },
}

/// Host-only bridge between a live Zed buffer and Loro.
///
/// Echo suppression is two-way: buffer transactions tagged [`BufferEditOrigin::LoroImport`]
/// are ignored before touching Loro, and self-emitted deltas are ignored before
/// touching the buffer. Committing buffer transactions uses the editing
/// replica's ID as the Loro origin tag.
pub struct BufferBridge {
    role: BridgeRole,
    sidecar: Option<SidecarLocation>,
    doc: Option<MathDoc>,
    external_edit: Option<ByteDelta>,
    self_emitted: Vec<Vec<u8>>,
}

impl BufferBridge {
    /// Open the bridge for one document. Guests and `off` mode touch neither
    /// the sidecar nor the document.
    pub fn open(
        role: BridgeRole,
        sync_enabled: bool,
        data_dir: &Path,
        document_path: &Path,
        disk_text: &str,
    ) -> Result<Self, DocError> {
        if role != BridgeRole::Host || !sync_enabled {
            return Ok(Self {
                role,
                sidecar: None,
                doc: None,
                external_edit: None,
                self_emitted: Vec::new(),
            });
        }
        let session = open_sidecar_document(data_dir, document_path, disk_text)?;
        Ok(Self {
            role,
            sidecar: Some(SidecarLocation::AppData {
                data_dir: data_dir.to_path_buf(),
                document_path: document_path.to_path_buf(),
            }),
            doc: Some(session.doc),
            external_edit: session.external_edit,
            self_emitted: Vec::new(),
        })
    }

    /// Open the bridge with the Phase 2 vault sidecar under
    /// `<vault_root>/.suzuri/loro/`. Guests and `off` mode touch neither the
    /// sidecar nor the document.
    pub fn open_vault(
        role: BridgeRole,
        sync_enabled: bool,
        vault_root: &Path,
        relative_path: &Path,
        disk_text: &str,
    ) -> Result<Self, DocError> {
        if role != BridgeRole::Host || !sync_enabled {
            return Ok(Self {
                role,
                sidecar: None,
                doc: None,
                external_edit: None,
                self_emitted: Vec::new(),
            });
        }
        let session = open_vault_sidecar_document(vault_root, relative_path, disk_text)?;
        Ok(Self {
            role,
            sidecar: Some(SidecarLocation::Vault {
                vault_root: vault_root.to_path_buf(),
                relative_path: relative_path.to_path_buf(),
            }),
            doc: Some(session.doc),
            external_edit: session.external_edit,
            self_emitted: Vec::new(),
        })
    }

    pub fn role(&self) -> BridgeRole {
        self.role
    }

    pub fn is_active(&self) -> bool {
        self.doc.is_some()
    }

    pub fn text(&self) -> Option<&str> {
        self.doc.as_ref().map(MathDoc::text)
    }

    pub fn external_edit(&self) -> Option<&ByteDelta> {
        self.external_edit.as_ref()
    }

    fn save(&self) -> Result<(), DocError> {
        let Some(location) = &self.sidecar else {
            return Ok(());
        };
        let Some(doc) = &self.doc else {
            return Ok(());
        };
        match location {
            SidecarLocation::AppData {
                data_dir,
                document_path,
            } => {
                save_sidecar(data_dir, document_path, doc)?;
            }
            SidecarLocation::Vault {
                vault_root,
                relative_path,
            } => {
                save_vault_sidecar(vault_root, relative_path, doc)?;
            }
        }
        Ok(())
    }

    fn remember_export(&mut self, bytes: &[u8]) {
        const MAX_SELF_DELTAS: usize = 32;
        self.self_emitted.push(bytes.to_vec());
        if self.self_emitted.len() > MAX_SELF_DELTAS {
            self.self_emitted.remove(0);
        }
    }

    fn take_self_emitted(&mut self, delta: &[u8]) -> bool {
        match self
            .self_emitted
            .iter()
            .position(|candidate| candidate.as_slice() == delta)
        {
            Some(index) => {
                self.self_emitted.remove(index);
                true
            }
            None => false,
        }
    }

    /// Apply one buffer transaction to Loro on the host. The editing replica
    /// becomes the commit origin; a Loro import echo is ignored.
    pub fn apply_buffer_edit(&mut self, edit: BufferEdit) -> Result<BufferBridgeStep, DocError> {
        if !self.is_active() {
            return Ok(BufferBridgeStep::Inactive);
        }
        if edit.origin == BufferEditOrigin::LoroImport {
            return Ok(BufferBridgeStep::EchoIgnored);
        }
        let origin = edit.origin;
        let Some(doc) = self.doc.as_mut() else {
            return Ok(BufferBridgeStep::Inactive);
        };
        doc.replace(edit.delta.range.clone(), &edit.delta.inserted)?;
        doc.commit_with_origin(&origin.commit_origin());
        let version = doc.version_vector();
        self.save()?;
        Ok(BufferBridgeStep::Committed {
            origin,
            delta: edit.delta,
            version,
        })
    }

    /// Import one Loro delta on the host. A self-emitted or no-op delta is
    /// ignored; otherwise it returns exactly one buffer transaction.
    pub fn import_loro_delta(&mut self, delta: &[u8]) -> Result<BufferBridgeStep, DocError> {
        if !self.is_active() {
            return Ok(BufferBridgeStep::Inactive);
        }
        if self.take_self_emitted(delta) {
            return Ok(BufferBridgeStep::ImportIgnored);
        }
        let Some(doc) = self.doc.as_mut() else {
            return Ok(BufferBridgeStep::Inactive);
        };
        let before = doc.text().to_owned();
        doc.import_delta(delta)?;
        let after = doc.text().to_owned();
        let Some(diff) = diff_delta(&before, &after) else {
            return Ok(BufferBridgeStep::ImportIgnored);
        };
        let version = doc.version_vector();
        self.save()?;
        Ok(BufferBridgeStep::Imported {
            edit: BufferEdit {
                origin: BufferEditOrigin::LoroImport,
                delta: diff,
            },
            version,
        })
    }

    /// List the retained oplog commits of this document, oldest first.
    pub fn history(&self) -> Result<Vec<HistoryEntry>, DocError> {
        match self.doc.as_ref() {
            Some(doc) => doc.history(),
            None => Ok(Vec::new()),
        }
    }

    /// Read-only preview of one retained version.
    pub fn preview_version(&self, version: &[u8]) -> Result<HistoryPreview, HistoryStatus> {
        match self.doc.as_ref() {
            Some(doc) => doc.preview_version(version),
            None => Err(HistoryStatus::Unavailable {
                reason: "mathed sync is inactive".to_owned(),
            }),
        }
    }

    /// Restore the host document to `version` as a new forward commit and
    /// save the sidecar. Returns the one buffer replacement to apply.
    pub fn restore_version(&mut self, version: &[u8]) -> Result<Option<ByteDelta>, DocError> {
        if !self.is_active() {
            return Ok(None);
        }
        let Some(doc) = self.doc.as_mut() else {
            return Ok(None);
        };
        let delta = doc.restore_version(version)?;
        if delta.is_none() {
            return Ok(None);
        }
        self.save()?;
        Ok(delta)
    }

    /// Export operations since `version` and remember the bytes so an echo of
    /// this export is ignored.
    pub fn export_delta_since(
        &mut self,
        version: &[u8],
    ) -> Result<Option<Vec<u8>>, DocError> {
        let Some(doc) = self.doc.as_ref() else {
            return Ok(None);
        };
        let bytes = doc.export_delta_since(version)?;
        self.remember_export(&bytes);
        Ok(Some(bytes))
    }

    /// Export every operation and remember the bytes so an echo is ignored.
    pub fn export_delta(&mut self) -> Result<Option<Vec<u8>>, DocError> {
        let Some(doc) = self.doc.as_ref() else {
            return Ok(None);
        };
        let bytes = doc.export_delta()?;
        self.remember_export(&bytes);
        Ok(Some(bytes))
    }
}

/// `<data_dir>/mathed/loro/<blake3(path)>.loro`.
pub fn sidecar_path(data_dir: &Path, document_path: &Path) -> PathBuf {
    let hash = blake3::hash(document_path.as_os_str().as_encoded_bytes());
    data_dir
        .join("mathed")
        .join("loro")
        .join(format!("{}.loro", hash.to_hex()))
}

/// Phase 2 vault sidecar: `<vault_root>/.suzuri/loro/<blake3(relative_path)>.loro`.
/// The hash uses the vault-relative path so the sidecar stays valid when the
/// vault moves to another checkout.
pub fn vault_sidecar_path(vault_root: &Path, relative_path: &Path) -> PathBuf {
    let hash = blake3::hash(relative_path.as_os_str().as_encoded_bytes());
    vault_root
        .join(".suzuri")
        .join("loro")
        .join(format!("{}.loro", hash.to_hex()))
}

fn save_snapshot_at(path: &Path, doc: &MathDoc) -> Result<(), DocError> {
    let parent = path
        .parent()
        .ok_or_else(|| DocError::Io(format!("no parent directory for {}", path.display())))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| DocError::Io(format!("{}: {error}", parent.display())))?;
    let bytes = doc.snapshot()?;
    let temporary = path.with_extension("loro.tmp");
    std::fs::write(&temporary, bytes)
        .map_err(|error| DocError::Io(format!("{}: {error}", temporary.display())))?;
    std::fs::rename(&temporary, path)
        .map_err(|error| DocError::Io(format!("{}: {error}", path.display())))?;
    Ok(())
}

fn load_snapshot_at(path: &Path) -> Result<Option<MathDoc>, DocError> {
    let bytes = match std::fs::read(path) {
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

pub fn save_sidecar(
    data_dir: &Path,
    document_path: &Path,
    doc: &MathDoc,
) -> Result<PathBuf, DocError> {
    let path = sidecar_path(data_dir, document_path);
    save_snapshot_at(&path, doc)?;
    Ok(path)
}

pub fn load_sidecar(data_dir: &Path, document_path: &Path) -> Result<Option<MathDoc>, DocError> {
    load_snapshot_at(&sidecar_path(data_dir, document_path))
}

/// Find the vault root of `document_path` by walking its ancestors. A vault is
/// a directory that contains `.suzuri` or `.git`.
pub fn find_vault_root(document_path: &Path) -> Option<PathBuf> {
    let parent = document_path.parent()?;
    parent.ancestors().find_map(|ancestor| {
        let suzuri = ancestor.join(".suzuri").is_dir();
        let git = ancestor.join(".git").exists();
        (suzuri || git).then(|| ancestor.to_path_buf())
    })
}

pub fn save_vault_sidecar(
    vault_root: &Path,
    relative_path: &Path,
    doc: &MathDoc,
) -> Result<PathBuf, DocError> {
    let path = vault_sidecar_path(vault_root, relative_path);
    save_snapshot_at(&path, doc)?;
    Ok(path)
}

pub fn load_vault_sidecar(
    vault_root: &Path,
    relative_path: &Path,
) -> Result<Option<MathDoc>, DocError> {
    load_snapshot_at(&vault_sidecar_path(vault_root, relative_path))
}

/// Merge two Loro histories that share a common ancestor. Importing one
/// snapshot into the other keeps both histories and converges the text.
pub fn merge_histories(ours: &[u8], theirs: &[u8]) -> Result<MathDoc, DocError> {
    let mut merged = MathDoc::from_snapshot(ours)?;
    merged.import_delta(theirs)?;
    Ok(merged)
}

/// Three-way merge for the git merge driver. Both side edits are applied to
/// the same base snapshot so they become concurrent Loro operations and
/// combine without a conflict when they touch different bytes.
pub fn merge_three_way(base: &str, ours: &str, theirs: &str) -> Result<MathDoc, DocError> {
    let base_doc = MathDoc::with_text(base)?;
    let base_snapshot = base_doc.snapshot()?;
    let mut ours_doc = MathDoc::from_snapshot(&base_snapshot)?;
    ours_doc.sync_external_text(ours)?;
    let mut theirs_doc = MathDoc::from_snapshot(&base_snapshot)?;
    theirs_doc.sync_external_text(theirs)?;
    let mut merged = MathDoc::from_snapshot(&base_snapshot)?;
    merged.import_delta(&theirs_doc.export_delta()?)?;
    merged.import_delta(&ours_doc.export_delta()?)?;
    Ok(merged)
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

/// Open from the vault sidecar, or create one from `disk_text`, and save it
/// back under `<vault_root>/.suzuri/loro/`.
pub fn open_vault_sidecar_document(
    vault_root: &Path,
    relative_path: &Path,
    disk_text: &str,
) -> Result<SidecarSession, DocError> {
    let (doc, external_edit) = match load_vault_sidecar(vault_root, relative_path)? {
        Some(mut doc) => {
            let external_edit = doc.sync_external_text(disk_text)?;
            (doc, external_edit)
        }
        None => (MathDoc::with_text(disk_text)?, None),
    };
    save_vault_sidecar(vault_root, relative_path, &doc)?;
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
    fn terminal_segments_returns_prop_terminal_ranges_and_values() {
        let mut doc = MathDoc::with_text("intro\nA B\noutro").expect("doc");
        let start = doc.text().find("A B").expect("start");
        doc.mark_segment(start..start + 3, "prop:terminal", "cols=8;rows=2")
            .expect("mark terminal");
        doc.mark_segment(0..5, "prop:bold", "1").expect("mark bold");
        doc.commit();
        assert_eq!(
            doc.terminal_segments(),
            vec![(start..start + 3, "cols=8;rows=2".to_string())]
        );

        // `MathDoc` marks use `ExpandType::None`, so inserting at the mark's
        // start moves the range instead of growing it.
        doc.insert(start, "X").expect("insert");
        assert_eq!(
            doc.terminal_segments(),
            vec![(start + 1..start + 4, "cols=8;rows=2".to_string())]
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

    #[test]
    fn vault_sidecar_path_uses_vault_relative_path() {
        let root = Path::new("/vault");
        let relative = Path::new("notes/math.md");
        let path = vault_sidecar_path(root, relative);
        assert_eq!(path, vault_sidecar_path(root, relative));
        assert!(path.starts_with(root.join(".suzuri").join("loro")));
        assert_eq!(path.extension().and_then(|value| value.to_str()), Some("loro"));
        assert_ne!(
            path,
            vault_sidecar_path(root, Path::new("notes/other.md"))
        );
    }

    #[test]
    fn vault_sidecar_round_trip() {
        let dir = scratch_dir("vault");
        let relative = Path::new("notes/math.md");
        let doc = MathDoc::with_text("alpha").expect("doc");
        let path = save_vault_sidecar(&dir, relative, &doc).expect("save");
        assert!(path.is_file());
        let loaded = load_vault_sidecar(&dir, relative)
            .expect("load")
            .expect("sidecar exists");
        assert_eq!(loaded.text(), "alpha");
        assert!(
            load_vault_sidecar(&dir, Path::new("notes/missing.md"))
                .expect("missing")
                .is_none()
        );
        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }

    #[test]
    fn find_vault_root_walks_up_to_git_or_suzuri() {
        let dir = scratch_dir("find-vault");
        let root = dir.join("vault");
        let note = root.join("notes/math.md");
        std::fs::create_dir_all(note.parent().expect("notes dir")).expect("create notes");
        assert!(find_vault_root(&note).is_none());

        std::fs::create_dir_all(root.join(".git")).expect("create .git");
        assert_eq!(find_vault_root(&note), Some(root.clone()));

        std::fs::remove_dir_all(root.join(".git")).expect("remove .git");
        std::fs::create_dir_all(root.join(".suzuri")).expect("create .suzuri");
        assert_eq!(find_vault_root(&note), Some(root));
        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }

    #[test]
    fn vault_bridge_writes_under_vault() {
        let dir = scratch_dir("vault-bridge");
        let vault_root = dir.join("vault");
        std::fs::create_dir_all(vault_root.join(".suzuri")).expect("create .suzuri");
        let relative = Path::new("notes/math.md");
        let mut bridge = BufferBridge::open_vault(
            BridgeRole::Host,
            true,
            &vault_root,
            relative,
            "alpha",
        )
        .expect("open vault bridge");
        bridge
            .apply_buffer_edit(BufferEdit {
                origin: BufferEditOrigin::Local,
                delta: ByteDelta {
                    range: 5..5,
                    inserted: " beta".to_owned(),
                },
            })
            .expect("commit edit");
        let stored = load_vault_sidecar(&vault_root, relative)
            .expect("load vault sidecar")
            .expect("vault sidecar exists");
        assert_eq!(stored.text(), "alpha beta");
        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }

    #[test]
    fn three_way_merge_combines_disjoint_edits() {
        let merged = merge_three_way("alpha beta gamma", "ALPHA beta gamma", "alpha beta GAMMA")
            .expect("merge");
        assert_eq!(merged.text(), "ALPHA beta GAMMA");
    }

    #[test]
    fn merge_histories_keeps_both_branch_operations() {
        let base = MathDoc::with_text("one two three").expect("base");
        let base_snapshot = base.snapshot().expect("snapshot");
        let mut ours = MathDoc::from_snapshot(&base_snapshot).expect("ours");
        ours.replace(0..3, "ONE").expect("ours edit");
        ours.commit();
        let mut theirs = MathDoc::from_snapshot(&base_snapshot).expect("theirs");
        theirs.replace(8..13, "THREE").expect("theirs edit");
        theirs.commit();
        let merged = merge_histories(
            &ours.snapshot().expect("ours snapshot"),
            &theirs.snapshot().expect("theirs snapshot"),
        )
        .expect("merge");
        assert_eq!(merged.text(), "ONE two THREE");
    }
}

#[cfg(test)]
mod bridge_tests {
    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "suzuri_mathed_bridge_{name}_{}_{}",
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
    fn host_bridge_attributes_guest_replica_origin() {
        let dir = scratch_dir("origin");
        let data_dir = dir.join("data");
        let document = dir.join("note.md");
        let mut bridge = BufferBridge::open(BridgeRole::Host, true, &data_dir, &document, "base")
            .expect("open bridge");
        assert!(bridge.is_active());
        assert_eq!(bridge.role(), BridgeRole::Host);

        let origins = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured = Arc::clone(&origins);
        let _subscription = bridge
            .doc
            .as_ref()
            .expect("doc")
            .doc
            .subscribe_root(Arc::new(move |event| {
                captured
                    .lock()
                    .expect("origins lock")
                    .push(event.origin.to_string());
            }));

        let step = bridge
            .apply_buffer_edit(BufferEdit {
                origin: BufferEditOrigin::GuestReplica(7),
                delta: ByteDelta {
                    range: 4..4,
                    inserted: "!".to_owned(),
                },
            })
            .expect("apply guest edit");
        assert!(matches!(
            step,
            BufferBridgeStep::Committed {
                origin: BufferEditOrigin::GuestReplica(7),
                ..
            }
        ));
        assert_eq!(bridge.text(), Some("base!"));
        assert!(
            origins
                .lock()
                .expect("origins lock")
                .iter()
                .any(|origin| origin == "guest-replica-7"),
            "guest replica ID must be the Loro commit origin"
        );

        let stored = load_sidecar(&data_dir, &document)
            .expect("load sidecar")
            .expect("sidecar exists");
        assert_eq!(stored.text(), "base!");
        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }

    #[test]
    fn guest_bridge_never_writes_sidecar() {
        let dir = scratch_dir("guest");
        let data_dir = dir.join("data");
        let document = dir.join("note.md");
        let mut bridge =
            BufferBridge::open(BridgeRole::Guest, true, &data_dir, &document, "base")
                .expect("open guest bridge");
        assert!(!bridge.is_active());
        assert_eq!(bridge.role(), BridgeRole::Guest);
        assert!(!sidecar_path(&data_dir, &document).exists());

        let step = bridge
            .apply_buffer_edit(BufferEdit {
                origin: BufferEditOrigin::Local,
                delta: ByteDelta {
                    range: 4..4,
                    inserted: "!".to_owned(),
                },
            })
            .expect("guest edit");
        assert_eq!(step, BufferBridgeStep::Inactive);
        assert!(bridge.export_delta().expect("export").is_none());
        assert!(!sidecar_path(&data_dir, &document).exists());
        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }

    #[test]
    fn off_mode_writes_no_sidecar() {
        let dir = scratch_dir("off");
        let data_dir = dir.join("data");
        let document = dir.join("note.md");
        let mut bridge = BufferBridge::open(BridgeRole::Host, false, &data_dir, &document, "base")
            .expect("open disabled bridge");
        assert!(!bridge.is_active());
        let step = bridge
            .apply_buffer_edit(BufferEdit {
                origin: BufferEditOrigin::Local,
                delta: ByteDelta {
                    range: 4..4,
                    inserted: "!".to_owned(),
                },
            })
            .expect("disabled edit");
        assert_eq!(step, BufferBridgeStep::Inactive);
        assert!(!sidecar_path(&data_dir, &document).exists());
        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }

    #[test]
    fn loro_import_echo_is_ignored_on_buffer_to_loro_path() {
        let dir = scratch_dir("buffer_echo");
        let data_dir = dir.join("data");
        let document = dir.join("note.md");
        let mut bridge = BufferBridge::open(BridgeRole::Host, true, &data_dir, &document, "alpha")
            .expect("open bridge");
        let revision = bridge.doc.as_ref().expect("doc").revision();
        let step = bridge
            .apply_buffer_edit(BufferEdit {
                origin: BufferEditOrigin::LoroImport,
                delta: ByteDelta {
                    range: 5..5,
                    inserted: "!".to_owned(),
                },
            })
            .expect("echo edit");
        assert_eq!(step, BufferBridgeStep::EchoIgnored);
        let doc = bridge.doc.as_ref().expect("doc");
        assert_eq!(doc.text(), "alpha");
        assert_eq!(doc.revision(), revision);
        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }

    #[test]
    fn incoming_delta_is_one_buffer_edit_and_self_delta_is_ignored() {
        let dir = scratch_dir("import");
        let data_dir = dir.join("data");
        let document = dir.join("note.md");
        let mut bridge = BufferBridge::open(BridgeRole::Host, true, &data_dir, &document, "shared")
            .expect("open bridge");
        let seed = bridge
            .export_delta()
            .expect("export seed")
            .expect("active export");
        let mut remote = MathDoc::new();
        remote.import_delta(&seed).expect("remote seed");
        remote.insert(6, " + remote").expect("remote edit");
        let remote_delta = remote.export_delta().expect("remote export");

        let step = bridge
            .import_loro_delta(&remote_delta)
            .expect("import remote delta");
        let (edit, _version) = match step {
            BufferBridgeStep::Imported { edit, version } => (edit, version),
            other => panic!("expected one buffer edit, got {other:?}"),
        };
        assert_eq!(edit.origin, BufferEditOrigin::LoroImport);
        assert_eq!(edit.delta.range, 6..6);
        assert_eq!(edit.delta.inserted, " + remote");
        assert_eq!(bridge.text(), Some("shared + remote"));
        let stored = load_sidecar(&data_dir, &document)
            .expect("load sidecar")
            .expect("sidecar exists");
        assert_eq!(stored.text(), "shared + remote");

        let echoed = bridge.import_loro_delta(&remote_delta).expect("re-import");
        assert_eq!(echoed, BufferBridgeStep::ImportIgnored);

        let applied = bridge
            .apply_buffer_edit(edit)
            .expect("apply imported edit as echo");
        assert_eq!(applied, BufferBridgeStep::EchoIgnored);
        assert_eq!(bridge.text(), Some("shared + remote"));

        let self_delta = bridge
            .export_delta()
            .expect("export self")
            .expect("active export");
        let self_import = bridge
            .import_loro_delta(&self_delta)
            .expect("import self delta");
        assert_eq!(self_import, BufferBridgeStep::ImportIgnored);
        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }

    #[test]
    fn bridge_history_restores_sidecar_and_returns_one_edit() {
        let dir = scratch_dir("history");
        let data_dir = dir.join("data");
        let document = dir.join("note.md");
        let mut bridge = BufferBridge::open(BridgeRole::Host, true, &data_dir, &document, "base")
            .expect("open bridge");
        bridge
            .apply_buffer_edit(BufferEdit {
                origin: BufferEditOrigin::Local,
                delta: ByteDelta {
                    range: 4..4,
                    inserted: "!".to_owned(),
                },
            })
            .expect("commit edit");
        let history = bridge.history().expect("history");
        assert_eq!(history.len(), 2);
        let first = history[0].version.clone();

        let preview = bridge.preview_version(&first).expect("preview first");
        assert_eq!(preview.text, "base");
        assert_eq!(bridge.text(), Some("base!"));

        let restored = bridge
            .restore_version(&first)
            .expect("restore")
            .expect("restore delta");
        assert_eq!(restored.range, 4..5);
        assert_eq!(restored.inserted, "");
        assert_eq!(bridge.text(), Some("base"));
        let stored = load_sidecar(&data_dir, &document)
            .expect("load sidecar")
            .expect("sidecar exists");
        assert_eq!(stored.text(), "base");
        let history = bridge.history().expect("history after restore");
        let last = history.last().expect("latest commit");
        assert_eq!(last.owner, "history-restore");
        assert!(last.is_current);

        let mut inactive =
            BufferBridge::open(BridgeRole::Host, false, &data_dir, &document, "base")
                .expect("open disabled bridge");
        assert!(inactive.history().expect("inactive history").is_empty());
        assert!(matches!(
            inactive.preview_version(&first),
            Err(HistoryStatus::Unavailable { .. })
        ));
        assert!(inactive.restore_version(&first).expect("inactive restore").is_none());
        std::fs::remove_dir_all(&dir).expect("clean scratch");
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    #[test]
    fn history_lists_commits_and_preview_is_read_only() {
        let mut doc = MathDoc::with_text("one").expect("doc");
        doc.insert(3, " two").expect("insert");
        doc.commit_with_origin("host-local");
        doc.insert(7, " three").expect("insert");
        doc.commit_with_origin("guest-replica-7");

        let history = doc.history().expect("history");
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].seq, 1);
        assert_eq!(history[0].owner, "local");
        assert_eq!(history[1].owner, "host-local");
        assert_eq!(history[2].owner, "guest-replica-7");
        assert!(history[2].is_current);
        assert!(!history[0].is_current);

        let preview = doc
            .preview_version(&history[0].version)
            .expect("preview oldest");
        assert_eq!(preview.seq, 1);
        assert_eq!(preview.text, "one");
        assert_eq!(doc.text(), "one two three", "preview must not touch the live doc");
        assert_eq!(
            preview.version.as_slice(),
            history[0].version.as_slice()
        );

        assert!(matches!(
            doc.preview_version(b"not a version vector"),
            Err(HistoryStatus::Unavailable { .. })
        ));
        let other = MathDoc::with_text("other").expect("other");
        let other_history = other.history().expect("other history");
        assert!(matches!(
            doc.preview_version(&other_history[0].version),
            Err(HistoryStatus::Unavailable { .. })
        ));
    }

    #[test]
    fn restore_version_is_a_forward_commit_and_keeps_history() {
        let mut doc = MathDoc::with_text("a").expect("doc");
        doc.insert(1, " b").expect("insert");
        doc.commit_with_origin("host-local");
        let target = doc.history().expect("history")[1].version.clone();
        doc.insert(3, " c").expect("insert");
        doc.commit_with_origin("host-local");
        assert_eq!(doc.text(), "a b c");

        let delta = doc
            .restore_version(&target)
            .expect("restore")
            .expect("delta");
        assert_eq!(delta.range, 3..5);
        assert_eq!(delta.inserted, "");
        assert_eq!(doc.text(), "a b");

        let history = doc.history().expect("history after restore");
        assert_eq!(history.len(), 4);
        assert_eq!(history.last().expect("last").owner, "history-restore");
        assert!(history.last().expect("last").is_current);
        let after_restore_text = doc
            .preview_version(&history[2].version)
            .expect("old newer version stays previewable");
        assert_eq!(after_restore_text.text, "a b c");

        let current = doc.version_vector();
        assert!(doc.restore_version(&current).expect("no-op restore").is_none());
        assert_eq!(doc.text(), "a b");
        assert_eq!(doc.history().expect("history after no-op").len(), 4);
    }

    #[test]
    fn marks_only_change_is_visible_in_preview_digest() {
        let mut doc = MathDoc::with_text("hello").expect("doc");
        let before = doc.history().expect("history")[0].version.clone();
        let before_digest = doc
            .preview_version(&before)
            .expect("preview before")
            .content_digest;

        doc.mark_segment(0..5, "prop:bold", "v").expect("mark");
        doc.commit_with_origin("host-local");
        let after = doc.history().expect("history")[1].version.clone();
        let preview = doc.preview_version(&after).expect("preview after");
        assert_eq!(preview.text, "hello");
        assert_eq!(preview.marks, vec![(0..5, "prop:bold".to_owned())]);
        assert_ne!(preview.content_digest, before_digest);
    }

    #[test]
    fn history_window_keeps_newest_commits_and_hides_older() {
        let mut doc = MathDoc::with_text("0").expect("doc");
        let oldest = doc.history().expect("history")[0].version.clone();
        for index in 1..=HISTORY_LIMIT {
            doc.insert(doc.len(), &index.to_string()).expect("insert");
            doc.commit();
        }
        let history = doc.history().expect("history");
        assert_eq!(history.len(), HISTORY_LIMIT);
        assert_eq!(history[0].seq, 2);
        assert!(history.last().expect("last").is_current);
        assert!(matches!(
            doc.preview_version(&oldest),
            Err(HistoryStatus::Unavailable { .. })
        ));
    }
}

#[cfg(test)]
mod emthin_wire_tests {
    use super::*;

    const TAG_DELTA: u8 = 2;
    const TAG_PRESENCE: u8 = 4;

    fn encode_frame(tag: u8, body: &[u8]) -> Vec<u8> {
        let length = body.len() + 1;
        let mut frame = Vec::with_capacity(4 + length);
        frame.extend_from_slice(&(length as u32).to_be_bytes());
        frame.push(tag);
        frame.extend_from_slice(body);
        frame
    }

    fn decode_frame(frame: &[u8]) -> (u8, &[u8]) {
        assert!(frame.len() >= 5, "frame too short");
        let length = u32::from_be_bytes(frame[..4].try_into().expect("length bytes")) as usize;
        assert_eq!(length + 4, frame.len(), "frame length must match body");
        (frame[4], &frame[5..])
    }

    #[test]
    fn emthin_collab_delta_frame_carries_this_delta() {
        let mut source = MathDoc::with_text("shared").expect("source");
        let base = source.version_vector();
        let mut peer = MathDoc::new();
        peer.import_delta(&source.export_delta().expect("seed"))
            .expect("seed import");
        source.insert(6, " + delta").expect("source edit");
        let delta = source
            .export_delta_since(&base)
            .expect("delta since base");

        let mut body = Vec::with_capacity(8 + delta.len());
        body.extend_from_slice(&1u64.to_be_bytes());
        body.extend_from_slice(&delta);
        let frame = encode_frame(TAG_DELTA, &body);
        let (tag, decoded_body) = decode_frame(&frame);
        assert_eq!(tag, TAG_DELTA);
        assert!(decoded_body.len() >= 8);
        let seq = u64::from_be_bytes(decoded_body[..8].try_into().expect("seq bytes"));
        assert_eq!(seq, 1);
        peer.import_delta(&decoded_body[8..])
            .expect("emthin delta import");
        assert_eq!(peer.text(), source.text());
    }

    #[test]
    fn emthin_collab_presence_frame_carries_this_presence_blob() {
        let alice = PresenceStore::new("peer-a", "Alice", 60_000);
        alice.set_cursor(Some(9));
        let blob = alice.encode();
        let frame = encode_frame(TAG_PRESENCE, &blob);
        let (tag, decoded_body) = decode_frame(&frame);
        assert_eq!(tag, TAG_PRESENCE);
        assert_eq!(decoded_body, blob.as_slice());

        let bob = PresenceStore::new("peer-b", "Bob", 60_000);
        bob.apply(decoded_body).expect("presence apply");
        let peers = bob.peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].peer, "peer-a");
        assert_eq!(peers[0].name, "Alice");
        assert_eq!(peers[0].cursor, Some(9));
    }
}
