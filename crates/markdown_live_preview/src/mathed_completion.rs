//! Math completion and context-routed completion composition for notes.

use std::rc::Rc;

use citations::CitationCompletionProvider;
use editor::{CompletionProvider, Editor, HighlightKey};
use gpui::{App, Context, Entity, HighlightStyle, Task, UnderlineStyle, Window, px};
use language::{Buffer, CodeLabel, LanguageName, LanguageServerId, ToOffset as _};
use multi_buffer::{MultiBufferOffset, MultiBufferSnapshot, ToOffset as _};
use project::{
    Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource, Project,
    lsp_store::CompletionDocumentation,
};
use settings::{CompletionStyle, MathedSettings, Settings as _};
use theme::ActiveTheme as _;

/// Serves LaTeX-command or ASCII-to-Unicode completions while the cursor is
/// inside `$...$` in a markdown note; everything else delegates.
pub struct MathedCompletionProvider {
    inner: Rc<dyn CompletionProvider>,
}

impl MathedCompletionProvider {
    pub fn new(project: Entity<Project>) -> Self {
        Self {
            inner: Rc::new(project),
        }
    }

    pub fn completion_response(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: text::Anchor,
        cx: &App,
    ) -> Option<CompletionResponse> {
        let buffer_ref = buffer.read(cx);
        if !buffer_is_markdown(buffer_ref) {
            return None;
        }
        let offset = buffer_position.to_offset(buffer_ref);
        let text = buffer_ref.text();
        let response = match MathedSettings::get_global(cx).completion_style {
            CompletionStyle::Unicode => {
                let completion = mathed_code_tree::completion_at(&text, offset)?;
                let typed = text[completion.replace.clone()].to_string();
                let replace_range = buffer_ref.anchor_before(completion.replace.start)
                    ..buffer_ref.anchor_after(completion.replace.end);
                CompletionResponse {
                    completions: vec![Completion {
                        replace_range: replace_range.clone(),
                        new_text: completion.with.clone(),
                        label: CodeLabel::plain(completion.preview.clone(), None),
                        documentation: Some(CompletionDocumentation::SingleLine(
                            format!("Replaces `{}`", &text[completion.replace])
                                .into(),
                        )),
                        // The menu filters against the typed ASCII run, not the glyph,
                        // or the single completion matches no query and never opens.
                        source: CompletionSource::Lsp {
                            insert_range: None,
                            server_id: LanguageServerId(usize::MAX),
                            lsp_completion: Box::new(lsp::CompletionItem {
                                label: typed.clone(),
                                filter_text: Some(typed),
                                ..lsp::CompletionItem::default()
                            }),
                            lsp_defaults: None,
                            resolved: true,
                        },
                        icon_path: None,
                        icon_color: None,
                        match_start: Some(replace_range.start),
                        snippet_deduplication_key: None,
                        insert_text_mode: None,
                        confirm: None,
                        group: None,
                    }],
                    display_options: CompletionDisplayOptions {
                        dynamic_width: true,
                    },
                    is_incomplete: false,
                }
            }
            CompletionStyle::Latex => {
                let completion = mathed_code_tree::latex_completion_at(&text, offset)?;
                let replace_range = buffer_ref.anchor_before(completion.replace.start)
                    ..buffer_ref.anchor_after(completion.replace.end);
                let completions = completion
                    .candidates
                    .into_iter()
                    .map(|command| Completion {
                        replace_range: replace_range.clone(),
                        new_text: command.to_string(),
                        label: CodeLabel::plain(command.to_string(), None),
                        documentation: None,
                        source: CompletionSource::Custom,
                        icon_path: None,
                        icon_color: None,
                        match_start: Some(replace_range.start),
                        snippet_deduplication_key: None,
                        insert_text_mode: None,
                        confirm: None,
                        group: None,
                    })
                    .collect();
                CompletionResponse {
                    completions,
                    display_options: CompletionDisplayOptions {
                        dynamic_width: true,
                    },
                    is_incomplete: false,
                }
            }
        };
        Some(response)
    }

    fn handles_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        text: &str,
        cx: &App,
    ) -> bool {
        let Some(last) = text.chars().last() else {
            return false;
        };
        let buffer_ref = buffer.read(cx);
        if !buffer_is_markdown(buffer_ref) {
            return false;
        }
        let offset = position.to_offset(buffer_ref);
        if !mathed_code_tree::in_math(&buffer_ref.text(), offset) {
            return false;
        }
        match MathedSettings::get_global(cx).completion_style {
            CompletionStyle::Latex => last == '\\' || last.is_ascii_alphabetic(),
            CompletionStyle::Unicode => mathed_code_tree::is_run_char(last),
        }
    }
}

