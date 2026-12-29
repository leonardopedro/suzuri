//! Maps mathed bibliography, citation, and reference statements onto the
//! citation and cross-reference index used by notes.
//!
//! `\bibliography(#s,#f, label, format: "…", style: "…")` supplies a
//! bibliography source. `\cite(#s,#f, "key", …, bib: "…", style: "…")` cites
//! bibliography keys and can point at the document span between the markers.
//! `\ref(#id)` references an anchor marker and `\ref(#s,#f)` references the
//! span between two markers.

use super::{Argument, StatementToken, parse_marker, parse_statement, unquote, utf8_len};
use std::collections::BTreeMap;
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BibliographyStatement {
    pub range: Range<usize>,
    pub label: Option<String>,
    pub body: Range<usize>,
    pub format: Option<String>,
    pub style: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CitationKey {
    pub key: String,
    pub range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiteStatement {
    pub range: Range<usize>,
    pub keys: Vec<CitationKey>,
    pub document_span: Option<Range<usize>>,
    pub bib: Option<String>,
    pub style: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefStatement {
    pub range: Range<usize>,
    pub target: String,
    pub target_range: Option<Range<usize>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReferenceMap {
    pub bibliographies: Vec<BibliographyStatement>,
    pub cites: Vec<CiteStatement>,
    pub refs: Vec<RefStatement>,
}

impl ReferenceMap {
    pub fn citation_keys(&self) -> Vec<CitationKey> {
        self.cites
            .iter()
            .flat_map(|cite| cite.keys.iter().cloned())
            .collect()
    }

    pub fn unresolved_refs(&self) -> Vec<&RefStatement> {
        self.refs
            .iter()
            .filter(|statement| statement.target_range.is_none())
            .collect()
    }
}

/// Scans `source` for mathed bibliography, citation, and reference statements.
pub fn map_references(source: &str) -> ReferenceMap {
    let markers = marker_ranges(source);
    let bytes = source.as_bytes();
    let mut map = ReferenceMap::default();
    let mut at = 0usize;
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            if let Some(statement) = parse_statement(source, at) {
                add_statement(&mut map, &markers, &statement);
                at = statement.range.end;
                continue;
            }
            at += 1;
            if let Some(&byte) = bytes.get(at) {
                at += utf8_len(byte);
            }
            continue;
        }
        at += 1;
    }
    map
}

fn marker_ranges(source: &str) -> BTreeMap<String, Range<usize>> {
    let bytes = source.as_bytes();
    let mut markers = BTreeMap::new();
    let mut at = 0usize;
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            if let Some(statement) = parse_statement(source, at) {
                at = statement.range.end;
                continue;
            }
            at += 1;
            if let Some(&byte) = bytes.get(at) {
                at += utf8_len(byte);
            }
            continue;
        }
        if bytes[at] == b'#' {
            if let Some(marker) = parse_marker(source, at) {
                markers.entry(marker.id).or_insert(marker.range.clone());
                at = marker.range.end;
                continue;
            }
        }
        at += 1;
    }
    markers
}

fn add_statement(
    map: &mut ReferenceMap,
    markers: &BTreeMap<String, Range<usize>>,
    statement: &StatementToken,
) {
    match statement.name.as_str() {
        "bibliography" | "refs" => {
            let Some((start_id, end_id)) = marker_pair(statement) else {
                return;
            };
            let Some(body) = marker_span(markers, start_id, end_id) else {
                return;
            };
            let extras = &statement.args[2..];
            map.bibliographies.push(BibliographyStatement {
                range: statement.range.clone(),
                label: label_name(extras),
                body,
                format: named_value(extras, "format"),
                style: named_value(extras, "style"),
            });
        }
        "cite" | "citation" => {
            let document_span = match statement.args.as_slice() {
                [Argument::Marker(start_id), Argument::Marker(end_id), ..] => {
                    marker_span(markers, start_id, end_id)
                }
                _ => None,
            };
            let mut keys = Vec::new();
            for (argument, range) in statement.args.iter().zip(statement.arg_ranges.iter()) {
                let Argument::Literal(literal) = argument else {
                    continue;
                };
                let trimmed = literal.trim();
                if let Some((name, _)) = trimmed.split_once(':')
                    && matches!(name.trim(), "bib" | "style")
                {
                    continue;
                }
                let key = unquote(trimmed);
                if !key.is_empty() {
                    keys.push(CitationKey {
                        key,
                        range: range.clone(),
                    });
                }
            }
            map.cites.push(CiteStatement {
                range: statement.range.clone(),
                keys,
                document_span,
                bib: named_value(&statement.args, "bib"),
                style: named_value(&statement.args, "style"),
            });
        }
        "ref" | "reference" => {
            let (target, target_range) = match statement.args.as_slice() {
                [Argument::Marker(id)] => (id.clone(), markers.get(id).cloned()),
                [Argument::Marker(start_id), Argument::Marker(end_id), ..] => (
                    format!("{start_id}..{end_id}"),
                    marker_span(markers, start_id, end_id),
                ),
                _ => return,
            };
            map.refs.push(RefStatement {
                range: statement.range.clone(),
                target,
                target_range,
            });
        }
        _ => {}
    }
}

