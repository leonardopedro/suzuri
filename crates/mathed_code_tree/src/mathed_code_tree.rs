mod completion;
mod formal_seam;
mod kernel_seam;
#[cfg(feature = "mathed-sync")]
mod mathed_sync;
mod references;
#[cfg(feature = "mathed-sync")]
mod rfc1751;
mod semantic;
pub use completion::{
    COMPLETIONS, Completion, CompletionEntry, LATEX_COMMANDS, LatexCompletion, completion_at,
    completion_entry_for_run, in_math, is_run_char, latex_completion_at,
};
pub use references::{
    BibliographyStatement, CitationKey, CiteStatement, ReferenceMap, RefStatement,
    map_references,
};
pub use semantic::{
    Occurrence, OutlineEntry, RenameError, ReplaceOp, SemanticIndex, SemanticDefinition,
};
#[cfg(feature = "mathed-sync")]
pub use mathed_sync::{
    BlockRange, BridgeRole, BufferBridge, BufferBridgeStep, BufferEdit, BufferEditOrigin,
    ByteDelta, ConflictRecord, ConflictTracker, DeltaPacket, DocAnchor, DocError, Footprint,
    HISTORY_LIMIT, HistoryEntry, HistoryPreview, HistoryStatus, ImportOutcome, MathDoc, Presence,
    PresenceStore, SidecarSession, diff_delta, find_vault_root, footprints_overlap, load_sidecar,
    load_vault_sidecar, merge_histories, merge_three_way, open_sidecar_document,
    open_vault_sidecar_document, overlapping_pairs, save_sidecar, save_vault_sidecar,
    sidecar_path, vault_sidecar_path,
};
#[cfg(feature = "mathed-sync")]
pub use rfc1751::u64_to_rfc1751;
pub use formal_seam::{
    FormalVerdict, FormalVerifier, LOGOS_BIN_VAR, ProfileProvenance, VerdictClass, VerdictLedger,
    parse_verdict_ledger, resolve_verdict_ledger, verify_verdict_ledger,
};
pub use kernel_seam::{
    KERNEL_BIN_VAR, KERNEL_TRANSPORT_VAR, KernelBridge, KernelOutput, KernelTransport,
    decode_jupyter_frames, decode_jupyter_partial, encode_jupyter_frame,
    jupyter_outputs_from_messages,
};

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;

const STORE_ROOT_MARKER: &str = "@STORE_ROOT@";
const SELF_MARKER: &str = "@SELF@";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpandContext {
    pub store_root: String,
    pub self_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeTrees {
    pub markdown: String,
    pub bash: Vec<String>,
    pub jupyter: Vec<String>,
    pub formals: Vec<FormalStatement>,
    pub kernels: Vec<KernelStatement>,
}

/// Byte range covered by the first `#id` marker in `text`.
///
/// The span starts just after the marker token. It ends just before the
/// closing marker when a mathed statement pairs `#id` as its start marker
/// (`\def`, `\var`, `\exec`, `\kernel`, `\formal`, `\template`, `\base`).
/// Otherwise it ends just before the next marker token, or at the end of the
/// text when no marker follows. Marker tokens themselves stay outside the
/// span, so a scoped edit cannot remove the anchors it was granted.
pub fn marker_span(text: &str, marker_id: &str) -> Option<Range<usize>> {
    if marker_id.is_empty() || !marker_id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let (markers, statements) = scan_markers_and_statements(text);
    let target_index = markers.iter().position(|marker| marker.id == marker_id)?;
    marker_span_at(text.len(), &markers, &statements, target_index)
}

/// Every `#id` marker in `text`, in document order, with the span it covers.
pub fn marker_spans(text: &str) -> Vec<(String, Range<usize>)> {
    let (markers, statements) = scan_markers_and_statements(text);
    markers
        .iter()
        .enumerate()
        .filter_map(|(index, marker)| {
            marker_span_at(text.len(), &markers, &statements, index)
                .map(|span| (marker.id.clone(), span))
        })
        .collect()
}

fn scan_markers_and_statements(text: &str) -> (Vec<MarkerToken>, Vec<StatementToken>) {
    let bytes = text.as_bytes();
    let mut markers = Vec::new();
    let mut statements = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => {
                if let Some(statement) = parse_statement(text, at) {
                    at = statement.range.end;
                    statements.push(statement);
                } else {
                    at += 1;
                    if let Some(&byte) = bytes.get(at) {
                        at += utf8_len(byte);
                    }
                }
            }
            b'#' => {
                if let Some(marker) = parse_marker(text, at) {
                    at = marker.range.end;
                    markers.push(marker);
                } else {
                    at += 1;
                }
            }
            byte => at += utf8_len(byte),
        }
    }
    (markers, statements)
}

