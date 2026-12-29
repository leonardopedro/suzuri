//! Host-only bridge between a live markdown buffer and its Loro sidecar.
//!
//! The bridge follows `mathed.loro_sync`. Only the host of a document writes
//! the sidecar; remote buffers on a guest stay inactive. Buffer transactions
//! are committed with the editing replica as their Loro origin tag.

use std::path::PathBuf;

use editor::{Addon, Editor};
use gpui::{App, Context, Subscription};
use language::{Buffer, BufferEditSource, BufferEvent, LanguageName};
use mathed_code_tree::{
    BridgeRole, BufferBridge, BufferBridgeStep, BufferEdit, BufferEditOrigin, ByteDelta, DocError,
    HistoryEntry, HistoryPreview, HistoryStatus, diff_delta, find_vault_root,
};
use settings::{LoroSyncMode, MathedSettings, Settings as _, SettingsStore};

const MARKDOWN: &str = "Markdown";

pub struct MathedBridgeAddon {
    bridge: Option<BufferBridge>,
    role: BridgeRole,
    document_path: Option<PathBuf>,
    last_text: Option<String>,
    last_remote_replica: Option<u16>,
    importing_loro: bool,
    data_dir_override: Option<PathBuf>,
    vault_root_reported: Option<PathBuf>,
    observed_buffer: Option<gpui::EntityId>,
    buffer_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl Addon for MathedBridgeAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn to_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

pub(crate) fn register(editor: &mut Editor, cx: &mut Context<Editor>) {
    let multi_buffer = editor.buffer().clone();
    let mut addon = MathedBridgeAddon {
        bridge: None,
        role: BridgeRole::Guest,
        document_path: None,
        last_text: None,
        last_remote_replica: None,
        importing_loro: false,
        data_dir_override: None,
        vault_root_reported: None,
        observed_buffer: None,
        buffer_subscription: None,
        _subscriptions: Vec::new(),
    };
    let multi_buffer_subscription = cx.subscribe(
        &multi_buffer,
        |editor, _multi_buffer, event: &multi_buffer::Event, cx| {
            if matches!(
                event,
                multi_buffer::Event::BufferRangesUpdated { .. }
                    | multi_buffer::Event::BuffersRemoved { .. }
            ) {
                sync_active_buffer(editor, false, cx);
            }
        },
    );
    addon._subscriptions.push(multi_buffer_subscription);
    let settings_subscription = cx.observe_global::<SettingsStore>(|editor, cx| {
        sync_active_buffer(editor, true, cx);
    });
    addon._subscriptions.push(settings_subscription);
    editor.register_addon(addon);
    sync_active_buffer(editor, false, cx);
}

fn sync_active_buffer(editor: &mut Editor, settings_changed: bool, cx: &mut Context<Editor>) {
    let active_buffer = editor.buffer().read(cx).as_singleton();
    let active_buffer_id = active_buffer.as_ref().map(|buffer| buffer.entity_id());
    let switched = {
        let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() else {
            return;
        };
        let switched = addon.observed_buffer != active_buffer_id;
        if switched {
            addon.buffer_subscription = None;
            addon.close();
            addon.observed_buffer = active_buffer_id;
            addon.document_path = None;
            addon.role = BridgeRole::Guest;
        }
        let Some(buffer) = active_buffer.as_ref() else {
            return;
        };
        if switched {
            let local_path = buffer
                .read(cx)
                .file()
                .and_then(|file| file.as_local())
                .map(|local| language::LocalFile::abs_path(local, cx));
            addon.role = if local_path.is_some() {
                BridgeRole::Host
            } else {
                BridgeRole::Guest
            };
            addon.document_path = local_path;
        }
        if !is_markdown(buffer, cx) {
            addon.close();
        } else if switched || settings_changed {
            let text = buffer.read(cx).text();
            addon.observe_text(&text, None, cx);
        }
        switched
    };
    if switched && let Some(buffer) = active_buffer {
        let subscription = cx.subscribe(&buffer, |editor, buffer, event, cx| {
            on_buffer_event(editor, &buffer, event, cx);
        });
        if let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() {
            addon.buffer_subscription = Some(subscription);
        }
    }
}

fn is_markdown(buffer: &gpui::Entity<Buffer>, cx: &App) -> bool {
    buffer
        .read(cx)
        .language()
        .is_some_and(|language| language.name() == LanguageName::new(MARKDOWN))
}

fn on_buffer_event(
    editor: &mut Editor,
    buffer: &gpui::Entity<Buffer>,
    event: &BufferEvent,
    cx: &mut Context<Editor>,
) {
    let active_buffer_id = editor
        .buffer()
        .read(cx)
        .as_singleton()
        .map(|active| active.entity_id());
    if active_buffer_id != Some(buffer.entity_id()) {
        return;
    }
    match event {
        BufferEvent::Operation {
            operation: language::Operation::Buffer(operation),
            is_local: false,
        } => {
            let replica_id = match operation {
                text::Operation::Edit(edit) => Some(edit.timestamp.replica_id.as_u16()),
                text::Operation::Undo(undo) => Some(undo.timestamp.replica_id.as_u16()),
            };
            if let Some(replica_id) = replica_id
                && let Some(addon) = editor.addon_mut::<MathedBridgeAddon>()
            {
                addon.last_remote_replica = Some(replica_id);
            }
        }
        BufferEvent::Edited { source } => {
            if !is_markdown(buffer, cx) {
                if let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() {
                    addon.close();
                }
                return;
            }
            let text = buffer.read(cx).text();
            let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() else {
                return;
            };
            let origin = if std::mem::take(&mut addon.importing_loro) {
                Some(BufferEditOrigin::LoroImport)
            } else {
                match source {
                    BufferEditSource::Remote => {
                        let replica = addon.last_remote_replica.take();
                        if replica.is_none() {
                            log::error!("remote buffer edit has no replica ID for mathed sync");
                        }
                        replica.map(BufferEditOrigin::GuestReplica)
                    }
                    BufferEditSource::User => Some(BufferEditOrigin::Local),
                    BufferEditSource::Agent => Some(BufferEditOrigin::Agent),
                }
            };
            addon.observe_text(&text, origin, cx);
        }
        BufferEvent::LanguageChanged(_) => {
            if !is_markdown(buffer, cx) {
                if let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() {
                    addon.close();
                }
                return;
            }
            let text = buffer.read(cx).text();
            if let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() {
                addon.observe_text(&text, None, cx);
            }
        }
        BufferEvent::FileHandleChanged => {
            let local_path = buffer
                .read(cx)
                .file()
                .and_then(|file| file.as_local())
                .map(|local| language::LocalFile::abs_path(local, cx));
            let markdown = is_markdown(buffer, cx);
            let text = if markdown {
                Some(buffer.read(cx).text())
            } else {
                None
            };
            if let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() {
                addon.rebind(local_path, markdown, text.as_deref(), cx);
            }
        }
        _ => {}
    }
}

impl MathedBridgeAddon {
    fn close(&mut self) {
        self.bridge = None;
        self.last_text = None;
        self.last_remote_replica = None;
        self.importing_loro = false;
        self.vault_root_reported = None;
    }

