//! Cross-reference targets and references for pandoc-crossref-style labels:
//! `$$…$$ {#eq:x}`, figure fences with `id=fig:x`, headings `{#sec:x}`, and
//! table captions `{#tbl:x}`.

use std::ops::Range;

use crate::bibliography::citation_keys_in;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossRefKind {
    Equation,
    Figure,
    Section,
    Table,
}

impl CrossRefKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CrossRefKind::Equation => "eq",
            CrossRefKind::Figure => "fig",
            CrossRefKind::Section => "sec",
            CrossRefKind::Table => "tbl",
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            CrossRefKind::Equation => "eq:",
            CrossRefKind::Figure => "fig:",
            CrossRefKind::Section => "sec:",
            CrossRefKind::Table => "tbl:",
        }
    }
}

/// Whether `key` uses a cross-reference prefix. Such keys never resolve as
/// citations, even when a hand-written `.bib` file has an entry with the same
/// colon-containing key.
pub fn is_cross_ref_key(key: &str) -> bool {
    kind_for_key(key).is_some()
}

fn kind_for_key(key: &str) -> Option<CrossRefKind> {
    match key.split_once(':')?.0 {
        "eq" => Some(CrossRefKind::Equation),
        "fig" => Some(CrossRefKind::Figure),
        "sec" => Some(CrossRefKind::Section),
        "tbl" => Some(CrossRefKind::Table),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrossRefTarget {
    pub kind: CrossRefKind,
    /// Full key with its prefix, such as `eq:one`.
    pub key: String,
    /// 1-based number within its kind, in document order.
    pub number: usize,
    /// Range of the target in the source (formula, fence line, heading, or
    /// caption).
    pub range: Range<usize>,
    /// Range of the label attribute itself.
    pub label_range: Range<usize>,
}

impl CrossRefTarget {
    pub fn label(&self) -> String {
        match self.kind {
            CrossRefKind::Equation => format!("Eq. ({})", self.number),
            CrossRefKind::Figure => format!("Fig. {}", self.number),
            CrossRefKind::Section => format!("Sec. {}", self.number),
            CrossRefKind::Table => format!("Table {}", self.number),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrossRefOccurrence {
    pub key: String,
    pub range: Range<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrossRefIndex {
    pub targets: Vec<CrossRefTarget>,
    pub unresolved: Vec<CrossRefOccurrence>,
    pub duplicates: Vec<CrossRefOccurrence>,
}

impl CrossRefIndex {
    pub fn target(&self, key: &str) -> Option<&CrossRefTarget> {
        self.targets.iter().find(|target| target.key == key)
    }
}

/// Scans a markdown source for cross-reference targets and checks every
/// `[@kind:key]` reference against them.
pub fn build_index(source: &str) -> CrossRefIndex {
    let mut targets: Vec<CrossRefTarget> = Vec::new();
    let mut duplicates = Vec::new();
    let mut counts = [0usize; 4];

    let mut add_target = |kind: CrossRefKind,
                          key: String,
                          range: Range<usize>,
                          label_range: Range<usize>,
                          duplicates: &mut Vec<CrossRefOccurrence>| {
        if targets.iter().any(|target| target.key == key) {
            duplicates.push(CrossRefOccurrence {
                key,
                range: label_range,
            });
            return;
        }
        let slot = match kind {
            CrossRefKind::Equation => 0,
            CrossRefKind::Figure => 1,
            CrossRefKind::Section => 2,
            CrossRefKind::Table => 3,
        };
        counts[slot] += 1;
        let number = counts[slot];
        targets.push(CrossRefTarget {
            kind,
            key,
            number,
            range,
            label_range,
        });
    };

    let (skipped, figures) = scan_fences(source);
    for figure in figures {
        if let Some((key, label_range)) = figure.id {
            if key.starts_with("fig:") {
                add_target(
                    CrossRefKind::Figure,
                    key,
                    figure.line_range,
                    label_range,
                    &mut duplicates,
                );
            }
        }
    }

    for span in scan_display_math(source, &skipped) {
        let mut attribute_start = span.end;
        while attribute_start < source.len()
            && matches!(
                source.as_bytes().get(attribute_start),
                Some(b' ' | b'\t')
            )
        {
            attribute_start += 1;
        }
        if let Some((key, label_range)) = parse_attribute(source, attribute_start)
            && key.starts_with("eq:")
        {
            add_target(
                CrossRefKind::Equation,
                key,
                span.start..span.end,
                label_range,
                &mut duplicates,
            );
        }
    }

    let mut offset = 0usize;
    for line in source.split_inclusive('\n') {
        let line_range = offset..offset + line.len();
        let trimmed = line.trim_start();
        if !in_skipped(offset, &skipped) {
            if is_heading(trimmed) {
                if let Some((key, label_range)) = trailing_attribute(source, line, offset)
                    && key.starts_with("sec:")
                {
                    add_target(
                        CrossRefKind::Section,
                        key,
                        line_range,
                        label_range,
                        &mut duplicates,
                    );
                }
            } else if trimmed.starts_with(':')
                || (trimmed.starts_with("{#tbl:") && line.trim_end().ends_with('}'))
            {
                if let Some((key, label_range)) = trailing_attribute(source, line, offset)
                    && key.starts_with("tbl:")
                {
                    add_target(
                        CrossRefKind::Table,
                        key,
                        line_range,
                        label_range,
                        &mut duplicates,
                    );
                }
            }
        }
        offset += line.len();
    }

    let mut unresolved = Vec::new();
    for (range, key) in citation_keys_in(source) {
        if is_cross_ref_key(&key) && !targets.iter().any(|target| target.key == key.as_ref()) {
            unresolved.push(CrossRefOccurrence {
                key: key.to_string(),
                range,
            });
        }
    }

    targets.sort_by_key(|target| target.range.start);
    CrossRefIndex {
        targets,
        unresolved,
        duplicates,
    }
}

fn is_heading(trimmed: &str) -> bool {
    let hashes = trimmed.chars().take_while(|character| *character == '#').count();
    (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ')
}

fn in_skipped(offset: usize, skipped: &[Range<usize>]) -> bool {
    skipped.iter().any(|range| range.contains(&offset))
}

/// Parses `{#label ...}` at `start` and returns the label and its range
/// including the braces.
fn parse_attribute(source: &str, start: usize) -> Option<(String, Range<usize>)> {
    let rest = source.get(start..)?;
    let rest = rest.strip_prefix("{#")?;
    let end = rest.find(|character: char| character == '}' || character.is_whitespace())?;
    let label = &rest[..end];
    if label.is_empty() {
        return None;
    }
    let close = source[start..].find('}')? + start;
    Some((label.to_string(), start..close + 1))
}

fn trailing_attribute(
    source: &str,
    line: &str,
    line_start: usize,
) -> Option<(String, Range<usize>)> {
    let trimmed_end = line.trim_end();
    let brace = trimmed_end.rfind("{#")?;
    let absolute_start = line_start + brace;
    let rest = source
        .get(absolute_start..line_start + trimmed_end.len())?
        .strip_prefix("{#")?;
    let end = rest
        .find(|character: char| character == '}' || character.is_whitespace())?;
    let label = &rest[..end];
    if label.is_empty() || !rest[end..].starts_with('}') {
        return None;
    }
    Some((
        label.to_string(),
        absolute_start..absolute_start + 2 + end + 1,
    ))
}

struct FenceFigure {
    line_range: Range<usize>,
    id: Option<(String, Range<usize>)>,
}

/// Fenced code block ranges to skip, plus figure fences that carry an `id`.
fn scan_fences(source: &str) -> (Vec<Range<usize>>, Vec<FenceFigure>) {
    let mut skipped = Vec::new();
    let mut figures = Vec::new();
    let mut fence: Option<(char, usize, usize)> = None;
    let mut offset = 0usize;
    for line in source.split_inclusive('\n') {
        let line_end = offset + line.len();
        if let Some((marker, count, start)) = fence {
            if closes_fence(line, marker, count) {
                skipped.push(start..line_end);
                fence = None;
            }
        } else if let Some((marker, count, info, info_offset)) = fence_opener(line) {
            fence = Some((marker, count, offset));
            let name_end = info.find(char::is_whitespace).unwrap_or(info.len());
            if &info[..name_end] == "figure" {
                let id = figure_id_option(info, offset + info_offset);
                if id.is_some() {
                    figures.push(FenceFigure {
                        line_range: offset..line_end,
                        id,
                    });
                }
            }
        }
        offset = line_end;
    }
    if let Some((_, _, start)) = fence {
        skipped.push(start..source.len());
    }
    (skipped, figures)
}

fn figure_id_option(info: &str, info_start: usize) -> Option<(String, Range<usize>)> {
    let trimmed = info.trim_start();
    let name_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    if &trimmed[..name_end] != "figure" {
        return None;
    }
    let rest = &trimmed[name_end..];
    let rest_offset = info_start + (info.len() - trimmed.len()) + name_end;
    let mut key_start = 0usize;
    let mut equals_at: Option<usize> = None;
    let mut in_quote = false;
    let bytes = rest.as_bytes();
    let mut options = Vec::new();
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'"' => in_quote = !in_quote,
            b'=' if !in_quote && equals_at.is_none() => equals_at = Some(index),
            b' ' | b'\t' if !in_quote => {
                if let Some(equals) = equals_at.take() {
                    options.push((key_start, equals, equals + 1, index));
                }
                key_start = index + 1;
            }
            _ => {}
        }
    }
    if let Some(equals) = equals_at {
        options.push((key_start, equals, equals + 1, bytes.len()));
    }
    for (key_start, equals, value_start, value_end) in options {
        if &rest[key_start..equals] == "id" {
            let raw = &rest[value_start..value_end];
            let (value, trimmed_start) = match raw.strip_prefix('"') {
                Some(quoted) => {
                    let unquoted = quoted.strip_suffix('"')?;
                    (unquoted, value_start + 1)
                }
                None => (raw, value_start),
            };
            if value.is_empty() {
                return None;
            }
            let absolute_start = rest_offset + trimmed_start;
            let absolute_end = absolute_start + value.len();
            return Some((value.to_string(), absolute_start..absolute_end));
        }
    }
    None
}

fn fence_opener(line: &str) -> Option<(char, usize, &str, usize)> {
    let trimmed = line.trim_start();
    let leading = line.len() - trimmed.len();
    let marker = trimmed.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let count = trimmed
        .chars()
        .take_while(|character| *character == marker)
        .count();
    if count < 3 {
        return None;
    }
    let after = &trimmed[count..];
    let info = after.trim_start();
    let info = &info[..info.trim_end().len()];
    let info_offset = leading + count + (after.len() - info.len());
    Some((marker, count, info, info_offset))
}

fn closes_fence(line: &str, marker: char, count: usize) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= count && trimmed.chars().all(|character| character == marker)
}

/// Display math spans (`$$…$$`) outside fenced code blocks.
fn scan_display_math(source: &str, skipped: &[Range<usize>]) -> Vec<Range<usize>> {
    let bytes = source.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0usize;
    while index + 1 < bytes.len() {
        if in_skipped(index, skipped) {
            if let Some(range) = skipped.iter().find(|range| range.contains(&index)) {
                index = range.end;
                continue;
            }
        }
        if bytes[index] == b'\\' {
            index += 2;
            continue;
        }
        if bytes[index] == b'$' && bytes[index + 1] == b'$' {
            let start = index;
            let mut cursor = index + 2;
            let mut closed = None;
            while cursor + 1 < bytes.len() {
                if bytes[cursor] == b'\\' {
                    cursor += 2;
                    continue;
                }
                if bytes[cursor] == b'$' && bytes[cursor + 1] == b'$' {
                    closed = Some(cursor + 2);
                    break;
                }
                cursor += 1;
            }
            match closed {
                Some(end) => {
                    spans.push(start..end);
                    index = end;
                }
                None => break,
            }
            continue;
        }
        index += 1;
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_targets_and_numbers_them_per_kind() {
        let source = "\
# Methods {#sec:methods}

$$a = b$$ {#eq:first}

$$c = d$$ {#eq:second}

```figure id=\"fig:plot\" kind=pty launch=\"top\" w=320 h=200
```

: Ratios {#tbl:ratios}

See [@eq:second], [@fig:plot], [@sec:methods], and [@tbl:ratios].
";
        let index = build_index(source);
        assert!(index.unresolved.is_empty(), "{:?}", index.unresolved);
        assert_eq!(index.targets.len(), 5);
        let labels: Vec<(String, String)> = index
            .targets
            .iter()
            .map(|target| (target.key.clone(), target.label()))
            .collect();
        assert!(labels.contains(&("sec:methods".to_string(), "Sec. 1".to_string())));
        assert!(labels.contains(&("eq:first".to_string(), "Eq. (1)".to_string())));
        assert!(labels.contains(&("eq:second".to_string(), "Eq. (2)".to_string())));
        assert!(labels.contains(&("fig:plot".to_string(), "Fig. 1".to_string())));
        assert!(labels.contains(&("tbl:ratios".to_string(), "Table 1".to_string())));
        let target = index.target("eq:second").expect("second equation target");
        assert_eq!(&source[target.range.clone()], "$$c = d$$");
        assert_eq!(&source[target.label_range.clone()], "{#eq:second}");
    }

    #[test]
    fn reports_unresolved_refs_and_duplicate_targets() {
        let source = "\
$$a$$ {#eq:one}
$$b$$ {#eq:one}
See [@eq:missing] and [@eq:one].
";
        let index = build_index(source);
        assert_eq!(index.targets.len(), 1);
        assert_eq!(index.duplicates.len(), 1);
        assert_eq!(index.unresolved.len(), 1);
        assert_eq!(index.unresolved[0].key, "eq:missing");
        assert!(is_cross_ref_key("eq:missing"));
        assert!(!is_cross_ref_key("smith2020"));
    }

    #[test]
    fn ignores_labels_inside_fenced_code() {
        let source = "\
```markdown
$$x$$ {#eq:inside}
# Heading {#sec:inside}
```
See [@eq:inside].
";
        let index = build_index(source);
        assert!(index.targets.is_empty());
        assert_eq!(index.unresolved.len(), 1);
    }
}