fn marker_span_at(
    text_len: usize,
    markers: &[MarkerToken],
    statements: &[StatementToken],
    target_index: usize,
) -> Option<Range<usize>> {
    let target = markers.get(target_index)?;
    let start = target.range.end;
    let paired_end = statements.iter().find_map(|statement| {
        if segment_kind(&statement.name).is_none() {
            return None;
        }
        let [Argument::Marker(start_id), Argument::Marker(end_id), ..] =
            statement.args.as_slice()
        else {
            return None;
        };
        if start_id != &target.id {
            return None;
        }
        markers
            .iter()
            .find(|marker| marker.id == *end_id && marker.range.start >= start)
            .map(|marker| marker.range.start)
    });
    let end = match paired_end {
        Some(end) => end,
        None => markers
            .iter()
            .skip(target_index + 1)
            .map(|marker| marker.range.start)
            .next()
            .unwrap_or(text_len),
    };
    if start > end {
        return None;
    }
    Some(start..end)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelStatement {
    pub code: String,
    pub lang: Option<String>,
    pub block_end: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct KernelDispatch {
    pub submitted: bool,
    pub errors: Vec<String>,
}

impl CodeTrees {
    /// Expanded Markdown for `markdown_live_preview` or `terminal_markdown`.
    pub fn markdown_document(&self) -> &str {
        &self.markdown
    }

    /// Expanded Bash commands as one script for a terminal PTY or an
    /// `avm-pkg` stage script.
    pub fn bash_script(&self) -> String {
        let mut script = String::new();
        for command in &self.bash {
            script.push_str(command);
            script.push('\n');
        }
        script
    }

    /// Route the expanded Jupyter kernels to the kernel bridge.
    ///
    /// An unchanged block is not run again, and a missing binary is a silent
    /// no-op. Errors are returned so the caller can log them.
    pub fn dispatch_kernels<S: std::hash::BuildHasher>(
        &self,
        bridge: &mut KernelBridge,
        submitted: &mut std::collections::HashMap<usize, (Option<String>, String), S>,
        document_length: usize,
    ) -> KernelDispatch {
        let mut outcome = KernelDispatch::default();
        if !bridge.is_available() {
            return outcome;
        }
        for kernel in &self.kernels {
            let block_end = kernel.block_end.min(document_length);
            let key = (kernel.lang.clone(), kernel.code.clone());
            if submitted.get(&block_end) == Some(&key) {
                continue;
            }
            bridge.invalidate_from(block_end);
            match bridge.submit(block_end, &kernel.code, kernel.lang.as_deref()) {
                Ok(_) => {
                    submitted.insert(block_end, key);
                    outcome.submitted = true;
                }
                Err(reason) => outcome.errors.push(reason),
            }
        }
        submitted.retain(|block_end, _| *block_end <= document_length);
        outcome
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormalSpec {
    pub cnl: String,
    pub readback: Option<String>,
    pub unf_hash: Option<String>,
    pub proof_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormalStatement {
    pub caption: String,
    pub caption_start: usize,
    pub spec: FormalSpec,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpandError {
    NulByte { at: usize },
    NulValue { field: &'static str },
    UnterminatedDirective { at: usize },
    InvalidName { at: usize },
    Malformed { at: usize },
    UnboundVariable { name: String, at: usize },
    UnboundBase { name: String, at: usize },
    CyclicDefinition { name: String },
}

impl fmt::Display for ExpandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExpandError::NulByte { at } => write!(formatter, "NUL byte at byte {at}"),
            ExpandError::NulValue { field } => write!(formatter, "{field} contains a NUL byte"),
            ExpandError::UnterminatedDirective { at } => {
                write!(formatter, "unterminated directive at byte {at}")
            }
            ExpandError::InvalidName { at } => write!(formatter, "invalid name at byte {at}"),
            ExpandError::Malformed { at } => write!(formatter, "malformed source at byte {at}"),
            ExpandError::UnboundVariable { name, at } => {
                write!(formatter, "unbound variable {name} at byte {at}")
            }
            ExpandError::UnboundBase { name, at } => {
                write!(formatter, "unbound base {name} at byte {at}")
            }
            ExpandError::CyclicDefinition { name } => {
                write!(formatter, "cyclic definition {name}")
            }
        }
    }
}

impl std::error::Error for ExpandError {}

pub fn esc_markdown(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(
            character,
            '\\' | '`'
                | '*'
                | '_'
                | '{'
                | '}'
                | '['
                | ']'
                | '('
                | ')'
                | '#'
                | '$'
                | '+'
                | '-'
                | '.'
                | '!'
                | '|'
                | '~'
                | '<'
                | '>'
                | '&'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

pub fn esc_bash(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('\'');
    for character in value.chars() {
        if character == '\'' {
            escaped.push_str("'\\''");
        } else {
            escaped.push(character);
        }
    }
    escaped.push('\'');
    escaped
}

pub fn esc_jupyter(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('\'');
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\'' => escaped.push_str("\\'"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped.push('\'');
    escaped
}

/// Reconstructs every definition in `document` as a `\def{name}{body}`
/// directive. A caller that renders one block of a document can prepend these
/// directives so variables defined in other blocks still resolve.
pub fn definition_directives(document: &str) -> Result<String, ExpandError> {
    if let Some(at) = document.find('\0') {
        return Err(ExpandError::NulByte { at });
    }
    let layout = MarkerLayout::scan(document)?;
    let mut parser = Parser::default();
    let mut scope = Vec::new();
    parser.parse_items(document, 0, &layout, None, &mut scope)?;
    reject_cycles(&parser.definitions, &parser.references)?;
    let mut directives = String::new();
    for definition in &parser.definitions {
        directives.push_str(&definition.source);
    }
    Ok(directives)
}

pub fn expand(source: &str, context: &ExpandContext) -> Result<CodeTrees, ExpandError> {
    if let Some(at) = source.find('\0') {
        return Err(ExpandError::NulByte { at });
    }
    if context.store_root.contains('\0') {
        return Err(ExpandError::NulValue {
            field: "store_root",
        });
    }
    if context.self_path.contains('\0') {
        return Err(ExpandError::NulValue {
            field: "self_path",
        });
    }

    let layout = MarkerLayout::scan(source)?;
    let mut parser = Parser::default();
    let mut scope = Vec::new();
    let items = parser.parse_items(source, 0, &layout, None, &mut scope)?;
    reject_cycles(&parser.definitions, &parser.references)?;

    let mut memo: Vec<[Option<String>; 3]> = vec![[None, None, None]; parser.definitions.len()];
    let markdown = render_items(
        &parser.definitions,
        context,
        &mut memo,
        &items,
        Plugin::Markdown,
    );
    let mut bash = Vec::new();
    let mut jupyter = Vec::new();
    for item in &items {
        match item {
            Item::Exec(body) => bash.push(render_items(
                &parser.definitions,
                context,
                &mut memo,
                body,
                Plugin::Bash,
            )),
            Item::Kernel(body) => jupyter.push(render_items(
                &parser.definitions,
                context,
                &mut memo,
                body,
                Plugin::Jupyter,
            )),
            _ => {}
        }
    }

    let mut formals = Vec::with_capacity(parser.formals.len());
    for declaration in &parser.formals {
        let caption = render_items(
            &parser.definitions,
            context,
            &mut memo,
            &declaration.body,
            Plugin::Markdown,
        );
        formals.push(FormalStatement {
            caption: caption.trim().to_string(),
            caption_start: declaration.caption_start,
            spec: declaration.spec.clone(),
        });
    }

    let mut kernels = Vec::with_capacity(parser.kernels.len());
    for declaration in &parser.kernels {
        let code = render_items(
            &parser.definitions,
            context,
            &mut memo,
            &declaration.body,
            Plugin::Jupyter,
        );
        kernels.push(KernelStatement {
            code,
            lang: declaration.lang.clone(),
            block_end: declaration.block_end,
        });
    }

    Ok(CodeTrees {
        markdown,
        bash,
        jupyter,
        formals,
        kernels,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item<'a> {
    Text(&'a str),
    Var(usize),
    StoreRoot,
    SelfPath,
    Exec(Vec<Item<'a>>),
    Kernel(Vec<Item<'a>>),
    MarkdownOnly(Vec<Item<'a>>),
}

#[derive(Clone, Copy)]
enum SegmentKind {
    Definition,
    Variable,
    Base,
    Execution,
    Kernel,
    Formal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Argument {
    Marker(String),
    Literal(String),
}

#[derive(Debug, Clone)]
struct MarkerToken {
    id: String,
    range: Range<usize>,
}

impl MarkerLayout {
    fn scan(text: &str) -> Result<Self, ExpandError> {
        let bytes = text.as_bytes();
        let mut markers = Vec::new();
        let mut statements = Vec::new();
        let mut at = 0usize;
        while at < bytes.len() {
            match bytes[at] {
                b'\\' => {
                    if let Some(statement) = parse_statement(text, at) {
                        at = statement.range.end;
                        statements.push(statement);
                    } else if starts_recognized_statement(text, at) {
                        return Err(ExpandError::Malformed { at });
                    } else {
                        at += 1;
                        if let Some(&byte) = bytes.get(at) {
                            at += utf8_len(byte);
                        }
                    }
                }
                b'#' => {
                    if let Some(marker) = parse_marker(text, at) {
                        at = marker.range.end;
                        markers.push(marker);
                    } else {
                        at += 1;
                    }
                }
                byte => at += utf8_len(byte),
            }
        }

        let mut marker_tokens = BTreeMap::new();
        let mut first_marker_by_id = BTreeMap::new();
        for marker in &markers {
            marker_tokens.insert(marker.range.start, marker.range.end);
            first_marker_by_id
                .entry(marker.id.clone())
                .or_insert(marker);
        }

        let mut statement_tokens = BTreeMap::new();
        let mut segments = BTreeMap::new();
        for statement in &statements {
            statement_tokens.insert(statement.range.start, statement.range.end);
            let Some(kind) = segment_kind(&statement.name) else {
                continue;
            };
            let [Argument::Marker(start_id), Argument::Marker(end_id), rest @ ..] =
                statement.args.as_slice()
            else {
                return Err(ExpandError::Malformed {
                    at: statement.range.start,
                });
            };
            let (Some(start_marker), Some(end_marker)) = (
                first_marker_by_id.get(start_id),
                first_marker_by_id.get(end_id),
            ) else {
                return Err(ExpandError::Malformed {
                    at: statement.range.start,
                });
            };
            if start_marker.range.end > end_marker.range.start {
                return Err(ExpandError::Malformed {
                    at: statement.range.start,
                });
            }
            let body = start_marker.range.end..end_marker.range.start;
            let Some(body_text) = text.get(body.clone()) else {
                return Err(ExpandError::Malformed {
                    at: statement.range.start,
                });
            };
            let (name, spec) = match kind {
                SegmentKind::Definition | SegmentKind::Variable | SegmentKind::Base => {
                    let Some(name) = extract_name(rest, body_text) else {
                        return Err(ExpandError::InvalidName {
                            at: statement.range.start,
                        });
                    };
                    if !is_valid_name(&name) {
                        return Err(ExpandError::InvalidName {
                            at: statement.range.start,
                        });
                    }
                    (Some(name), None)
                }
                SegmentKind::Formal => {
                    let Some(spec) = parse_formal_spec(rest) else {
                        return Err(ExpandError::Malformed {
                            at: statement.range.start,
                        });
                    };
                    (None, Some(spec))
                }
                SegmentKind::Execution | SegmentKind::Kernel => (None, None),
            };
            let lang = match kind {
                SegmentKind::Kernel => extract_lang(rest),
                _ => None,
            };
            segments.insert(
                start_marker.range.start,
                Segment {
                    kind,
                    name,
                    spec,
                    lang,
                    body,
                    marker_end: end_marker.range.start,
                    statement_end: statement.range.end,
                },
            );
        }

        Ok(Self {
            marker_tokens,
            statement_tokens,
            segments,
        })
    }
}

fn segment_kind(name: &str) -> Option<SegmentKind> {
    match name {
        "def" | "define" | "definition" | "template" | "tpl" => Some(SegmentKind::Definition),
        "var" | "variable" => Some(SegmentKind::Variable),
        "base" => Some(SegmentKind::Base),
        "exec" => Some(SegmentKind::Execution),
        "kernel" => Some(SegmentKind::Kernel),
        "formal" | "cnl" => Some(SegmentKind::Formal),
        _ => None,
    }
}

fn starts_recognized_statement(text: &str, at: usize) -> bool {
    let bytes = text.as_bytes();
    let Some(&b'\\') = bytes.get(at) else {
        return false;
    };
    let mut cursor = at + 1;
    let start = cursor;
    while let Some(&byte) = bytes.get(cursor) {
        if cursor == start {
            if !byte.is_ascii_alphabetic() {
                return false;
            }
        } else if !(byte.is_ascii_alphanumeric() || byte == b'_') {
            break;
        }
        cursor += 1;
    }
    if bytes.get(cursor) != Some(&b'(') {
        return false;
    }
    text.get(start..cursor)
        .and_then(segment_kind)
        .is_some()
}

fn parse_marker(text: &str, at: usize) -> Option<MarkerToken> {
    let bytes = text.as_bytes();
    if bytes.get(at) != Some(&b'#') {
        return None;
    }
    let mut end = at + 1;
    let first = *bytes.get(end)?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    while let Some(&byte) = bytes.get(end) {
        if !byte.is_ascii_alphanumeric() {
            break;
        }
        end += 1;
    }
    Some(MarkerToken {
        id: text.get(at + 1..end)?.to_string(),
        range: at..end,
    })
}

fn parse_statement(text: &str, at: usize) -> Option<StatementToken> {
    let bytes = text.as_bytes();
    if bytes.get(at) != Some(&b'\\') {
        return None;
    }
    let mut name_end = at + 1;
    let first = *bytes.get(name_end)?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    while let Some(&byte) = bytes.get(name_end) {
        if !(byte.is_ascii_alphanumeric() || byte == b'_') {
            break;
        }
        name_end += 1;
    }
    if bytes.get(name_end) != Some(&b'(') {
        return None;
    }
    let name = text.get(at + 1..name_end)?.to_string();
    let args_start = name_end + 1;
    let mut depth = 1usize;
    let mut cursor = args_start;
    let mut arg_bounds = Vec::new();
    let mut arg_from = args_start;
    let mut quote: Option<u8> = None;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if let Some(active_quote) = quote {
            if byte == b'\\' {
                cursor += 1;
                if let Some(&escaped) = bytes.get(cursor) {
                    cursor += utf8_len(escaped);
                }
                continue;
            }
            if byte == active_quote {
                quote = None;
            }
            cursor += utf8_len(byte);
            continue;
        }
        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    arg_bounds.push(arg_from..cursor);
                    break;
                }
            }
            b',' if depth == 1 => {
                arg_bounds.push(arg_from..cursor);
                arg_from = cursor + 1;
            }
            _ => {}
        }
        cursor += utf8_len(byte);
    }
    if depth != 0 {
        return None;
    }
    let mut args = Vec::new();
    let mut arg_ranges = Vec::new();
    for raw in arg_bounds {
        if let Some((argument, range)) = parse_argument(text, raw) {
            args.push(argument);
            arg_ranges.push(range);
        }
    }
    Some(StatementToken {
        name,
        args,
        arg_ranges,
        range: at..cursor + 1,
    })
}

fn parse_argument(text: &str, raw: Range<usize>) -> Option<(Argument, Range<usize>)> {
    let slice = text.get(raw.clone())?;
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return None;
    }
    let leading = slice.len() - slice.trim_start().len();
    let range = raw.start + leading..raw.start + leading + trimmed.len();
    if let Some(rest) = trimmed.strip_prefix('#')
        && !rest.is_empty()
        && rest.chars().all(|character| character.is_ascii_alphanumeric())
    {
        return Some((Argument::Marker(rest.to_string()), range));
    }
    Some((Argument::Literal(trimmed.to_string()), range))
}

fn extract_lang(extras: &[Argument]) -> Option<String> {
    for argument in extras {
        if let Argument::Literal(literal) = argument {
            let trimmed = literal.trim();
            if let Some(value) = trimmed.strip_prefix("lang:") {
                let lang = unquote(value.trim());
                if !lang.is_empty() {
                    return Some(lang);
                }
            }
        }
    }
    None
}

fn extract_name(extras: &[Argument], body: &str) -> Option<String> {
    for argument in extras {
        if let Argument::Literal(literal) = argument {
            if let Some(value) = literal.trim().strip_prefix("name:") {
                return Some(unquote(value.trim()));
            }
        }
    }
    for argument in extras {
        if let Argument::Literal(literal) = argument {
            let trimmed = literal.trim();
            if !trimmed.contains(':') {
                return Some(unquote(trimmed));
            }
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_formal_spec(extras: &[Argument]) -> Option<FormalSpec> {
    let literal = |index: usize| -> Option<&str> {
        match extras.get(index)? {
            Argument::Literal(text) => Some(text.trim()),
            Argument::Marker(_) => None,
        }
    };
    let cnl = unquote(literal(0)?);
    if cnl.is_empty() {
        return None;
    }
    let positional = |index: usize| -> Option<String> {
        let text = literal(index)?;
        if let Some((name, value)) = text.split_once(':') {
            let name = name.trim();
            if !name.is_empty()
                && name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_')
                && !value.trim().is_empty()
            {
                return None;
            }
        }
        Some(unquote(text))
    };
    let readback = positional(1).filter(|value| !value.is_empty());
    let unf_hash = positional(2)
        .filter(|hash| {
            hash.len() == 64 && hash.chars().all(|character| character.is_ascii_hexdigit())
        })
        .map(|hash| hash.to_ascii_lowercase());
    let proof_id = extras
        .iter()
        .filter_map(|argument| match argument {
            Argument::Literal(text) => Some(text.trim()),
            Argument::Marker(_) => None,
        })
        .filter_map(|text| text.split_once(':'))
        .find(|(name, _)| name.trim() == "proof")
        .map(|(_, value)| unquote(value.trim()))
        .filter(|id| !id.is_empty() && !id.starts_with('#'));
    Some(FormalSpec {
        cnl,
        readback,
        unf_hash,
        proof_id,
    })
}

fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() < 2 {
        return value.to_string();
    }
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    if !((first == b'"' && last == b'"') || (first == b'\'' && last == b'\'')) {
        return value.to_string();
    }
    let Some(inner) = value.get(1..value.len() - 1) else {
        return value.to_string();
    };
    let mut output = String::with_capacity(inner.len());
    let mut characters = inner.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            match characters.next() {
                Some('n') => output.push('\n'),
                Some('r') => output.push('\r'),
                Some('t') => output.push('\t'),
                Some(other) => output.push(other),
                None => output.push('\\'),
            }
        } else {
            output.push(character);
        }
    }
    output
}

fn utf8_len(first_byte: u8) -> usize {
    match first_byte {
        byte if byte < 0x80 => 1,
        byte if byte >= 0xF0 => 4,
        byte if byte >= 0xE0 => 3,
        _ => 2,
    }
}

#[derive(Debug, Clone)]
struct StatementToken {
    name: String,
    args: Vec<Argument>,
    arg_ranges: Vec<Range<usize>>,
    range: Range<usize>,
}

#[derive(Clone)]
struct Segment {
    kind: SegmentKind,
    name: Option<String>,
    spec: Option<FormalSpec>,
    lang: Option<String>,
    body: Range<usize>,
    marker_end: usize,
    statement_end: usize,
}

struct FormalDeclaration<'a> {
    body: Vec<Item<'a>>,
    spec: FormalSpec,
    caption_start: usize,
}

struct KernelDeclaration<'a> {
    body: Vec<Item<'a>>,
    lang: Option<String>,
    block_end: usize,
}

#[derive(Default)]
struct MarkerLayout {
    marker_tokens: BTreeMap<usize, usize>,
    statement_tokens: BTreeMap<usize, usize>,
    segments: BTreeMap<usize, Segment>,
}

#[derive(Debug, Clone)]
struct Definition<'a> {
    name: String,
    body: Vec<Item<'a>>,
    source: String,
}

#[derive(Default)]
struct Parser<'a> {
    definitions: Vec<Definition<'a>>,
    references: Vec<Vec<usize>>,
    formals: Vec<FormalDeclaration<'a>>,
    kernels: Vec<KernelDeclaration<'a>>,
}

enum Step<'a> {
    Plain(usize),
    Skip(usize),
    Item(usize, Item<'a>),
}

impl<'a> Parser<'a> {
    fn parse_items(
        &mut self,
        text: &'a str,
        base: usize,
        layout: &MarkerLayout,
        owner: Option<usize>,
        scope: &mut Vec<(String, usize)>,
    ) -> Result<Vec<Item<'a>>, ExpandError> {
        let mut items = Vec::new();
        let mut text_start = 0usize;
        let mut position = 0usize;

        while let Some(rest) = text.get(position..) {
            let Some(character) = rest.chars().next() else {
                break;
            };
            let absolute = base + position;
            let step = if let Some(segment) = layout.segments.get(&absolute).cloned() {
                let (next, item) = self.parse_marker_segment(
                    text, base, layout, position, segment, owner, scope,
                )?;
                match item {
                    Some(item) => Step::Item(next, item),
                    None => Step::Skip(next),
                }
            } else if let Some(&end_absolute) = layout.marker_tokens.get(&absolute) {
                Step::Skip(relative_end(end_absolute, base, position)?)
            } else if let Some(&end_absolute) = layout.statement_tokens.get(&absolute) {
                Step::Skip(relative_end(end_absolute, base, position)?)
            } else if let Some(after) = rest.strip_prefix("\\def{") {
                Step::Skip(self.parse_definition(
                    text,
                    base,
                    layout,
                    position,
                    rest,
                    "\\def{",
                    after,
                    scope,
                )?)
            } else if let Some(after) = rest.strip_prefix("\\template{") {
                Step::Skip(self.parse_definition(
                    text,
                    base,
                    layout,
                    position,
                    rest,
                    "\\template{",
                    after,
                    scope,
                )?)
            } else if let Some(after) = rest.strip_prefix("\\var{") {
                let (next, id) =
                    self.parse_variable(base + position, position, "\\var{", after, scope, owner)?;
                Step::Item(next, Item::Var(id))
            } else if let Some(after) = rest.strip_prefix("\\base{") {
                let (next, item) = parse_base(base + position, position, "\\base{", after)?;
                Step::Item(next, item)
            } else if rest.starts_with("\\exec{") {
                let (next, body) = self.parse_block(
                    text, base, layout, position, "\\exec{", scope, owner,
                )?;
                Step::Item(next, Item::Exec(body))
            } else if rest.starts_with("\\kernel{") {
                let (next, body) = self.parse_block(
                    text, base, layout, position, "\\kernel{", scope, owner,
                )?;
                self.kernels.push(KernelDeclaration {
                    body: body.clone(),
                    lang: None,
                    block_end: base + next,
                });
                Step::Item(next, Item::Kernel(body))
            } else if rest.starts_with(STORE_ROOT_MARKER) {
                Step::Item(position + STORE_ROOT_MARKER.len(), Item::StoreRoot)
            } else if rest.starts_with(SELF_MARKER) {
                Step::Item(position + SELF_MARKER.len(), Item::SelfPath)
            } else {
                Step::Plain(position + character.len_utf8())
            };

            match step {
                Step::Plain(next) => position = next,
                Step::Skip(next) => {
                    push_text(&mut items, text, text_start, position)?;
                    text_start = next;
                    position = next;
                }
                Step::Item(next, item) => {
                    push_text(&mut items, text, text_start, position)?;
                    items.push(item);
                    text_start = next;
                    position = next;
                }
            }
        }

        push_text(&mut items, text, text_start, text.len())?;
        Ok(items)
    }

    fn parse_marker_segment(
        &mut self,
        text: &'a str,
        base: usize,
        layout: &MarkerLayout,
        position: usize,
        segment: Segment,
        owner: Option<usize>,
        scope: &mut Vec<(String, usize)>,
    ) -> Result<(usize, Option<Item<'a>>), ExpandError> {
        let absolute = base + position;
        let next = relative_end(segment.marker_end, base, position)?;
        let body_start = segment
            .body
            .start
            .checked_sub(base)
            .ok_or(ExpandError::Malformed { at: absolute })?;
        let body_end = segment
            .body
            .end
            .checked_sub(base)
            .ok_or(ExpandError::Malformed { at: absolute })?;
        let body_text = text
            .get(body_start..body_end)
            .ok_or(ExpandError::Malformed { at: absolute })?;
        let body_base = segment.body.start;

        match segment.kind {
            SegmentKind::Definition => {
                let Some(name) = segment.name else {
                    return Err(ExpandError::InvalidName { at: absolute });
                };
                let id = self.definitions.len();
                self.definitions.push(Definition {
                    name: name.clone(),
                    body: Vec::new(),
                    source: format!("\\def{{{name}}}{{{body_text}}}"),
                });
                self.references.push(Vec::new());
                scope.push((name, id));
                let mut body_scope = scope.clone();
                let body =
                    self.parse_items(body_text, body_base, layout, Some(id), &mut body_scope)?;
                if let Some(definition) = self.definitions.get_mut(id) {
                    definition.body = body;
                }
                Ok((next, None))
            }
            SegmentKind::Variable => {
                let Some(name) = segment.name else {
                    return Err(ExpandError::InvalidName { at: absolute });
                };
                let Some((_, id)) = scope.iter().rev().find(|(bound, _)| bound == &name) else {
                    return Err(ExpandError::UnboundVariable {
                        name,
                        at: absolute,
                    });
                };
                let id = *id;
                if let Some(owner) = owner {
                    if let Some(references) = self.references.get_mut(owner) {
                        references.push(id);
                    }
                }
                Ok((next, Some(Item::Var(id))))
            }
            SegmentKind::Base => {
                let Some(name) = segment.name else {
                    return Err(ExpandError::InvalidName { at: absolute });
                };
                let item = match name.as_str() {
                    "STORE_ROOT" => Item::StoreRoot,
                    "SELF" => Item::SelfPath,
                    _ => {
                        return Err(ExpandError::UnboundBase {
                            name,
                            at: absolute,
                        });
                    }
                };
                Ok((next, Some(item)))
            }
            SegmentKind::Execution | SegmentKind::Kernel | SegmentKind::Formal => {
                let (body_text, body_base) = match segment.kind {
                    SegmentKind::Execution | SegmentKind::Kernel => {
                        let trimmed_start = body_text.len() - body_text.trim_start().len();
                        (body_text.trim(), body_base + trimmed_start)
                    }
                    _ => (body_text, body_base),
                };
                let mut body_scope = scope.clone();
                let body =
                    self.parse_items(body_text, body_base, layout, owner, &mut body_scope)?;
                let item = match segment.kind {
                    SegmentKind::Execution => Item::Exec(body),
                    SegmentKind::Kernel => {
                        self.kernels.push(KernelDeclaration {
                            body: body.clone(),
                            lang: segment.lang,
                            block_end: segment.statement_end,
                        });
                        Item::Kernel(body)
                    }
                    SegmentKind::Formal => {
                        let Some(spec) = segment.spec else {
                            return Err(ExpandError::Malformed { at: absolute });
                        };
                        let leading = body_text.len() - body_text.trim_start().len();
                        self.formals.push(FormalDeclaration {
                            body: body.clone(),
                            spec,
                            caption_start: body_base + leading,
                        });
                        Item::MarkdownOnly(body)
                    }
                    _ => return Err(ExpandError::Malformed { at: absolute }),
                };
                Ok((next, Some(item)))
            }
        }
    }

    fn parse_definition(
        &mut self,
        text: &'a str,
        base: usize,
        layout: &MarkerLayout,
        position: usize,
        rest: &str,
        prefix: &str,
        after: &str,
        scope: &mut Vec<(String, usize)>,
    ) -> Result<usize, ExpandError> {
        let Some(close_name) = after.find('}') else {
            return Err(ExpandError::UnterminatedDirective { at: base + position });
        };
        let Some(name) = after.get(..close_name) else {
            return Err(ExpandError::Malformed { at: base + position });
        };
        if !is_valid_name(name) {
            return Err(ExpandError::InvalidName { at: base + position });
        }
        let after_name_offset = prefix.len() + close_name + 1;
        let Some(after_name) = rest.get(after_name_offset..) else {
            return Err(ExpandError::UnterminatedDirective { at: base + position });
        };
        if !after_name.starts_with('{') {
            return Err(ExpandError::UnterminatedDirective { at: base + position });
        }
        let body_open = position + after_name_offset;
        let body_close = find_closing_brace(text, body_open)?;
        let Some(body_text) = text.get(body_open + 1..body_close) else {
            return Err(ExpandError::Malformed { at: body_open });
        };

        let id = self.definitions.len();
        self.definitions.push(Definition {
            name: name.to_string(),
            body: Vec::new(),
            source: format!("\\def{{{name}}}{{{body_text}}}"),
        });
        self.references.push(Vec::new());
        scope.push((name.to_string(), id));

        let mut body_scope = scope.clone();
        let body = self.parse_items(
            body_text,
            base + body_open + 1,
            layout,
            Some(id),
            &mut body_scope,
        )?;
        if let Some(definition) = self.definitions.get_mut(id) {
            definition.body = body;
        }
        Ok(body_close + 1)
    }

    fn parse_variable(
        &mut self,
        absolute: usize,
        position: usize,
        prefix: &str,
        after: &str,
        scope: &[(String, usize)],
        owner: Option<usize>,
    ) -> Result<(usize, usize), ExpandError> {
        let Some(close_name) = after.find('}') else {
            return Err(ExpandError::UnterminatedDirective { at: absolute });
        };
        let Some(name) = after.get(..close_name) else {
            return Err(ExpandError::Malformed { at: absolute });
        };
        if !is_valid_name(name) {
            return Err(ExpandError::InvalidName { at: absolute });
        }
        let Some((_, id)) = scope.iter().rev().find(|(bound, _)| bound == name) else {
            return Err(ExpandError::UnboundVariable {
                name: name.to_string(),
                at: absolute,
            });
        };
        let id = *id;
        if let Some(owner) = owner {
            if let Some(references) = self.references.get_mut(owner) {
                references.push(id);
            }
        }
        Ok((position + prefix.len() + close_name + 1, id))
    }

    fn parse_block(
        &mut self,
        text: &'a str,
        base: usize,
        layout: &MarkerLayout,
        position: usize,
        prefix: &str,
        scope: &[(String, usize)],
        owner: Option<usize>,
    ) -> Result<(usize, Vec<Item<'a>>), ExpandError> {
        let body_open = position + prefix.len() - 1;
        let body_close = find_closing_brace(text, body_open)?;
        let Some(body_text) = text.get(body_open + 1..body_close) else {
            return Err(ExpandError::Malformed { at: base + body_open });
        };
        let mut body_scope = scope.to_vec();
        let body = self.parse_items(
            body_text,
            base + body_open + 1,
            layout,
            owner,
            &mut body_scope,
        )?;
        Ok((body_close + 1, body))
    }
}

fn relative_end(end_absolute: usize, base: usize, position: usize) -> Result<usize, ExpandError> {
    let next = end_absolute
        .checked_sub(base)
        .ok_or(ExpandError::Malformed { at: base + position })?;
    if next <= position {
        return Err(ExpandError::Malformed { at: base + position });
    }
    Ok(next)
}

fn parse_base(
    absolute: usize,
    position: usize,
    prefix: &str,
    after: &str,
) -> Result<(usize, Item<'static>), ExpandError> {
    let Some(close_name) = after.find('}') else {
        return Err(ExpandError::UnterminatedDirective { at: absolute });
    };
    let Some(name) = after.get(..close_name) else {
        return Err(ExpandError::Malformed { at: absolute });
    };
    if !is_valid_name(name) {
        return Err(ExpandError::InvalidName { at: absolute });
    }
    let item = match name {
        "STORE_ROOT" => Item::StoreRoot,
        "SELF" => Item::SelfPath,
        _ => {
            return Err(ExpandError::UnboundBase {
                name: name.to_string(),
                at: absolute,
            });
        }
    };
    Ok((position + prefix.len() + close_name + 1, item))
}

fn is_valid_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    (unicode_ident::is_xid_start(first) || first == '_')
        && characters.all(|character| {
            unicode_ident::is_xid_continue(character) || matches!(character, '_' | '-' | '.')
        })
}

fn find_closing_brace(text: &str, open: usize) -> Result<usize, ExpandError> {
    let Some(rest) = text.get(open..) else {
        return Err(ExpandError::UnterminatedDirective { at: open });
    };
    if !rest.starts_with('{') {
        return Err(ExpandError::UnterminatedDirective { at: open });
    }
    let mut depth = 0usize;
    for (offset, character) in rest.char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(open + offset);
                }
            }
            _ => {}
        }
    }
    Err(ExpandError::UnterminatedDirective { at: open })
}

