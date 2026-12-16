use super::{
    Argument, SegmentKind, StatementToken, find_closing_brace, is_valid_name, parse_marker,
    parse_statement, segment_kind, unquote,
};
use std::collections::BTreeMap;
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticDefinition {
    pub name: String,
    pub name_range: Option<Range<usize>>,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub range: Range<usize>,
    pub name: String,
    pub resolved: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineEntry {
    pub name: String,
    pub range: Range<usize>,
    pub uses: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceOp {
    pub range: Range<usize>,
    pub with: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameError {
    UnknownDefinition { index: usize },
    InvalidName { name: String },
    NameCollision { name: String },
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SemanticIndex {
    pub defs: Vec<SemanticDefinition>,
    pub occurrences: Vec<Occurrence>,
}

struct SegmentSpan {
    kind: SegmentKind,
    name: Option<String>,
    name_range: Option<Range<usize>>,
    body: Range<usize>,
    statement_end: usize,
}

struct MarkerSpan {
    id: String,
    range: Range<usize>,
}

impl SemanticIndex {
    pub fn build_index(source: &str) -> Self {
        let segments = collect_segments(source);
        let mut indexer = Indexer {
            text: source,
            segments,
            defs: Vec::new(),
            occurrences: Vec::new(),
        };
        let mut scope = Vec::new();
        indexer.scan(0..source.len(), &mut scope);
        indexer.occurrences.sort_by_key(|occurrence| occurrence.range.start);
        Self {
            defs: indexer.defs,
            occurrences: indexer.occurrences,
        }
    }

    pub fn definitions(&self) -> &[SemanticDefinition] {
        &self.defs
    }

    pub fn unresolved_occurrences(&self) -> Vec<Occurrence> {
        self.occurrences
            .iter()
            .filter(|occurrence| occurrence.resolved.is_none())
            .cloned()
            .collect()
    }

    pub fn use_count(&self, definition: usize) -> usize {
        self.occurrences
            .iter()
            .filter(|occurrence| occurrence.resolved == Some(definition))
            .count()
    }

    /// Definitions as outline entries, each with its use count.
    pub fn outline_entries(&self) -> Vec<OutlineEntry> {
        self.defs
            .iter()
            .enumerate()
            .filter_map(|(definition, item)| {
                let range = self.definition_location(definition)?;
                Some(OutlineEntry {
                    name: item.name.clone(),
                    range,
                    uses: self.use_count(definition),
                })
            })
            .collect()
    }

    /// Returns the definition a cursor at `offset` refers to, either on the
    /// definition's own name or on a resolved use.
    pub fn symbol_at(&self, offset: usize) -> Option<usize> {
        for (index, definition) in self.defs.iter().enumerate() {
            if definition
                .name_range
                .as_ref()
                .is_some_and(|range| range.contains(&offset))
            {
                return Some(index);
            }
        }
        self.occurrences
            .iter()
            .find(|occurrence| occurrence.range.contains(&offset))
            .and_then(|occurrence| occurrence.resolved)
    }

    /// Returns the location of a definition: its name when one was parsed,
    /// otherwise the whole body span.
    pub fn definition_location(&self, definition: usize) -> Option<Range<usize>> {
        let definition = self.defs.get(definition)?;
        Some(
            definition
                .name_range
                .clone()
                .unwrap_or_else(|| definition.span.clone()),
        )
    }

    /// Returns the definition name and every resolved use of it.
    pub fn occurrence_ranges(&self, definition: usize) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        if let Some(name_range) = self
            .defs
            .get(definition)
            .and_then(|definition| definition.name_range.clone())
        {
            ranges.push(name_range);
        }
        for occurrence in &self.occurrences {
            if occurrence.resolved == Some(definition) {
                ranges.push(occurrence.range.clone());
            }
        }
        ranges
    }

    pub fn plan_rename(
        &self,
        definition: usize,
        new_name: &str,
    ) -> Result<Vec<ReplaceOp>, RenameError> {
        let Some(target) = self.defs.get(definition) else {
            return Err(RenameError::UnknownDefinition { index: definition });
        };
        if !is_valid_name(new_name) {
            return Err(RenameError::InvalidName {
                name: new_name.to_string(),
            });
        }
        if self
            .defs
            .iter()
            .enumerate()
            .any(|(index, def)| index != definition && def.name == new_name)
        {
            return Err(RenameError::NameCollision {
                name: new_name.to_string(),
            });
        }
        let mut ops = Vec::new();
        if target.name != new_name
            && let Some(range) = target.name_range.clone()
        {
            ops.push(ReplaceOp {
                range,
                with: new_name.to_string(),
            });
        }
        for occurrence in &self.occurrences {
            if occurrence.resolved == Some(definition) {
                ops.push(ReplaceOp {
                    range: occurrence.range.clone(),
                    with: new_name.to_string(),
                });
            }
        }
        ops.sort_by_key(|op| op.range.start);
        Ok(ops)
    }
}

struct Indexer<'a> {
    text: &'a str,
    segments: BTreeMap<usize, SegmentSpan>,
    defs: Vec<SemanticDefinition>,
    occurrences: Vec<Occurrence>,
}

impl Indexer<'_> {
    fn scan(&mut self, range: Range<usize>, scope: &mut Vec<(String, usize)>) {
        let mut position = range.start;
        while position < range.end {
            if let Some(segment) = self.segments.get(&position) {
                let kind = segment.kind;
                let name = segment.name.clone();
                let name_range = segment.name_range.clone();
                let body = segment.body.clone();
                let statement_end = segment.statement_end.min(range.end);
                match kind {
                    SegmentKind::Definition => {
                        if let Some(name) = name {
                            let definition = self.push_definition(name.clone(), name_range, body.clone());
                            scope.push((name, definition));
                            let mut body_scope = scope.clone();
                            self.scan(body, &mut body_scope);
                            position = statement_end;
                            continue;
                        }
                    }
                    SegmentKind::Variable => {
                        if let (Some(name), Some(name_range)) = (name, name_range) {
                            let resolved = resolve(scope, &name);
                            self.occurrences.push(Occurrence {
                                range: name_range,
                                name,
                                resolved,
                            });
                        }
                        position = statement_end;
                        continue;
                    }
                    SegmentKind::Execution | SegmentKind::Kernel | SegmentKind::Formal => {
                        let mut body_scope = scope.clone();
                        self.scan(body, &mut body_scope);
                        position = statement_end;
                        continue;
                    }
                    SegmentKind::Base => {
                        position = statement_end;
                        continue;
                    }
                }
            }

            let rest = &self.text[position..range.end];
            if let Some(after) = rest.strip_prefix("\\def{") {
                if let Some(next) = self.scan_brace_definition(position, after, range.end, scope) {
                    position = next;
                    continue;
                }
            } else if let Some(after) = rest.strip_prefix("\\template{") {
                if let Some(next) = self.scan_brace_definition(position, after, range.end, scope) {
                    position = next;
                    continue;
                }
            } else if let Some(after) = rest.strip_prefix("\\var{") {
                if let Some(next) = self.scan_brace_variable(position, after, range.end, scope) {
                    position = next;
                    continue;
                }
            } else if rest.starts_with("\\exec{")
                || rest.starts_with("\\kernel{")
                || rest.starts_with("\\formal{")
            {
                if let Some(open_offset) = rest.find('{') {
                    let open = position + open_offset;
                    if let Ok(close) = find_closing_brace(self.text, open) {
                        let body_end = close.min(range.end);
                        if open < body_end {
                            let mut body_scope = scope.clone();
                            self.scan(open + 1..body_end, &mut body_scope);
                        }
                        position = (close + 1).min(range.end);
                        continue;
                    }
                }
            }

            let first = match rest.chars().next() {
                Some(character) => character,
                None => break,
            };
            if first == '\\' {
                if let Some(statement) = parse_statement(self.text, position) {
                    position = statement.range.end.min(range.end);
                    continue;
                }
                position += 1;
                if let Some(next) = rest.get(1..).and_then(|tail| tail.chars().next()) {
                    position += next.len_utf8();
                }
                continue;
            }
            if first == '$' {
                if let Some(next) = self.scan_math(position, range.end, scope) {
                    position = next;
                    continue;
                }
            }
            if first == '#' {
                if let Some(marker) = parse_marker(self.text, position) {
                    position = marker.range.end.min(range.end);
                    continue;
                }
            }
            position += first.len_utf8();
        }
    }

    fn push_definition(
        &mut self,
        name: String,
        name_range: Option<Range<usize>>,
        span: Range<usize>,
    ) -> usize {
        let index = self.defs.len();
        self.defs.push(SemanticDefinition {
            name,
            name_range,
            span,
        });
        index
    }

    fn scan_brace_definition(
        &mut self,
        position: usize,
        after: &str,
        end: usize,
        scope: &mut Vec<(String, usize)>,
    ) -> Option<usize> {
        let close_name = after.find('}')?;
        let name = after.get(..close_name)?;
        if !is_valid_name(name) {
            return None;
        }
        let prefix_len = self.text[position..].find('{')? + 1;
        let name_start = position + prefix_len;
        let name_range = name_start..name_start + name.len();
        let after_name_offset = close_name + 1;
        let after_name = after.get(after_name_offset..)?;
        if !after_name.starts_with('{') {
            return None;
        }
        let body_open = position + prefix_len + after_name_offset;
        let body_close = find_closing_brace(self.text, body_open).ok()?;
        if body_close + 1 > end {
            return None;
        }
        let body = body_open + 1..body_close;
        let definition = self.push_definition(name.to_string(), Some(name_range), body.clone());
        scope.push((name.to_string(), definition));
        let mut body_scope = scope.clone();
        self.scan(body, &mut body_scope);
        Some(body_close + 1)
    }

    fn scan_brace_variable(
        &mut self,
        position: usize,
        after: &str,
        end: usize,
        scope: &[(String, usize)],
    ) -> Option<usize> {
        let close_name = after.find('}')?;
        let name = after.get(..close_name)?;
        if !is_valid_name(name) {
            return None;
        }
        let prefix_len = self.text[position..].find('{')? + 1;
        let name_start = position + prefix_len;
        let next = name_start + name.len() + 1;
        if next > end {
            return None;
        }
        self.occurrences.push(Occurrence {
            range: name_start..name_start + name.len(),
            name: name.to_string(),
            resolved: resolve(scope, name),
        });
        Some(next)
    }

    fn scan_math(
        &mut self,
        start: usize,
        end: usize,
        scope: &[(String, usize)],
    ) -> Option<usize> {
        let rest = self.text.get(start..end)?;
        let double = rest.starts_with("$$");
        let delimiter = if double { "$$" } else { "$" };
        let content_start = start + delimiter.len();
        let mut cursor = content_start;
        let mut close = None;
        while cursor < end {
            let remaining = self.text.get(cursor..end)?;
            if remaining.starts_with('\\') {
                cursor += 1;
                if let Some(next) = self.text.get(cursor..end).and_then(|tail| tail.chars().next())
                {
                    cursor += next.len_utf8();
                }
                continue;
            }
            if remaining.starts_with(delimiter) {
                close = Some(cursor);
                break;
            }
            let next = remaining.chars().next()?;
            cursor += next.len_utf8();
        }
        let close = close?;
        self.scan_math_identifiers(content_start..close, scope);
        Some(close + delimiter.len())
    }

    fn scan_math_identifiers(&mut self, range: Range<usize>, scope: &[(String, usize)]) {
        let mut cursor = range.start;
        while cursor < range.end {
            let Some(remaining) = self.text.get(cursor..range.end) else {
                break;
            };
            let Some(character) = remaining.chars().next() else {
                break;
            };
            if character == '\\' {
                cursor += 1;
                if let Some(next) = self.text.get(cursor..range.end) {
                    let mut chars = next.chars();
                    match chars.next() {
                        Some(first) if first.is_ascii_alphabetic() => {
                            cursor += first.len_utf8();
                            for command_character in chars {
                                if command_character.is_ascii_alphanumeric() {
                                    cursor += command_character.len_utf8();
                                } else {
                                    break;
                                }
                            }
                        }
                        Some(other) => cursor += other.len_utf8(),
                        None => {}
                    }
                }
                continue;
            }
            if unicode_ident::is_xid_start(character) || character == '_' {
                let start = cursor;
                cursor += character.len_utf8();
                while cursor < range.end {
                    let Some(next) = self.text.get(cursor..range.end) else {
                        break;
                    };
                    let Some(next_character) = next.chars().next() else {
                        break;
                    };
                    if unicode_ident::is_xid_continue(next_character) || next_character == '_' {
                        cursor += next_character.len_utf8();
                    } else {
                        break;
                    }
                }
                let Some(name) = self.text.get(start..cursor) else {
                    continue;
                };
                self.occurrences.push(Occurrence {
                    range: start..cursor,
                    name: name.to_string(),
                    resolved: resolve(scope, name),
                });
                continue;
            }
            cursor += character.len_utf8();
        }
    }
}

fn resolve(scope: &[(String, usize)], name: &str) -> Option<usize> {
    scope
        .iter()
        .rev()
        .find(|(bound, _)| bound == name)
        .map(|(_, definition)| *definition)
}

fn collect_segments(text: &str) -> BTreeMap<usize, SegmentSpan> {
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
                    markers.push(MarkerSpan {
                        id: marker.id,
                        range: marker.range,
                    });
                } else {
                    at += 1;
                }
            }
            byte => at += utf8_len(byte),
        }
    }

    let mut first_marker_by_id: BTreeMap<String, &MarkerSpan> = BTreeMap::new();
    for marker in &markers {
        first_marker_by_id
            .entry(marker.id.clone())
            .or_insert(marker);
    }

    let mut segments = BTreeMap::new();
    for statement in &statements {
        let Some(kind) = segment_kind(&statement.name) else {
            continue;
        };
        let [Argument::Marker(start_id), Argument::Marker(end_id), extras @ ..] =
            statement.args.as_slice()
        else {
            continue;
        };
        let (Some(start_marker), Some(end_marker)) = (
            first_marker_by_id.get(start_id),
            first_marker_by_id.get(end_id),
        ) else {
            continue;
        };
        if start_marker.range.end > end_marker.range.start {
            continue;
        }
        let body = start_marker.range.end..end_marker.range.start;
        if text.get(body.clone()).is_none() {
            continue;
        }
        let (name, name_range) = match kind {
            SegmentKind::Definition | SegmentKind::Variable => {
                match segment_name(text, statement, extras, body.clone()) {
                    Some((name, range)) => (Some(name), Some(range)),
                    None => (None, None),
                }
            }
            _ => (None, None),
        };
        segments.insert(
            start_marker.range.start,
            SegmentSpan {
                kind,
                name,
                name_range,
                body,
                statement_end: statement.range.end,
            },
        );
    }
    segments
}

