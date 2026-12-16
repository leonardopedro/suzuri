//! Math semantics (go-to-definition, highlights, rename) and dangling-id
//! diagnostics for markdown notes, composed with citation and stock semantics.

use std::{ops::Range, rc::Rc};

use citations::{
    CitationSemanticsProvider, build_cross_ref_index, citation_keys_in, is_cross_ref_key,
};
use editor::{Editor, GotoDefinitionKind, RenameTarget, SemanticsProvider};
use gpui::{App, Context, Entity, Task};
use language::{
    Anchor, Buffer, Diagnostic, DiagnosticEntry, DiagnosticMessage, DiagnosticSet,
    DiagnosticSeverity, LanguageServerId, Location, ToOffset as _,
};
use lsp::DocumentHighlightKind;
use mathed_code_tree::{ReplaceOp, SemanticIndex};
use project::{DocumentHighlight, LocationLink, ProjectTransaction};

use crate::mathed_completion::buffer_is_markdown;

/// Serves go-to-definition, document highlights, and checked rename for
/// identifiers inside math and definition forms; everything else delegates.
pub struct MathedSemanticsProvider {
    inner: Rc<dyn SemanticsProvider>,
}

impl MathedSemanticsProvider {
    pub fn new(inner: Rc<dyn SemanticsProvider>) -> Self {
        Self { inner }
    }

    fn math_definitions(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &App,
    ) -> Option<Vec<LocationLink>> {
        let buffer_ref = buffer.read(cx);
        if !buffer_is_markdown(buffer_ref) {
            return None;
        }
        let offset = position.to_offset(buffer_ref);
        let text = buffer_ref.text();
        let index = SemanticIndex::build_index(&text);
        let definition = index.symbol_at(offset)?;
        let range = index.definition_location(definition)?;
        Some(vec![LocationLink {
            origin: None,
            target: Location {
                buffer: buffer.clone(),
                range: buffer_ref.anchor_before(range.start)
                    ..buffer_ref.anchor_after(range.end),
            },
        }])
    }

    fn math_highlights(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &App,
    ) -> Option<Vec<DocumentHighlight>> {
        let buffer_ref = buffer.read(cx);
        if !buffer_is_markdown(buffer_ref) {
            return None;
        }
        let offset = position.to_offset(buffer_ref);
        let text = buffer_ref.text();
        let index = SemanticIndex::build_index(&text);
        let definition = index.symbol_at(offset)?;
        let ranges = index.occurrence_ranges(definition);
        Some(
            ranges
                .into_iter()
                .enumerate()
                .map(|(index, range)| DocumentHighlight {
                    range: buffer_ref.anchor_before(range.start)
                        ..buffer_ref.anchor_after(range.end),
                    kind: if index == 0 {
                        DocumentHighlightKind::WRITE
                    } else {
                        DocumentHighlightKind::READ
                    },
                })
                .collect(),
        )
    }

    fn rename_target(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &App,
    ) -> Option<RenameTarget> {
        let buffer_ref = buffer.read(cx);
        if !buffer_is_markdown(buffer_ref) {
            return None;
        }
        let offset = position.to_offset(buffer_ref);
        let text = buffer_ref.text();
        let index = SemanticIndex::build_index(&text);
        let definition = index.symbol_at(offset)?;
        let range = index.definition_location(definition)?;
        Some(RenameTarget::new(
            buffer_ref.anchor_before(range.start)..buffer_ref.anchor_after(range.end),
            None,
        ))
    }

    fn math_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        new_name: String,
        cx: &mut App,
    ) -> Option<ProjectTransaction> {
        let ops = {
            let buffer_ref = buffer.read(cx);
            if !buffer_is_markdown(buffer_ref) {
                return None;
            }
            let offset = position.to_offset(buffer_ref);
            let text = buffer_ref.text();
            let index = SemanticIndex::build_index(&text);
            let definition = index.symbol_at(offset)?;
            match index.plan_rename(definition, &new_name) {
                Ok(ops) => ops,
                // A refused rename makes zero edits.
                Err(_) => return Some(ProjectTransaction::default()),
            }
        };
        apply_rename(buffer, &ops, cx)
    }
}