    fn rebind(
        &mut self,
        document_path: Option<PathBuf>,
        markdown: bool,
        text: Option<&str>,
        cx: &App,
    ) {
        let role = if document_path.is_some() {
            BridgeRole::Host
        } else {
            BridgeRole::Guest
        };
        if self.document_path == document_path && self.role == role {
            return;
        }
        self.close();
        self.document_path = document_path;
        self.role = role;
        if markdown && let Some(text) = text {
            self.observe_text(text, None, cx);
        }
    }

    fn observe_text(&mut self, text: &str, origin: Option<BufferEditOrigin>, cx: &App) {
        let sync_mode = MathedSettings::get_global(cx).loro_sync;
        if sync_mode == LoroSyncMode::Off {
            self.bridge = None;
            self.last_text = Some(text.to_owned());
            return;
        }
        let Some(document_path) = self.document_path.clone() else {
            self.last_text = Some(text.to_owned());
            return;
        };
        if self.role != BridgeRole::Host {
            self.last_text = Some(text.to_owned());
            return;
        }
        if self.bridge.is_none() {
            let opened = match sync_mode {
                LoroSyncMode::Off => Ok(None),
                LoroSyncMode::On => {
                    let data_dir = self
                        .data_dir_override
                        .clone()
                        .unwrap_or_else(|| paths::data_dir().clone());
                    BufferBridge::open(BridgeRole::Host, true, &data_dir, &document_path, text)
                        .map(Some)
                }
                LoroSyncMode::Vault => match find_vault_root(&document_path) {
                    Some(vault_root) => match document_path.strip_prefix(&vault_root) {
                        Ok(relative_path) => BufferBridge::open_vault(
                            BridgeRole::Host,
                            true,
                            &vault_root,
                            relative_path,
                            text,
                        )
                        .map(Some),
                        Err(error) => {
                            log::error!(
                                "cannot make {} relative to vault {}: {error}",
                                document_path.display(),
                                vault_root.display()
                            );
                            Ok(None)
                        }
                    },
                    None => {
                        if self.vault_root_reported.as_ref() != Some(&document_path) {
                            log::error!(
                                "mathed.loro_sync = vault needs a .git or .suzuri directory above {}",
                                document_path.display()
                            );
                            self.vault_root_reported = Some(document_path.clone());
                        }
                        Ok(None)
                    }
                },
            };
            match opened {
                Ok(bridge) => self.bridge = bridge,
                Err(error) => {
                    log::error!(
                        "failed to open mathed sidecar for {}: {error}",
                        document_path.display()
                    );
                }
            }
            self.last_text = Some(text.to_owned());
            return;
        }
        let Some(before) = self.last_text.as_deref() else {
            self.last_text = Some(text.to_owned());
            return;
        };
        if before != text {
            if let Some(delta) = diff_delta(before, text)
                && let Some(origin) = origin
                && let Some(bridge) = self.bridge.as_mut()
            {
                if let Err(error) = bridge.apply_buffer_edit(BufferEdit { origin, delta }) {
                    log::error!(
                        "failed to commit mathed sidecar edit for {}: {error}",
                        document_path.display()
                    );
                }
            }
            self.last_text = Some(text.to_owned());
        }
    }
}

/// Accept a marker-scoped agent edit as one buffer transaction. The edit is
/// tagged with [`BufferEditSource::Agent`] so the live Loro bridge records one
/// commit with `agent` origin, and the edit can be undone in one step.
pub(crate) fn accept_agent_edit(
    buffer: &gpui::Entity<Buffer>,
    edit: &crate::composer_approval::PendingAgentEdit,
    cx: &mut App,
) -> anyhow::Result<()> {
    let current = buffer.read_with(cx, |buffer, _| buffer.text());
    if current != edit.original_text() {
        anyhow::bail!("agent proposal is stale; buffer text changed after it was created");
    }
    let applied = buffer.update(cx, |buffer, cx| {
        buffer.start_transaction();
        let applied = buffer.edit([(edit.range(), edit.replacement().to_owned())], None, cx);
        buffer.end_transaction_with_source(BufferEditSource::Agent, cx);
        applied.is_some()
    });
    if !applied {
        anyhow::bail!("buffer rejected the agent edit");
    }
    Ok(())
}

/// Import one Loro delta into the host bridge and apply its text change to the
/// editor buffer as one transaction. The buffer edit is tagged as a Loro
/// import so the bridge ignores its echo on the buffer-to-Loro path.
// Entry point for an incoming Loro transport; the live tests exercise it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn import_loro_delta(
    editor: &gpui::Entity<Editor>,
    delta: &[u8],
    cx: &mut App,
) -> Result<BufferBridgeStep, DocError> {
    let mut result = Ok(BufferBridgeStep::Inactive);
    let mut import_edit = None;
    let buffer = editor.update(cx, |editor, cx| {
        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
            return None;
        };
        if !is_markdown(&buffer, cx) {
            return Some(buffer);
        }
        let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() else {
            return Some(buffer);
        };
        let Some(bridge) = addon.bridge.as_mut() else {
            return Some(buffer);
        };
        let current_text = buffer.read(cx).text();
        if bridge.text() != Some(current_text.as_str()) {
            log::error!("mathed sidecar text is out of sync with the editor buffer");
            return Some(buffer);
        }
        match bridge.import_loro_delta(delta) {
            Ok(step) => {
                if let BufferBridgeStep::Imported { edit, .. } = &step {
                    import_edit = Some(edit.delta.clone());
                    addon.importing_loro = true;
                }
                result = Ok(step);
            }
            Err(error) => result = Err(error),
        }
        Some(buffer)
    });
    let Some(buffer) = buffer else {
        return result;
    };
    if let Some(delta) = import_edit {
        let edit = (delta.range, delta.inserted);
        let applied = buffer.update(cx, |buffer, cx| buffer.edit([edit], None, cx));
        if applied.is_none() {
            editor.update(cx, |editor, _| {
                if let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() {
                    addon.importing_loro = false;
                }
            });
        }
    }
    result
}