fn segment_name(
    text: &str,
    statement: &StatementToken,
    extras: &[Argument],
    body: Range<usize>,
) -> Option<(String, Range<usize>)> {
    let arg_ranges = &statement.arg_ranges;
    for (extra_index, extra) in extras.iter().enumerate() {
        let Argument::Literal(literal) = extra else {
            continue;
        };
        let range = arg_ranges.get(extra_index + 2)?;
        if literal.trim().starts_with("name:") {
            let colon = text.get(range.clone())?.find(':')?;
            let value_start = range.start + colon + 1;
            let (value, value_range) = literal_value_range(text, value_start..range.end)?;
            return Some((value, value_range));
        }
    }
    for (extra_index, extra) in extras.iter().enumerate() {
        let Argument::Literal(literal) = extra else {
            continue;
        };
        if literal.contains(':') {
            continue;
        }
        let range = arg_ranges.get(extra_index + 2)?;
        let (value, value_range) = literal_value_range(text, range.clone())?;
        return Some((value, value_range));
    }
    let body_text = text.get(body.clone())?;
    let trimmed = body_text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let leading = body_text.len() - body_text.trim_start().len();
    let start = body.start + leading;
    Some((trimmed.to_string(), start..start + trimmed.len()))
}

fn literal_value_range(text: &str, range: Range<usize>) -> Option<(String, Range<usize>)> {
    let slice = text.get(range.clone())?;
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return None;
    }
    let leading = slice.len() - slice.trim_start().len();
    let start = range.start + leading;
    let quoted = trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')));
    let (inner, quote_offset) = if quoted {
        (&trimmed[1..trimmed.len() - 1], 1)
    } else {
        (trimmed, 0)
    };
    Some((
        unquote(trimmed),
        start + quote_offset..start + quote_offset + inner.len(),
    ))
}