fn marker_pair(statement: &StatementToken) -> Option<(&str, &str)> {
    match statement.args.as_slice() {
        [Argument::Marker(start_id), Argument::Marker(end_id), ..] => Some((start_id, end_id)),
        _ => None,
    }
}

fn marker_span(
    markers: &BTreeMap<String, Range<usize>>,
    start_id: &str,
    end_id: &str,
) -> Option<Range<usize>> {
    let start = markers.get(start_id)?;
    let end = markers.get(end_id)?;
    if start.end <= end.start {
        Some(start.end..end.start)
    } else {
        None
    }
}

fn label_name(arguments: &[Argument]) -> Option<String> {
    arguments.iter().find_map(|argument| {
        let Argument::Literal(literal) = argument else {
            return None;
        };
        let trimmed = literal.trim();
        if trimmed.contains(':') {
            return None;
        }
        let value = unquote(trimmed);
        (!value.is_empty()).then_some(value)
    })
}

fn named_value(arguments: &[Argument], name: &str) -> Option<String> {
    arguments.iter().find_map(|argument| {
        let Argument::Literal(literal) = argument else {
            return None;
        };
        let (key, value) = literal.trim().split_once(':')?;
        if key.trim() != name {
            return None;
        }
        let value = unquote(value.trim());
        (!value.is_empty()).then_some(value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bibliography_statement_maps_label_format_style_and_body() {
        let source = "#s@article{inline2021, title={Inline}}#e\n\\bibliography(#s,#e, refs, format: \"bibtex\", style: \"apa\")\n";
        let map = map_references(source);
        assert_eq!(map.bibliographies.len(), 1);
        let bibliography = &map.bibliographies[0];
        assert_eq!(bibliography.label.as_deref(), Some("refs"));
        assert_eq!(bibliography.format.as_deref(), Some("bibtex"));
        assert_eq!(bibliography.style.as_deref(), Some("apa"));
        assert_eq!(
            &source[bibliography.body.clone()],
            "@article{inline2021, title={Inline}}"
        );
        assert_eq!(
            &source[bibliography.range.clone()],
            "\\bibliography(#s,#e, refs, format: \"bibtex\", style: \"apa\")"
        );
    }

    #[test]
    fn cite_statement_collects_keys_and_document_span() {
        let source =
            "#s cited text #e \\cite(#s,#e, \"key-one\", key-two, bib: \"refs\", style: \"apa\")";
        let map = map_references(source);
        assert_eq!(map.cites.len(), 1);
        let cite = &map.cites[0];
        let keys: Vec<&str> = cite.keys.iter().map(|key| key.key.as_str()).collect();
        assert_eq!(keys, vec!["key-one", "key-two"]);
        assert_eq!(&source[cite.keys[0].range.clone()], "\"key-one\"");
        assert_eq!(&source[cite.keys[1].range.clone()], "key-two");
        assert_eq!(cite.bib.as_deref(), Some("refs"));
        assert_eq!(cite.style.as_deref(), Some("apa"));
        let span = cite.document_span.clone().expect("document span");
        assert_eq!(&source[span], " cited text ");

        let marker_only = map_references("#s body #e \\cite(#s,#e)");
        assert!(marker_only.cites[0].keys.is_empty());
        let span = marker_only.cites[0]
            .document_span
            .clone()
            .expect("document span");
        assert_eq!(&"#s body #e \\cite(#s,#e)"[span], " body ");
    }

    #[test]
    fn cite_statement_keeps_colon_keys_and_skips_named_options() {
        let source = "#s body #e \\cite(#s,#e, \"kwan:2014\", plain, bib: \"refs\", style: \"apa\")";
        let map = map_references(source);
        let keys: Vec<&str> = map.cites[0]
            .keys
            .iter()
            .map(|key| key.key.as_str())
            .collect();
        assert_eq!(keys, vec!["kwan:2014", "plain"]);
        assert_eq!(map.cites[0].bib.as_deref(), Some("refs"));
        assert_eq!(map.cites[0].style.as_deref(), Some("apa"));
    }

    #[test]
    fn ref_statement_resolves_markers_and_reports_dangling() {
        let source = "\\ref(#here) \\ref(#missing) \\ref(#start,#stop)\n#here text #start span #stop";
        let map = map_references(source);
        assert_eq!(map.refs.len(), 3);
        let here = map.refs[0]
            .target_range
            .clone()
            .expect("resolved marker");
        assert_eq!(&source[here], "#here");
        assert_eq!(map.refs[1].target, "missing");
        assert!(map.refs[1].target_range.is_none());
        let span = map.refs[2].target_range.clone().expect("resolved span");
        assert_eq!(&source[span], " span ");
        let unresolved: Vec<&str> = map
            .unresolved_refs()
            .into_iter()
            .map(|statement| statement.target.as_str())
            .collect();
        assert_eq!(unresolved, vec!["missing"]);
    }
}
