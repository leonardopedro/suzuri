//! Tier-0 numbered citation labels and cross-reference labels.
//!
//! `mathed_code_tree::map_references` maps `\cite(#s,#e)` document references,
//! `\cite("key", ...)` bibliography cites, and `\ref(#id)`/`\ref(#s,#f)`
//! cross-references onto the shared reference grammar. Citations are numbered
//! in document order, one number for a document reference and one per key,
//! matching the mathed reference numbering. A resolved cross-reference shows
//! its target marker id. The view paints the label in place of the hidden
//! statement and reveals the raw statement when the cursor touches it.

use std::ops::Range;

use mathed_code_tree::map_references;

/// One `\bibliography(...)` statement that supplies a bibliography source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BibliographyLabel {
    /// Byte range of the `\bibliography(...)` statement.
    pub source: Range<usize>,
    /// Named bibliography label, when declared.
    pub label: Option<String>,
    /// Byte range between the two markers that hold the entries.
    pub body: Range<usize>,
    /// Bibliography format (`format: "..."`), when declared.
    pub format: Option<String>,
    /// Citation style (`style: "..."`), when declared.
    pub style: Option<String>,
}

impl BibliographyLabel {
    /// The visible label: `[bibliography: refs]` or `[bibliography]`.
    pub fn text(&self) -> String {
        match self.label.as_deref() {
            Some(label) => format!("[bibliography: {label}]"),
            None => "[bibliography]".to_string(),
        }
    }
}

/// One numbered `\cite(...)` statement in the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CitationLabel {
    /// Byte range of the `\cite(...)` statement.
    pub source: Range<usize>,
    /// Sequential numbers assigned to the citation, starting at 1.
    pub numbers: Vec<u64>,
    /// Bibliography keys for a key cite; empty for a document reference.
    pub keys: Vec<String>,
    /// Byte range between the two markers for a resolved document reference.
    pub document_span: Option<Range<usize>>,
    /// Named bibliography source (`bib: "..."`), when declared.
    pub bibliography: Option<String>,
    /// Named citation style (`style: "..."`), when declared.
    pub style: Option<String>,
    /// Keys that no inline bibliography in the document defines.
    pub missing_keys: Vec<String>,
    /// False when a document reference is dangling or a key is missing from
    /// an inline bibliography.
    pub resolved: bool,
}

impl CitationLabel {
    /// The visible label: `[N]` or `[N1, N2, ...]`.
    pub fn text(&self) -> String {
        let numbers: Vec<String> = self.numbers.iter().map(u64::to_string).collect();
        format!("[{}]", numbers.join(", "))
    }
}

/// One `\ref(...)` cross-reference statement in the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReferenceLabel {
    /// Byte range of the `\ref(...)` statement.
    pub source: Range<usize>,
    /// Target marker id, or `start..end` for a two-marker span.
    pub target: String,
    /// Resolved target range; `None` when a marker is missing or out of order.
    pub target_range: Option<Range<usize>>,
}

impl ReferenceLabel {
    /// The visible label: `#id` or `#start..end`.
    pub fn text(&self) -> String {
        format!("#{}", self.target)
    }
}