/// List retained history versions for the editor's active host bridge.
pub(crate) fn history_entries(
    editor: &gpui::Entity<Editor>,
    cx: &mut App,
) -> Result<Vec<HistoryEntry>, DocError> {
    let mut result = Ok(Vec::new());
    editor.update(cx, |editor, cx| {
        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
            return;
        };
        if !is_markdown(&buffer, cx) {
            return;
        }
        let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() else {
            return;
        };
        let Some(bridge) = addon.bridge.as_ref() else {
            return;
        };
        result = bridge.history();
    });
    result
}

/// Read-only preview of one retained version for the editor's host bridge.
pub(crate) fn preview_version(
    editor: &gpui::Entity<Editor>,
    version: &[u8],
    cx: &mut App,
) -> Result<HistoryPreview, HistoryStatus> {
    let mut result = Err(HistoryStatus::Unavailable {
        reason: "mathed sync is inactive".to_owned(),
    });
    editor.update(cx, |editor, cx| {
        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
            return;
        };
        if !is_markdown(&buffer, cx) {
            return;
        }
        let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() else {
            return;
        };
        let Some(bridge) = addon.bridge.as_ref() else {
            return;
        };
        result = bridge.preview_version(version);
    });
    result
}

/// Restore one retained version into the host bridge and apply its text change
/// to the editor buffer as one transaction. The buffer edit is tagged like a
/// Loro import so the bridge does not commit it a second time.
pub(crate) fn restore_version(
    editor: &gpui::Entity<Editor>,
    version: &[u8],
    cx: &mut App,
) -> Result<Option<ByteDelta>, DocError> {
    let mut result = Ok(None);
    let mut restore_delta = None;
    let buffer = editor.update(cx, |editor, cx| {
        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
            return None;
        };
        if !is_markdown(&buffer, cx) {
            return Some(buffer);
        }
        let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() else {
            return Some(buffer);
        };
        let Some(bridge) = addon.bridge.as_mut() else {
            return Some(buffer);
        };
        let current_text = buffer.read(cx).text();
        if bridge.text() != Some(current_text.as_str()) {
            log::error!("mathed sidecar text is out of sync with the editor buffer");
            return Some(buffer);
        }
        match bridge.restore_version(version) {
            Ok(delta) => {
                if let Some(delta) = &delta {
                    restore_delta = Some(delta.clone());
                    addon.importing_loro = true;
                }
                result = Ok(delta);
            }
            Err(error) => result = Err(error),
        }
        Some(buffer)
    });
    let Some(buffer) = buffer else {
        return result;
    };
    if let Some(delta) = restore_delta {
        let edit = (delta.range, delta.inserted);
        let applied = buffer.update(cx, |buffer, cx| buffer.edit([edit], None, cx));
        if applied.is_none() {
            editor.update(cx, |editor, _| {
                if let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() {
                    addon.importing_loro = false;
                }
            });
        }
    }
    result
}

#[cfg(test)]
pub(crate) fn set_data_dir_override(editor: &mut Editor, data_dir: PathBuf) {
    if let Some(addon) = editor.addon_mut::<MathedBridgeAddon>() {
        addon.data_dir_override = Some(data_dir);
    }
}