fn push_text<'a>(
    items: &mut Vec<Item<'a>>,
    text: &'a str,
    start: usize,
    end: usize,
) -> Result<(), ExpandError> {
    if start >= end {
        return Ok(());
    }
    let Some(slice) = text.get(start..end) else {
        return Err(ExpandError::Malformed { at: start });
    };
    items.push(Item::Text(slice));
    Ok(())
}

#[derive(Clone, Copy)]
enum Visit {
    New,
    Active,
    Done,
}

fn reject_cycles(definitions: &[Definition<'_>], references: &[Vec<usize>]) -> Result<(), ExpandError> {
    let mut states = vec![Visit::New; definitions.len()];
    for root in 0..definitions.len() {
        if !matches!(states.get(root), Some(Visit::New)) {
            continue;
        }
        if let Some(state) = states.get_mut(root) {
            *state = Visit::Active;
        }
        let mut stack = vec![(root, 0usize)];
        while let Some((node, next)) = stack.pop() {
            let edges = references.get(node).map(Vec::as_slice).unwrap_or(&[]);
            if let Some(&child) = edges.get(next) {
                stack.push((node, next + 1));
                match states.get(child) {
                    Some(Visit::New) => {
                        if let Some(state) = states.get_mut(child) {
                            *state = Visit::Active;
                        }
                        stack.push((child, 0));
                    }
                    Some(Visit::Active) => {
                        let name = definitions
                            .get(child)
                            .map(|definition| definition.name.clone())
                            .unwrap_or_default();
                        return Err(ExpandError::CyclicDefinition { name });
                    }
                    _ => {}
                }
            } else if let Some(state) = states.get_mut(node) {
                *state = Visit::Done;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Plugin {
    Markdown,
    Bash,
    Jupyter,
}

impl Plugin {
    fn index(self) -> usize {
        match self {
            Plugin::Markdown => 0,
            Plugin::Bash => 1,
            Plugin::Jupyter => 2,
        }
    }

    fn escape(self, value: &str) -> String {
        match self {
            Plugin::Markdown => esc_markdown(value),
            Plugin::Bash => esc_bash(value),
            Plugin::Jupyter => esc_jupyter(value),
        }
    }
}

fn render_items(
    definitions: &[Definition<'_>],
    context: &ExpandContext,
    memo: &mut Vec<[Option<String>; 3]>,
    items: &[Item<'_>],
    plugin: Plugin,
) -> String {
    let mut output = String::new();
    for item in items {
        match item {
            Item::Text(text) => output.push_str(text),
            Item::Var(id) => output.push_str(&render_definition(
                definitions,
                context,
                memo,
                *id,
                plugin,
            )),
            Item::StoreRoot => output.push_str(&plugin.escape(&context.store_root)),
            Item::SelfPath => output.push_str(&plugin.escape(&context.self_path)),
            Item::MarkdownOnly(body) => {
                if matches!(plugin, Plugin::Markdown) {
                    output.push_str(&render_items(definitions, context, memo, body, plugin));
                }
            }
            Item::Exec(_) | Item::Kernel(_) => {}
        }
    }
    output
}

fn render_definition(
    definitions: &[Definition<'_>],
    context: &ExpandContext,
    memo: &mut Vec<[Option<String>; 3]>,
    id: usize,
    plugin: Plugin,
) -> String {
    let index = plugin.index();
    if let Some(Some(cached)) = memo.get(id).and_then(|slots| slots.get(index)) {
        return cached.clone();
    }
    let Some(definition) = definitions.get(id) else {
        return String::new();
    };
    let rendered = render_items(definitions, context, memo, &definition.body, plugin);
    if let Some(slots) = memo.get_mut(id) {
        slots[index] = Some(rendered.clone());
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn expands_markdown_bash_and_jupyter_trees() {
        let source = concat!(
            r"\def{name}{Suzuri}",
            r"\def{command}{echo \var{name} --version}",
            "# \\var{name}\n",
            r"\exec{\var{command}}",
            r"\kernel{print(\var{name})}",
        );
        let trees = expand(source, &ExpandContext::default());
        assert_eq!(
            trees,
            Ok(CodeTrees {
                markdown: "# Suzuri\n".to_string(),
                bash: vec!["echo Suzuri --version".to_string()],
                jupyter: vec!["print(Suzuri)".to_string()],
                formals: Vec::new(),
                kernels: vec![KernelStatement {
                    code: "print(Suzuri)".to_string(),
                    lang: None,
                    block_end: source.len(),
                }],
            })
        );
    }

    #[test]
    fn escapes_values_for_each_plugin() {
        let context = ExpandContext {
            store_root: "*bold* $(touch x); 'q'; <script>".to_string(),
            self_path: "plain/path".to_string(),
        };
        let source = concat!(
            r"@STORE_ROOT@ @SELF@",
            r"\exec{echo @STORE_ROOT@}",
            r"\kernel{run(@STORE_ROOT@)}",
        );
        let trees = expand(source, &context);
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(
            trees.markdown,
            r"\*bold\* \$\(touch x\); 'q'; \<script\> plain/path"
        );
        assert_eq!(
            trees.bash,
            vec![r"echo '*bold* $(touch x); '\''q'\''; <script>'".to_string()]
        );
        assert_eq!(
            trees.jupyter,
            vec![r"run('*bold* $(touch x); \'q\'; <script>')".to_string()]
        );
    }

    #[test]
    fn shadowing_keeps_old_bindings_and_scopes_definitions() {
        let shadowed = concat!(
            r"\def{x}{outer}",
            r"\def{uses}{\var{x}}",
            r"\def{x}{inner}",
            r"\var{uses}/\var{x}",
        );
        let trees = expand(shadowed, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.markdown, "outer/inner");

        let nested = r"\def{outer}{\def{inner}{hidden}\var{inner}}\var{outer}";
        let trees = expand(nested, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.markdown, "hidden");

        let leaked = r"\def{outer}{\def{inner}{hidden}\var{inner}}\var{outer} \var{inner}";
        assert!(matches!(
            expand(leaked, &ExpandContext::default()),
            Err(ExpandError::UnboundVariable { .. })
        ));
    }

    #[test]
    fn rejects_unbound_variables_and_bases_before_plugins() {
        assert!(matches!(
            expand(r"\exec{echo \var{missing}}", &ExpandContext::default()),
            Err(ExpandError::UnboundVariable { .. })
        ));
        assert!(matches!(
            expand(r"\kernel{run(\var{missing})}", &ExpandContext::default()),
            Err(ExpandError::UnboundVariable { .. })
        ));
        assert!(matches!(
            expand(r"\base{unknown}", &ExpandContext::default()),
            Err(ExpandError::UnboundBase { .. })
        ));
    }

    #[test]
    fn rejects_self_and_mutual_cycles() {
        assert_eq!(
            expand(r"\def{loop}{\var{loop}}\var{loop}", &ExpandContext::default()),
            Err(ExpandError::CyclicDefinition {
                name: "loop".to_string()
            })
        );
        assert_eq!(
            expand(
                r"\def{outer}{\def{inner}{\var{outer}}\var{inner}}\var{outer}",
                &ExpandContext::default()
            ),
            Err(ExpandError::CyclicDefinition {
                name: "outer".to_string()
            })
        );
    }

    #[test]
    fn replaces_store_markers_per_plugin() {
        let context = ExpandContext {
            store_root: "/data/user/0/app/files/s/slot".to_string(),
            self_path: "/data/user/0/app/files/s/slot/bin/tool".to_string(),
        };
        let source = concat!(
            r"\def{path}{@SELF@}",
            r"root=@STORE_ROOT@ self=\base{SELF}",
            r"\exec{run @STORE_ROOT@ \var{path}}",
            r"\kernel{open(\base{SELF})}",
            r"\exec{run \var{path}}",
        );
        let trees = expand(source, &context);
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(
            trees.markdown,
            "root=/data/user/0/app/files/s/slot self=/data/user/0/app/files/s/slot/bin/tool"
        );
        assert_eq!(
            trees.bash,
            vec![
                "run '/data/user/0/app/files/s/slot' '/data/user/0/app/files/s/slot/bin/tool'"
                    .to_string(),
                "run '/data/user/0/app/files/s/slot/bin/tool'".to_string(),
            ]
        );
        assert_eq!(
            trees.jupyter,
            vec!["open('/data/user/0/app/files/s/slot/bin/tool')".to_string()]
        );
    }

    #[test]
    fn rejects_malformed_input() {
        assert!(matches!(
            expand(r"\def{broken}{\var{x}", &ExpandContext::default()),
            Err(ExpandError::UnterminatedDirective { .. })
        ));
        assert!(matches!(
            expand(r"\var{}", &ExpandContext::default()),
            Err(ExpandError::InvalidName { .. })
        ));
        assert!(matches!(
            expand("hello\0world", &ExpandContext::default()),
            Err(ExpandError::NulByte { .. })
        ));
        let context = ExpandContext {
            store_root: "/tmp/\0bad".to_string(),
            self_path: String::new(),
        };
        assert!(matches!(
            expand(r"text", &context),
            Err(ExpandError::NulValue { .. })
        ));
        assert_eq!(
            expand(r"\unknown{command} stays text", &ExpandContext::default()),
            Ok(CodeTrees {
                markdown: r"\unknown{command} stays text".to_string(),
                bash: Vec::new(),
                jupyter: Vec::new(),
                formals: Vec::new(),
                kernels: Vec::new(),
            })
        );
    }

    #[test]
    fn expands_marker_segments_and_hides_anchors() {
        let source = concat!(
            "#a Suzuri #b \\def(#a,#b, name: \"title\")\n",
            "#c #d \\var(#c,#d, name: \"title\")\n",
            "#e echo hi #f \\exec(#e,#f, name: \"cmd\")\n",
            "#g print(1) #h \\kernel(#g,#h, lang: \"python\", name: \"py\")\n",
            "#i Caption #j \\formal(#i,#j, \"Caption\")\n",
            "anchor #ad stays zero width",
        );
        let trees = expand(source, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.bash, vec!["echo hi".to_string()]);
        assert_eq!(trees.jupyter, vec!["print(1)".to_string()]);
        assert!(trees.markdown.contains("Suzuri"));
        assert!(trees.markdown.contains("Caption"));
        assert!(trees.markdown.contains("anchor  stays zero width"));
        assert!(!trees.markdown.contains("#a"));
        assert!(!trees.markdown.contains("#ad"));
        assert!(!trees.markdown.contains("echo hi"));
        assert!(!trees.markdown.contains("print(1)"));
        assert!(!trees.markdown.contains("\\def("));
    }

    #[test]
    fn marker_segments_shadow_reject_cycles_and_fail_closed() {
        let shadowed = concat!(
            "#a outer #b \\def(#a,#b, name: \"x\") ",
            "#c inner #d \\def(#c,#d, name: \"x\") ",
            "#e #f \\var(#e,#f, name: \"x\")",
        );
        let trees = expand(shadowed, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.markdown.trim(), "inner");

        let cyclic = "#a #x #y \\var(#x,#y, name: \"loop\") #b \\def(#a,#b, name: \"loop\")";
        assert_eq!(
            expand(cyclic, &ExpandContext::default()),
            Err(ExpandError::CyclicDefinition {
                name: "loop".to_string()
            })
        );
        assert!(matches!(
            expand(
                "#a #b \\var(#a,#b, name: \"missing\")",
                &ExpandContext::default()
            ),
            Err(ExpandError::UnboundVariable { .. })
        ));
        assert!(matches!(
            expand(
                "#a x #b \\base(#a,#b, \"unknown\")",
                &ExpandContext::default()
            ),
            Err(ExpandError::UnboundBase { .. })
        ));
        assert!(matches!(
            expand("#a x #b \\def(#a,#missing, name: \"x\")", &ExpandContext::default()),
            Err(ExpandError::Malformed { .. })
        ));
        assert!(matches!(
            expand(
                "#a x #b \\def(#a,#b, name: \"bad name\")",
                &ExpandContext::default()
            ),
            Err(ExpandError::InvalidName { .. })
        ));
        assert_eq!(
            expand(r"\#1 literal #1", &ExpandContext::default()),
            Ok(CodeTrees {
                markdown: r"\#1 literal ".to_string(),
                bash: Vec::new(),
                jupyter: Vec::new(),
                formals: Vec::new(),
                kernels: Vec::new(),
            })
        );
    }

    #[test]
    fn collects_formal_specs_for_derived_blocks() {
        let hash = "600fbe115bf9d2788c7aaffbd64ff762762c48bb017d53338496b945ffa0d4e3";
        let source = concat!(
            r"\def{who}{Mary} ",
            "#a \\var{who} sees Bob #b ",
            "\\formal(#a,#b, \"Mary sees Bob\", \"See(mary, bob)\", \"",
            "600fbe115bf9d2788c7aaffbd64ff762762c48bb017d53338496b945ffa0d4e3",
            "\", proof: \"p1\")\n",
            "#c short hash #d \\formal(#c,#d, \"C\", \"R\", \"abc\")",
        );
        let caption_start = source
            .find(r"\var{who} sees Bob")
            .expect("caption offset");
        let trees = expand(source, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.formals.len(), 2);
        let first = &trees.formals[0];
        assert_eq!(first.caption, "Mary sees Bob");
        assert_eq!(first.caption_start, caption_start);
        assert_eq!(first.spec.cnl, "Mary sees Bob");
        assert_eq!(first.spec.readback.as_deref(), Some("See(mary, bob)"));
        assert_eq!(first.spec.unf_hash.as_deref(), Some(hash));
        assert_eq!(first.spec.proof_id.as_deref(), Some("p1"));
        let second = &trees.formals[1];
        assert_eq!(second.caption, "short hash");
        assert_eq!(second.spec.readback.as_deref(), Some("R"));
        assert_eq!(second.spec.unf_hash, None);
        assert_eq!(second.spec.proof_id, None);
        assert!(trees.markdown.contains("Mary sees Bob"));
        assert!(!trees.markdown.contains("\\formal("));

        assert!(matches!(
            expand("#a Caption #b \\formal(#a,#b)", &ExpandContext::default()),
            Err(ExpandError::Malformed { .. })
        ));
    }

    #[test]
    fn collects_kernel_segments_for_derived_blocks() {
        let source = concat!(
            r"\def{name}{Suzuri} ",
            "#g print(\\var{name}) #h \\kernel(#g,#h, lang: \"python\")\n",
            r"\kernel{1 + 1}",
        );
        let first_end = source.find("\n").expect("first kernel line");
        let trees = expand(source, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.kernels.len(), 2);
        let first = &trees.kernels[0];
        assert_eq!(first.code, "print(Suzuri)");
        assert_eq!(first.lang.as_deref(), Some("python"));
        assert_eq!(first.block_end, first_end);
        let second = &trees.kernels[1];
        assert_eq!(second.code, "1 + 1");
        assert_eq!(second.lang, None);
        assert_eq!(second.block_end, source.len());
    }

    #[test]
    fn routes_expanded_trees_to_plugin_outputs() {
        let context = ExpandContext {
            store_root: "root $dir".to_string(),
            self_path: String::new(),
        };
        let source = concat!(r"\base{STORE_ROOT}", "\n", r"\exec{echo \base{STORE_ROOT}}");
        let Ok(trees) = expand(source, &context) else {
            panic!("expected expansion");
        };
        assert_eq!(trees.markdown_document(), "root \\$dir\n");
        assert_eq!(trees.bash_script(), "echo 'root $dir'\n");
        assert!(trees.kernels.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn dispatch_kernels_routes_to_bridge_and_skips_unchanged_blocks() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(".cache/suzuri-debug/mathed-dispatch-tests")
            .join(std::process::id().to_string());
        std::fs::create_dir_all(&base).expect("create dispatch test directory");
        let binary = base.join("kernel");
        std::fs::write(
            &binary,
            "#!/bin/sh\ncat >/dev/null\necho '{\"kind\":\"result\",\"text\":\"2\"}'\n",
        )
        .expect("write fake kernel");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
            .expect("make fake kernel executable");

        let source = r"\kernel{1 + 1}";
        let Ok(trees) = expand(source, &ExpandContext::default()) else {
            panic!("expected expansion");
        };
        let mut bridge = KernelBridge::with_binary(Some(binary));
        let mut submitted = std::collections::HashMap::new();
        let first = trees.dispatch_kernels(&mut bridge, &mut submitted, source.len());
        assert!(first.submitted);
        assert!(first.errors.is_empty());
        for _ in 0..200 {
            let changed = bridge.poll();
            if !changed.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            bridge.outputs().get(&source.len()).map(String::as_str),
            Some("result: 2")
        );
        let second = trees.dispatch_kernels(&mut bridge, &mut submitted, source.len());
        assert!(!second.submitted);
        assert_eq!(bridge.runs(), 1);

        let mut unavailable = KernelBridge::with_binary(None);
        let mut empty_submitted = std::collections::HashMap::new();
        let skipped = trees.dispatch_kernels(&mut unavailable, &mut empty_submitted, source.len());
        assert!(!skipped.submitted);
        assert!(skipped.errors.is_empty());
        assert!(empty_submitted.is_empty());

        if let Err(error) = std::fs::remove_dir_all(&base) {
            log::debug!("could not remove dispatch test directory: {error}");
        }
    }

    #[test]
    fn expands_a_thousand_substitutions() {
        let context = ExpandContext {
            store_root: "/data/user/0/app/files/s/slot".to_string(),
            self_path: "/data/user/0/app/files/s/slot/bin/tool".to_string(),
        };
        let mut source =
            String::from(r"\def{label}{Suzuri math}\def{block}{\var{label} terminal $a^2+b^2=c^2$}");
        for index in 0..1000 {
            source.push_str(r"\var{block} ");
            source.push_str(&index.to_string());
            source.push('\n');
        }
        source.push_str("\\exec{echo \\var{label}}\n\\kernel{print(\\var{label})}");

        let start = Instant::now();
        let trees = expand(&source, &context);
        let elapsed = start.elapsed();
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.markdown.matches("Suzuri math terminal").count(), 1000);
        assert_eq!(trees.bash, vec!["echo Suzuri math".to_string()]);
        assert_eq!(trees.jupyter, vec!["print(Suzuri math)".to_string()]);
        assert_eq!(trees.kernels.len(), 1);
        assert_eq!(trees.kernels[0].code, "print(Suzuri math)");
        eprintln!("1000 substitutions expanded in {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "expansion took {elapsed:?}"
        );
    }

    #[test]
    fn marker_span_stops_at_pair_end_or_next_marker() {
        let paired = "#a Suzuri #b \\def(#a,#b, name: \"title\")\n#c tail";
        let span = marker_span(paired, "a").expect("paired span");
        assert_eq!(paired.get(span).expect("span text"), " Suzuri ");
        let span = marker_span(paired, "b").expect("next-marker span");
        assert_eq!(
            paired.get(span).expect("span text"),
            " \\def(#a,#b, name: \"title\")\n"
        );
        let span = marker_span(paired, "c").expect("tail span");
        assert_eq!(paired.get(span).expect("span text"), " tail");
        assert_eq!(marker_span(paired, "missing"), None);
        assert_eq!(marker_span(paired, "a-b"), None);
        assert_eq!(marker_span("plain text", "a"), None);
    }

    #[test]
    fn marker_spans_lists_every_marker_in_document_order() {
        let document = "#sec Hello #tail";
        let spans = marker_spans(document);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].0, "sec");
        assert_eq!(document.get(spans[0].1.clone()).expect("span"), " Hello ");
        assert_eq!(spans[1].0, "tail");
        assert_eq!(document.get(spans[1].1.clone()).expect("span"), "");
        assert!(marker_spans("plain # not a marker").is_empty());
    }

    #[test]
    fn definition_directives_resolve_variables_in_another_block() {
        let document = concat!(
            r"\def{name}{Suzuri}",
            "\n\n> quote block\n\n",
            r"After \var{name}",
        );
        let directives = definition_directives(document);
        let Ok(directives) = directives else {
            panic!("expected directives, got {directives:?}");
        };
        let block = format!("{directives}After \\var{{name}}");
        let trees = expand(&block, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.markdown, "After Suzuri");

        let marker = concat!(
            "#a Suzuri #b \\def(#a,#b, name: \"title\")\n\n",
            "#c #d \\var(#c,#d, name: \"title\")",
        );
        let directives = definition_directives(marker);
        let Ok(directives) = directives else {
            panic!("expected marker directives, got {directives:?}");
        };
        let block = format!("{directives}#c #d \\var(#c,#d, name: \"title\")");
        let trees = expand(&block, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected marker expansion, got {trees:?}");
        };
        assert_eq!(trees.markdown.trim(), "Suzuri");
    }
}