/// Numbered citation labels for every `\cite(...)` statement in `text`, in
/// document order.
pub fn citation_labels(text: &str) -> Vec<CitationLabel> {
    if !text.contains("\\cite") && !text.contains("\\citation") {
        return Vec::new();
    }
    let map = map_references(text);
    let has_inline_bibliography = !map.bibliographies.is_empty();
    let mut inline_keys = Vec::new();
    for bibliography in &map.bibliographies {
        if let Some(body) = text.get(bibliography.body.clone()) {
            inline_keys.extend(bibliography_body_keys(body, bibliography.format.as_deref()));
        }
    }
    let mut next = 1u64;
    let mut labels = Vec::with_capacity(map.cites.len());
    for cite in map.cites {
        let count = if cite.keys.is_empty() {
            1
        } else {
            cite.keys.len()
        };
        let numbers: Vec<u64> = (next..next + count as u64).collect();
        next += count as u64;
        let keys: Vec<String> = cite.keys.into_iter().map(|key| key.key).collect();
        let missing_keys: Vec<String> = if has_inline_bibliography && !keys.is_empty() {
            keys.iter()
                .filter(|key| !inline_keys.iter().any(|known| known == *key))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let dangling_document = keys.is_empty() && cite.document_span.is_none();
        labels.push(CitationLabel {
            source: cite.range,
            numbers,
            keys,
            document_span: cite.document_span,
            bibliography: cite.bib,
            style: cite.style,
            resolved: missing_keys.is_empty() && !dangling_document,
            missing_keys,
        });
    }
    labels
}

/// Entry keys from an inline bibliography body. BibTeX entries start with
/// `@type{key,` or `@type(key,`; YAML (hayagriva) entries are top-level
/// `key:` lines.
fn bibliography_body_keys(body: &str, format: Option<&str>) -> Vec<String> {
    match format.unwrap_or("bibtex") {
        "yaml" => body
            .lines()
            .filter(|line| !line.starts_with(char::is_whitespace))
            .filter_map(|line| {
                let line = line.trim();
                if line.starts_with('#') || line.starts_with('-') || line == "---" {
                    return None;
                }
                let (key, _) = line.split_once(':')?;
                let key = key.trim();
                (!key.is_empty() && !key.contains(char::is_whitespace)).then(|| key.to_string())
            })
            .collect(),
        _ => {
            let mut keys = Vec::new();
            let bytes = body.as_bytes();
            let mut at = 0usize;
            while at < bytes.len() {
                if bytes[at] != b'@' {
                    at += 1;
                    continue;
                }
                let mut cursor = at + 1;
                while bytes.get(cursor).is_some_and(u8::is_ascii_alphabetic) {
                    cursor += 1;
                }
                let Some(&open) = bytes.get(cursor) else {
                    break;
                };
                if open != b'{' && open != b'(' {
                    at = cursor;
                    continue;
                }
                cursor += 1;
                let key_start = cursor;
                while bytes
                    .get(cursor)
                    .is_some_and(|byte| *byte != b',' && *byte != b'}' && *byte != b')' && !byte.is_ascii_whitespace())
                {
                    cursor += 1;
                }
                if let Some(key) = body.get(key_start..cursor) {
                    if !key.is_empty() {
                        keys.push(key.to_string());
                    }
                }
                at = cursor.max(at + 1);
            }
            keys
        }
    }
}

/// Bibliography labels for every `\bibliography(...)` statement in `text`, in
/// document order.
pub fn bibliography_labels(text: &str) -> Vec<BibliographyLabel> {
    if !text.contains("\\bibliography") && !text.contains("\\refs") {
        return Vec::new();
    }
    let map = map_references(text);
    map.bibliographies
        .into_iter()
        .map(|statement| BibliographyLabel {
            source: statement.range,
            label: statement.label,
            body: statement.body,
            format: statement.format,
            style: statement.style,
        })
        .collect()
}

/// Cross-reference labels for every `\ref(...)` statement in `text`, in
/// document order. Unresolved targets keep `target_range: None` so callers
/// can leave the raw statement visible.
pub fn reference_labels(text: &str) -> Vec<ReferenceLabel> {
    if !text.contains("\\ref") && !text.contains("\\reference") {
        return Vec::new();
    }
    let map = map_references(text);
    map.refs
        .into_iter()
        .map(|statement| ReferenceLabel {
            source: statement.range,
            target: statement.target,
            target_range: statement.target_range,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citation_labels_number_document_and_key_cites_in_order() {
        let text = "#s claim #e \\cite(#s,#e) and \\cite(\"one\", \"kwan:2014\", bib: \"refs\", style: \"apa\")";
        let labels = citation_labels(text);
        assert_eq!(labels.len(), 2);
        assert_eq!(labels[0].numbers, vec![1]);
        assert_eq!(labels[0].text(), "[1]");
        assert!(labels[0].keys.is_empty());
        assert_eq!(
            labels[0]
                .document_span
                .clone()
                .and_then(|span| text.get(span))
                .map(str::to_string),
            Some(" claim ".to_string())
        );
        assert_eq!(labels[1].numbers, vec![2, 3]);
        assert_eq!(labels[1].text(), "[2, 3]");
        assert_eq!(labels[1].keys, vec!["one", "kwan:2014"]);
        assert_eq!(labels[1].bibliography.as_deref(), Some("refs"));
        assert_eq!(labels[1].style.as_deref(), Some("apa"));
        // With no inline bibliography present, key resolution is unknown and
        // the cite stays resolved.
        assert!(labels[1].resolved);
        assert!(labels[1].missing_keys.is_empty());

        let start = text.find("\\cite").expect("first cite");
        assert_eq!(labels[0].source.start, start);
        assert!(labels[0].source.end <= labels[1].source.start);
    }

    #[test]
    fn dangling_document_cite_still_takes_one_number() {
        let text = "\\cite(#missing,#other) then \\cite(\"one\")";
        let labels = citation_labels(text);
        assert_eq!(labels.len(), 2);
        assert_eq!(labels[0].numbers, vec![1]);
        assert!(labels[0].document_span.is_none());
        assert_eq!(labels[0].text(), "[1]");
        assert!(!labels[0].resolved);
        assert_eq!(labels[1].numbers, vec![2]);
        assert!(labels[1].resolved);
    }

    #[test]
    fn citations_resolve_against_inline_bibliography_keys() {
        let bibtex = "#s@article{known, title={K}}#e\n\\bibliography(#s,#e, refs)\n\\cite(#s,#e) \\cite(\"known\") \\cite(\"unknown\")";
        let labels = citation_labels(bibtex);
        assert_eq!(labels.len(), 3);
        assert!(labels[0].resolved);
        assert!(labels[1].resolved);
        assert!(!labels[2].resolved);
        assert_eq!(labels[2].missing_keys, vec!["unknown"]);

        let yaml = "#s\nknuth:\n  type: book\nother:\n  type: article\n#e\n\\bibliography(#s,#e, refs, format: \"yaml\")\n\\cite(\"knuth\") \\cite(\"other\", \"gone\")";
        let labels = citation_labels(yaml);
        assert_eq!(labels.len(), 2);
        assert!(labels[0].resolved);
        assert!(!labels[1].resolved);
        assert_eq!(labels[1].missing_keys, vec!["gone"]);
    }

    #[test]
    fn prose_without_cites_has_no_labels() {
        assert!(citation_labels("plain text and $x$ math").is_empty());
        assert!(reference_labels("plain text and $x$ math").is_empty());
        assert!(bibliography_labels("plain text and $x$ math").is_empty());
    }

    #[test]
    fn bibliography_labels_map_statement_body_and_options() {
        let text = "#s@article{inline2021, title={Inline}}#e\n\\bibliography(#s,#e, refs, format: \"bibtex\", style: \"apa\")\n\\bibliography(#s,#e)";
        let labels = bibliography_labels(text);
        assert_eq!(labels.len(), 2);
        assert_eq!(labels[0].label.as_deref(), Some("refs"));
        assert_eq!(labels[0].text(), "[bibliography: refs]");
        assert_eq!(labels[0].format.as_deref(), Some("bibtex"));
        assert_eq!(labels[0].style.as_deref(), Some("apa"));
        assert_eq!(
            text.get(labels[0].body.clone()),
            Some("@article{inline2021, title={Inline}}")
        );
        assert_eq!(
            text.get(labels[0].source.clone()),
            Some("\\bibliography(#s,#e, refs, format: \"bibtex\", style: \"apa\")")
        );
        assert_eq!(labels[1].label, None);
        assert_eq!(labels[1].text(), "[bibliography]");
    }

    #[test]
    fn reference_labels_resolve_marker_targets_and_keep_dangling_ones() {
        let text = "#here note #start span #stop\n\\ref(#here) \\ref(#missing) \\ref(#start,#stop)";
        let labels = reference_labels(text);
        assert_eq!(labels.len(), 3);
        assert_eq!(labels[0].target, "here");
        assert_eq!(labels[0].text(), "#here");
        assert!(labels[0].target_range.is_some());
        assert_eq!(labels[1].target, "missing");
        assert!(labels[1].target_range.is_none());
        assert_eq!(labels[2].target, "start..stop");
        assert_eq!(labels[2].text(), "#start..stop");
        let span = labels[2].target_range.clone().expect("resolved span");
        assert_eq!(text.get(span), Some(" span "));
    }
}