impl CompletionProvider for MathedCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: text::Anchor,
        trigger: editor::CompletionContext,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<Vec<CompletionResponse>>> {
        if let Some(response) = self.completion_response(buffer, buffer_position, cx) {
            return Task::ready(Ok(vec![response]));
        }
        self.inner
            .completions(buffer, buffer_position, trigger, window, cx)
    }

    fn resolve_completions(
        &self,
        buffer: Entity<Buffer>,
        completion_indices: Vec<usize>,
        completions: Rc<std::cell::RefCell<Box<[Completion]>>>,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<bool>> {
        self.inner
            .resolve_completions(buffer, completion_indices, completions, cx)
    }

    fn apply_additional_edits_for_completion(
        &self,
        buffer: Entity<Buffer>,
        completions: Rc<std::cell::RefCell<Box<[Completion]>>>,
        completion_index: usize,
        push_to_history: bool,
        all_commit_ranges: Vec<std::ops::Range<language::Anchor>>,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<Option<language::Transaction>>> {
        self.inner.apply_additional_edits_for_completion(
            buffer,
            completions,
            completion_index,
            push_to_history,
            all_commit_ranges,
            cx,
        )
    }

    fn is_completion_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: language::Anchor,
        text: &str,
        trigger_in_words: bool,
        cx: &mut Context<Editor>,
    ) -> bool {
        if self.handles_trigger(buffer, position, text, cx) {
            return true;
        }
        self.inner
            .is_completion_trigger(buffer, position, text, trigger_in_words, cx)
    }

    fn selection_changed(
        &self,
        mat: Option<&fuzzy::StringMatch>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.inner.selection_changed(mat, window, cx);
    }

    fn sort_completions(&self) -> bool {
        self.inner.sort_completions()
    }

    fn filter_completions(&self) -> bool {
        self.inner.filter_completions()
    }

    fn show_snippets(&self) -> bool {
        self.inner.show_snippets()
    }
}

/// Routes completion requests by cursor context: citation keys to
/// [`CitationCompletionProvider`], math runs to [`MathedCompletionProvider`],
/// and everything else to the stock project-backed provider.
pub struct CompositeCompletionProvider {
    stock: Rc<dyn CompletionProvider>,
    citation: CitationCompletionProvider,
    mathed: MathedCompletionProvider,
}

impl CompositeCompletionProvider {
    pub fn new(project: Entity<Project>, cx: &mut App) -> Self {
        Self {
            stock: Rc::new(project.clone()),
            citation: CitationCompletionProvider::new(project.clone(), cx),
            mathed: MathedCompletionProvider::new(project),
        }
    }
}

impl CompletionProvider for CompositeCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: text::Anchor,
        trigger: editor::CompletionContext,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<Vec<CompletionResponse>>> {
        if let Some(response) = self.citation.completion_response(buffer, buffer_position, cx) {
            return Task::ready(Ok(vec![response]));
        }
        if let Some(response) = self.mathed.completion_response(buffer, buffer_position, cx) {
            return Task::ready(Ok(vec![response]));
        }
        self.stock
            .completions(buffer, buffer_position, trigger, window, cx)
    }

    fn resolve_completions(
        &self,
        buffer: Entity<Buffer>,
        completion_indices: Vec<usize>,
        completions: Rc<std::cell::RefCell<Box<[Completion]>>>,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<bool>> {
        self.stock
            .resolve_completions(buffer, completion_indices, completions, cx)
    }

    fn apply_additional_edits_for_completion(
        &self,
        buffer: Entity<Buffer>,
        completions: Rc<std::cell::RefCell<Box<[Completion]>>>,
        completion_index: usize,
        push_to_history: bool,
        all_commit_ranges: Vec<std::ops::Range<language::Anchor>>,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<Option<language::Transaction>>> {
        self.stock.apply_additional_edits_for_completion(
            buffer,
            completions,
            completion_index,
            push_to_history,
            all_commit_ranges,
            cx,
        )
    }

    fn is_completion_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: language::Anchor,
        text: &str,
        trigger_in_words: bool,
        cx: &mut Context<Editor>,
    ) -> bool {
        if self.citation.handles_trigger(buffer, text, cx)
            || self.mathed.handles_trigger(buffer, position, text, cx)
        {
            return true;
        }
        self.stock
            .is_completion_trigger(buffer, position, text, trigger_in_words, cx)
    }

    fn selection_changed(
        &self,
        mat: Option<&fuzzy::StringMatch>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.stock.selection_changed(mat, window, cx);
    }

    fn sort_completions(&self) -> bool {
        self.stock.sort_completions()
    }

    fn filter_completions(&self) -> bool {
        self.stock.filter_completions()
    }

    fn show_snippets(&self) -> bool {
        self.stock.show_snippets()
    }
}

/// Underlines the math run that a Unicode completion can replace, so the
/// editor shows the same IME-style preview that the terminal draws.
pub(crate) fn update_glyph_preview_underline(editor: &mut Editor, cx: &mut Context<Editor>) {
    let key = HighlightKey::MathedGlyphPreview;
    let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
        editor.clear_highlights(key, cx);
        return;
    };
    let buffer_ref = buffer.read(cx);
    if !buffer_is_markdown(buffer_ref)
        || MathedSettings::get_global(cx).completion_style != CompletionStyle::Unicode
    {
        editor.clear_highlights(key, cx);
        return;
    }
    let multibuffer = editor.buffer().read(cx);
    let snapshot: MultiBufferSnapshot = multibuffer.snapshot(cx);
    let head = editor.selections.newest_anchor().head();
    let offset = head.to_offset(&snapshot).0;
    let text = buffer_ref.text();
    let Some(completion) = mathed_code_tree::completion_at(&text, offset) else {
        editor.clear_highlights(key, cx);
        return;
    };
    let range = snapshot.anchor_before(MultiBufferOffset(completion.replace.start))
        ..snapshot.anchor_after(MultiBufferOffset(completion.replace.end));
    let color = cx.theme().colors().text_accent;
    editor.highlight_text(
        key,
        vec![range],
        HighlightStyle {
            underline: Some(UnderlineStyle {
                color: Some(color),
                thickness: px(1.0),
                wavy: false,
            }),
            ..Default::default()
        },
        cx,
    );
}

pub(crate) fn buffer_is_markdown(buffer: &Buffer) -> bool {
    buffer
        .language()
        .is_some_and(|language| language.name() == LanguageName::new(crate::MARKDOWN))
}