fn apply_rename(
    buffer: &Entity<Buffer>,
    ops: &[ReplaceOp],
    cx: &mut App,
) -> Option<ProjectTransaction> {
    let transaction = buffer.update(cx, |buffer, cx| {
        buffer.finalize_last_transaction();
        if buffer.start_transaction().is_none() {
            return None;
        }
        buffer.edit(
            ops.iter()
                .map(|op| (op.range.clone(), op.with.clone()))
                .collect::<Vec<_>>(),
            None,
            cx,
        );
        let transaction_id = buffer.end_transaction(cx)?;
        let transaction = buffer.get_transaction(transaction_id).cloned()?;
        buffer.finalize_last_transaction();
        Some(transaction)
    })?;
    let mut project_transaction = ProjectTransaction::default();
    project_transaction.0.insert(buffer.clone(), transaction);
    Some(project_transaction)
}

impl SemanticsProvider for MathedSemanticsProvider {
    fn hover(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<project::Hover>>>> {
        self.inner.hover(buffer, position, cx)
    }

    fn inline_values(
        &self,
        buffer_handle: Entity<Buffer>,
        range: Range<Anchor>,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Vec<project::InlayHint>>>> {
        self.inner.inline_values(buffer_handle, range, cx)
    }

    fn applicable_inlay_chunks(
        &self,
        buffer: &Entity<Buffer>,
        ranges: &[Range<Anchor>],
        cx: &mut App,
    ) -> Vec<Range<language::BufferRow>> {
        self.inner.applicable_inlay_chunks(buffer, ranges, cx)
    }

    fn invalidate_inlay_hints(&self, for_buffers: &collections::HashSet<language::BufferId>, cx: &mut App) {
        self.inner.invalidate_inlay_hints(for_buffers, cx)
    }

    fn inlay_hints(
        &self,
        invalidate: project::InvalidationStrategy,
        buffer: Entity<Buffer>,
        ranges: Vec<Range<Anchor>>,
        known_chunks: Option<(
            clock::Global,
            collections::HashSet<Range<language::BufferRow>>,
        )>,
        cx: &mut App,
    ) -> Option<
        collections::HashMap<
            Range<language::BufferRow>,
            Task<anyhow::Result<project::lsp_store::CacheInlayHints>>,
        >,
    > {
        self.inner
            .inlay_hints(invalidate, buffer, ranges, known_chunks, cx)
    }

    fn semantic_tokens(
        &self,
        buffer: Entity<Buffer>,
        cx: &mut App,
    ) -> Option<
        futures::future::Shared<
            Task<
                Result<
                    project::lsp_store::BufferSemanticTokens,
                    std::sync::Arc<anyhow::Error>,
                >,
            >,
        >,
    > {
        self.inner.semantic_tokens(buffer, cx)
    }

    fn supports_inlay_hints(&self, buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        self.inner.supports_inlay_hints(buffer, cx)
    }

    fn supports_semantic_tokens(&self, buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        self.inner.supports_semantic_tokens(buffer, cx)
    }

    fn document_highlights(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Vec<DocumentHighlight>>>> {
        if let Some(highlights) = self.math_highlights(buffer, position, cx) {
            return Some(Task::ready(Ok(highlights)));
        }
        self.inner.document_highlights(buffer, position, cx)
    }

    fn definitions(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        kind: GotoDefinitionKind,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Option<Vec<LocationLink>>>>> {
        if let Some(definitions) = self.math_definitions(buffer, position, cx) {
            return Some(Task::ready(Ok(Some(definitions))));
        }
        self.inner.definitions(buffer, position, kind, cx)
    }

    fn range_for_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<RenameTarget>>> {
        if let Some(target) = self.rename_target(buffer, position, cx) {
            return Task::ready(Ok(Some(target)));
        }
        self.inner.range_for_rename(buffer, position, cx)
    }

    fn perform_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        new_name: String,
        language_server_id: Option<LanguageServerId>,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<ProjectTransaction>>> {
        if let Some(transaction) = self.math_rename(buffer, position, new_name.clone(), cx) {
            return Some(Task::ready(Ok(transaction)));
        }
        self.inner.perform_rename(
            buffer,
            position,
            new_name,
            language_server_id,
            cx,
        )
    }
}

/// Routes semantics by cursor context: math identifiers to
/// [`MathedSemanticsProvider`], citations to [`CitationSemanticsProvider`],
/// and everything else to the stock provider.
pub struct CompositeSemanticsProvider {
    mathed: MathedSemanticsProvider,
}

impl CompositeSemanticsProvider {
    pub fn new(
        stock: Rc<dyn SemanticsProvider>,
        project: Entity<project::Project>,
        cx: &mut App,
    ) -> Self {
        let citation: Rc<dyn SemanticsProvider> =
            Rc::new(CitationSemanticsProvider::new(stock, project, cx));
        Self {
            mathed: MathedSemanticsProvider::new(citation),
        }
    }
}

impl SemanticsProvider for CompositeSemanticsProvider {
    fn hover(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<project::Hover>>>> {
        self.mathed.hover(buffer, position, cx)
    }

    fn inline_values(
        &self,
        buffer_handle: Entity<Buffer>,
        range: Range<Anchor>,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Vec<project::InlayHint>>>> {
        self.mathed.inline_values(buffer_handle, range, cx)
    }

    fn applicable_inlay_chunks(
        &self,
        buffer: &Entity<Buffer>,
        ranges: &[Range<Anchor>],
        cx: &mut App,
    ) -> Vec<Range<language::BufferRow>> {
        self.mathed.applicable_inlay_chunks(buffer, ranges, cx)
    }

    fn invalidate_inlay_hints(&self, for_buffers: &collections::HashSet<language::BufferId>, cx: &mut App) {
        self.mathed.invalidate_inlay_hints(for_buffers, cx)
    }

    fn inlay_hints(
        &self,
        invalidate: project::InvalidationStrategy,
        buffer: Entity<Buffer>,
        ranges: Vec<Range<Anchor>>,
        known_chunks: Option<(
            clock::Global,
            collections::HashSet<Range<language::BufferRow>>,
        )>,
        cx: &mut App,
    ) -> Option<
        collections::HashMap<
            Range<language::BufferRow>,
            Task<anyhow::Result<project::lsp_store::CacheInlayHints>>,
        >,
    > {
        self.mathed
            .inlay_hints(invalidate, buffer, ranges, known_chunks, cx)
    }

    fn semantic_tokens(
        &self,
        buffer: Entity<Buffer>,
        cx: &mut App,
    ) -> Option<
        futures::future::Shared<
            Task<
                Result<
                    project::lsp_store::BufferSemanticTokens,
                    std::sync::Arc<anyhow::Error>,
                >,
            >,
        >,
    > {
        self.mathed.semantic_tokens(buffer, cx)
    }

    fn supports_inlay_hints(&self, buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        self.mathed.supports_inlay_hints(buffer, cx)
    }

    fn supports_semantic_tokens(&self, buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        self.mathed.supports_semantic_tokens(buffer, cx)
    }

    fn document_highlights(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Vec<DocumentHighlight>>>> {
        self.mathed.document_highlights(buffer, position, cx)
    }

    fn definitions(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        kind: GotoDefinitionKind,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Option<Vec<LocationLink>>>>> {
        self.mathed.definitions(buffer, position, kind, cx)
    }

    fn range_for_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<RenameTarget>>> {
        self.mathed.range_for_rename(buffer, position, cx)
    }

    fn perform_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        new_name: String,
        language_server_id: Option<LanguageServerId>,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<ProjectTransaction>>> {
        self.mathed
            .perform_rename(buffer, position, new_name, language_server_id, cx)
    }
}

/// Math definitions in a markdown buffer, shown in the outline with use
/// counts alongside the language outline.
pub fn math_outline_items(buffer: &Buffer) -> Vec<language::OutlineItem<text::Anchor>> {
    if !buffer_is_markdown(buffer) {
        return Vec::new();
    }
    let text = buffer.text();
    let index = SemanticIndex::build_index(&text);
    index
        .outline_entries()
        .into_iter()
        .map(|entry| {
            let range =
                buffer.anchor_before(entry.range.start)..buffer.anchor_after(entry.range.end);
            language::OutlineItem {
                depth: 0,
                range: range.clone(),
                selection_range: range.clone(),
                source_range_for_text: range,
                text: format!("{} ({})", entry.name, entry.uses).into(),
                highlight_ranges: Vec::new(),
                name_ranges: vec![0..entry.name.len()],
                body_range: None,
                annotation_range: None,
            }
        })
        .collect()
}

/// Marks identifiers that no definition resolves, unresolved cross-references,
/// and colliding `.bib` keys, with the editor's wavy diagnostic styling.
pub(crate) fn update_diagnostics(editor: &mut Editor, cx: &mut Context<Editor>) {
    let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
        return;
    };
    if !buffer.read(cx).language().is_some_and(|language| {
        language.name() == language::LanguageName::new(crate::MARKDOWN)
    }) {
        return;
    }

    let mut issues: Vec<(Range<usize>, &'static str, String)> = Vec::new();
    let text = {
        let buffer_ref = buffer.read(cx);
        let text = buffer_ref.text();
        let index = SemanticIndex::build_index(&text);
        for occurrence in index.unresolved_occurrences() {
            issues.push((
                occurrence.range,
                "mathed",
                format!("Unresolved math identifier `{}`", occurrence.name),
            ));
        }
        let cross_refs = build_cross_ref_index(&text);
        for occurrence in cross_refs.unresolved {
            issues.push((
                occurrence.range,
                "citations",
                format!("Unresolved cross-reference `{}`", occurrence.key),
            ));
        }
        for duplicate in cross_refs.duplicates {
            issues.push((
                duplicate.range,
                "citations",
                format!("Duplicate cross-reference target `{}`", duplicate.key),
            ));
        }
        text
    };

    let bibliography = citations::Bibliography::global(cx);
    for (range, key) in citation_keys_in(&text) {
        if is_cross_ref_key(&key)
            && bibliography
                .read(cx)
                .contains_key(key.as_ref())
        {
            issues.push((
                range,
                "citations",
                format!(
                    "Citation key `{key}` collides with a cross-reference; cross-reference wins"
                ),
            ));
        }
    }

    issues.sort_by_key(|(range, _, _)| range.start);
    let diagnostics = {
        let buffer_ref = buffer.read(cx);
        let snapshot = buffer_ref.snapshot();
        let entries = issues
            .into_iter()
            .enumerate()
            .map(|(group_index, (range, source, message))| {
                let anchor_range = buffer_ref.anchor_before(range.start)
                    ..buffer_ref.anchor_after(range.end);
                let diagnostic = Diagnostic {
                    source: Some(source.to_string()),
                    severity: DiagnosticSeverity::WARNING,
                    message: DiagnosticMessage::plain(message),
                    group_id: group_index,
                    is_primary: true,
                    underline: true,
                    ..Default::default()
                };
                DiagnosticEntry::new(anchor_range, diagnostic)
            })
            .collect::<Vec<_>>();
        DiagnosticSet::from_sorted_entries(entries, &snapshot)
    };
    buffer.update(cx, |buffer, cx| {
        buffer.update_diagnostics(MATHED_DIAGNOSTICS_SERVER_ID, diagnostics, cx);
    });
}

const MATHED_DIAGNOSTICS_SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX);