fn utf8_len(first_byte: u8) -> usize {
    match first_byte {
        byte if byte < 0x80 => 1,
        byte if byte >= 0xF0 => 4,
        byte if byte >= 0xE0 => 3,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_definitions_and_resolves_uses() {
        let source = concat!(
            r"\def{name}{Suzuri}",
            r"\def{greeting}{Hello \var{name}}",
            r"\var{greeting}",
            r"\var{missing}",
        );
        let index = SemanticIndex::build_index(source);
        assert_eq!(index.defs.len(), 2);
        assert_eq!(index.defs[0].name, "name");
        assert_eq!(index.defs[1].name, "greeting");
        assert_eq!(index.use_count(0), 1);
        assert_eq!(index.use_count(1), 1);
        let unresolved = index.unresolved_occurrences();
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0].name, "missing");
    }

    #[test]
    fn scans_math_identifiers_with_unicode_xid() {
        let source = concat!(r"\def{α}{a}", r"$α + β$");
        let index = SemanticIndex::build_index(source);
        assert_eq!(index.defs.len(), 1);
        let names: Vec<&str> = index
            .occurrences
            .iter()
            .map(|occurrence| occurrence.name.as_str())
            .collect();
        assert_eq!(names, vec!["α", "β"]);
        assert_eq!(index.occurrences[0].resolved, Some(0));
        assert_eq!(index.occurrences[1].resolved, None);
    }

    #[test]
    fn resolves_marker_segments_and_shadowing() {
        let source = concat!(
            r#"#a outer #b \def(#a,#b, name: "x") "#,
            r#"#c #d \var(#c,#d, name: "x")"#,
        );
        let index = SemanticIndex::build_index(source);
        assert_eq!(index.defs.len(), 1);
        assert_eq!(index.defs[0].name, "x");
        assert_eq!(index.use_count(0), 1);
    }

    #[test]
    fn plan_rename_rewrites_definition_and_uses() {
        let source = concat!(r"\def{name}{Suzuri}", r"\var{name}");
        let index = SemanticIndex::build_index(source);
        let ops = index.plan_rename(0, "title").expect("valid rename");
        assert_eq!(ops.len(), 2);
        let mut renamed = source.to_string();
        for op in ops.iter().rev() {
            renamed.replace_range(op.range.clone(), &op.with);
        }
        assert_eq!(renamed, concat!(r"\def{title}{Suzuri}", r"\var{title}"));
    }

    #[test]
    fn plan_rename_fails_closed_for_invalid_or_colliding_names() {
        let source = concat!(r"\def{one}{1}", r"\def{two}{2}");
        let index = SemanticIndex::build_index(source);
        assert_eq!(
            index.plan_rename(0, "bad name"),
            Err(RenameError::InvalidName {
                name: "bad name".to_string()
            })
        );
        assert_eq!(
            index.plan_rename(0, "two"),
            Err(RenameError::NameCollision {
                name: "two".to_string()
            })
        );
        assert_eq!(
            index.plan_rename(9, "ok"),
            Err(RenameError::UnknownDefinition { index: 9 })
        );
    }
}
