//! `mathed-preview` — headless JSON preview of a markdown note.
//!
//! Prints one compact JSON line on stdout: formula render status and
//! metrics, figure fences, code-tree expansion counts, diagnostics, and
//! (with `--semantic`) definitions, dangling identifiers, cross-reference
//! targets, and citation resolution. No window is opened.

use std::{
    collections::HashSet,
    fs,
    ops::Range,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

const FIGURE_DEFAULT_WIDTH: f32 = 480.0;
const FIGURE_DEFAULT_HEIGHT: f32 = 360.0;
const FIGURE_MIN_SIZE: f32 = 96.0;

struct DiagnosticEntry {
    line: usize,
    source: &'static str,
    message: String,
}

struct FormulaSpan {
    line: usize,
    style: &'static str,
    body: String,
}

struct FigureSpec {
    line: usize,
    kind: &'static str,
    id: String,
    app_id: String,
    launch: String,
    width: f32,
    height: f32,
}

struct Options {
    files: Vec<PathBuf>,
    semantic: bool,
    png_dir: Option<PathBuf>,
    diff: bool,
}

fn main() {
    let options = match parse_options(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("mathed-preview: {message}");
            eprintln!(
                "usage: mathed-preview <note.md> [--semantic] [--png DIR]\n       mathed-preview --diff <a.md> <b.md>"
            );
            std::process::exit(2);
        }
    };

    if options.diff {
        if options.files.len() != 2 {
            eprintln!("mathed-preview: --diff needs two files");
            std::process::exit(2);
        }
        let first_path = &options.files[0];
        let second_path = &options.files[1];
        let first = match build_report(first_path, &options, true) {
            Ok(report) => report,
            Err(message) => fail(message),
        };
        let second = match build_report(second_path, &options, true) {
            Ok(report) => report,
            Err(message) => fail(message),
        };
        println!(
            "{}",
            serde_json::to_string(&diff_reports(&first, &second))
                .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".to_string())
        );
        return;
    }

    if options.files.len() != 1 {
        eprintln!("mathed-preview: expected one note path");
        std::process::exit(2);
    }
    let path = &options.files[0];
    let report = match build_report(path, &options, options.semantic) {
        Ok(report) => report,
        Err(message) => fail(message),
    };
    println!(
        "{}",
        serde_json::to_string(&report)
            .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".to_string())
    );
}

fn fail(message: String) -> ! {
    eprintln!("mathed-preview: {message}");
    std::process::exit(1);
}

fn parse_options(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        files: Vec::new(),
        semantic: false,
        png_dir: None,
        diff: false,
    };
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--semantic" => options.semantic = true,
            "--diff" => options.diff = true,
            "--png" => {
                let dir = args
                    .next()
                    .ok_or_else(|| "--png needs a directory".to_string())?;
                options.png_dir = Some(PathBuf::from(dir));
            }
            _ if arg.starts_with('-') => return Err(format!("unknown option {arg}")),
            _ => options.files.push(PathBuf::from(arg)),
        }
    }
    Ok(options)
}

fn build_report(path: &Path, options: &Options, semantic: bool) -> Result<Value, String> {
    let source = fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let (skipped, figures, mut diagnostics) = scan_fences(&source);
    let formula_spans = scan_formulas(&source, &skipped);
    let formulas = render_formulas(&formula_spans, options.png_dir.as_deref(), &mut diagnostics);
    let trees = tree_report(&source);

    let mut report = json!({
        "file": path.display().to_string(),
        "formulas": formulas,
        "figures": figures.iter().map(figure_json).collect::<Vec<_>>(),
        "trees": trees,
        "diagnostics": diagnostics_json(&diagnostics),
    });

    if semantic {
        let semantic_value = semantic_report(path, &source, &mut diagnostics);
        report["semantic"] = semantic_value;
        report["diagnostics"] = json!(diagnostics_json(&diagnostics));
    }
    Ok(report)
}

fn figure_json(figure: &FigureSpec) -> Value {
    json!({
        "kind": figure.kind,
        "id": figure.id,
        "w": round3(figure.width),
        "h": round3(figure.height),
        "app_id": figure.app_id,
        "launch": figure.launch,
        "line": figure.line,
    })
}

fn diagnostics_json(diagnostics: &[DiagnosticEntry]) -> Vec<Value> {
    diagnostics
        .iter()
        .map(|entry| {
            json!({
                "line": entry.line,
                "source": entry.source,
                "message": entry.message,
            })
        })
        .collect()
}

fn tree_report(source: &str) -> Value {
    match mathed_code_tree::expand(source, &mathed_code_tree::ExpandContext::default()) {
        Ok(trees) => json!({
            "bash": trees.bash.len(),
            "jupyter": trees.jupyter.len(),
            "formals": trees.formals.len(),
            "kernels": trees.kernels.len(),
            "errors": [],
        }),
        Err(error) => json!({
            "bash": 0,
            "jupyter": 0,
            "formals": 0,
            "kernels": 0,
            "errors": [error.to_string()],
        }),
    }
}

fn scan_fences(source: &str) -> (Vec<Range<usize>>, Vec<FigureSpec>, Vec<DiagnosticEntry>) {
    let mut skipped = Vec::new();
    let mut figures = Vec::new();
    let mut diagnostics = Vec::new();
    let mut fence: Option<(char, usize, usize)> = None;
    let mut offset = 0usize;
    for (index, line) in source.split_inclusive('\n').enumerate() {
        let line_number = index + 1;
        let line_end = offset + line.len();
        if let Some((marker, count, start)) = fence {
            if closes_fence(line, marker, count) {
                skipped.push(start..line_end);
                fence = None;
            }
        } else if let Some((marker, count, info)) = fence_opener(line) {
            fence = Some((marker, count, offset));
            let name_end = info.find(char::is_whitespace).unwrap_or(info.len());
            if &info[..name_end] == "figure" {
                match parse_figure_info(info) {
                    Some(mut spec) => {
                        spec.line = line_number;
                        figures.push(spec);
                    }
                    None => diagnostics.push(DiagnosticEntry {
                        line: line_number,
                        source: "figure",
                        message: "invalid figure directive".to_string(),
                    }),
                }
            }
        }
        offset = line_end;
    }
    if let Some((_, _, start)) = fence {
        skipped.push(start..source.len());
    }
    (skipped, figures, diagnostics)
}

fn fence_opener(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line.trim_start();
    let marker = trimmed.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|character| *character == marker).count();
    if count < 3 {
        return None;
    }
    let rest = &trimmed[count..];
    Some((marker, count, rest.trim()))
}

fn closes_fence(line: &str, marker: char, count: usize) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= count && trimmed.chars().all(|character| character == marker)
}

fn parse_figure_info(info: &str) -> Option<FigureSpec> {
    let mut rest = info.trim_start();
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    if &rest[..name_end] != "figure" {
        return None;
    }
    rest = &rest[name_end..];
    let mut spec = FigureSpec {
        line: 0,
        kind: "wayland",
        id: String::new(),
        app_id: "*".to_string(),
        launch: String::new(),
        width: FIGURE_DEFAULT_WIDTH,
        height: FIGURE_DEFAULT_HEIGHT,
    };
    let mut saw_app_id = false;
    let mut saw_launch = false;
    for (key, range) in figure_options(rest) {
        let raw = &rest[range];
        let value = match raw.strip_prefix('"') {
            Some(quoted) => quoted.strip_suffix('"')?.to_string(),
            None => raw.to_string(),
        };
        match key.as_str() {
            "kind" => {
                spec.kind = match value.as_str() {
                    "wayland" => "wayland",
                    "pty" => "pty",
                    _ => return None,
                };
            }
            "id" => spec.id = value,
            "app_id" if !saw_app_id => {
                saw_app_id = true;
                spec.app_id = value;
            }
            "launch" if !saw_launch => {
                saw_launch = true;
                spec.launch = value;
            }
            "w" => spec.width = parse_figure_size(&value)?,
            "h" => spec.height = parse_figure_size(&value)?,
            _ => return None,
        }
    }
    if spec.launch.trim().is_empty() {
        return None;
    }
    spec.width = spec.width.max(FIGURE_MIN_SIZE);
    spec.height = spec.height.max(FIGURE_MIN_SIZE);
    Some(spec)
}

fn figure_options(info: &str) -> Vec<(String, Range<usize>)> {
    let mut options = Vec::new();
    let mut key_start = 0;
    let mut equals_at: Option<usize> = None;
    let mut in_quote = false;
    for (index, byte) in info.bytes().enumerate() {
        match byte {
            b'"' => in_quote = !in_quote,
            b'=' if !in_quote && equals_at.is_none() => equals_at = Some(index),
            b' ' | b'\t' if !in_quote => {
                if let Some(equals) = equals_at.take() {
                    options.push((info[key_start..equals].to_string(), equals + 1..index));
                }
                key_start = index + 1;
            }
            _ => {}
        }
    }
    if let Some(equals) = equals_at {
        options.push((info[key_start..equals].to_string(), equals + 1..info.len()));
    }
    options
}

fn parse_figure_size(value: &str) -> Option<f32> {
    let size = value.trim_end_matches("px").parse::<f32>().ok()?;
    (size.is_finite() && size > 0.0).then_some(size)
}

fn scan_formulas(source: &str, skipped: &[Range<usize>]) -> Vec<FormulaSpan> {
    let bytes = source.as_bytes();
    let mut formulas = Vec::new();
    let mut index = 0usize;
    let mut skip_index = 0usize;
    while index < bytes.len() {
        while skip_index < skipped.len() && index >= skipped[skip_index].end {
            skip_index += 1;
        }
        if let Some(range) = skipped.get(skip_index)
            && range.contains(&index)
        {
            index = range.end;
            continue;
        }
        match bytes[index] {
            b'\\' => {
                let next = bytes.get(index + 1).copied();
                match next {
                    Some(b'[') => {
                        let line = line_number(source, index);
                        match find_bracket_close(bytes, index + 2) {
                            Some(close) => {
                                let body = &source[index + 2..close];
                                formulas.push(FormulaSpan {
                                    line,
                                    style: "display",
                                    body: strip_display_tag(body).to_string(),
                                });
                                index = close + 2;
                            }
                            None => {
                                formulas.push(FormulaSpan {
                                    line,
                                    style: "display",
                                    body: strip_display_tag(&source[index + 2..]).to_string(),
                                });
                                index = bytes.len();
                            }
                        }
                    }
                    Some(b'(') => {
                        let line = line_number(source, index);
                        if let Some(close) = find_bracket_inline_close(bytes, index + 2) {
                            if close > index + 2 {
                                formulas.push(FormulaSpan {
                                    line,
                                    style: "inline",
                                    body: source[index + 2..close].to_string(),
                                });
                            }
                            index = close + 2;
                        } else {
                            index += 2;
                        }
                    }
                    Some(other) => {
                        index += 1 + char_len(other);
                    }
                    None => index += 1,
                }
            }
            b'`' => {
                let run = bytes[index..]
                    .iter()
                    .take_while(|byte| **byte == b'`')
                    .count();
                if let Some(close) = find_backtick_run(bytes, index + run, run) {
                    index = close + run;
                } else {
                    index += run;
                }
            }
            b'$' if bytes.get(index + 1) == Some(&b'$') => {
                let line = line_number(source, index);
                match find_unescaped(bytes, index + 2, b"$$") {
                    Some(close) => {
                        formulas.push(FormulaSpan {
                            line,
                            style: "display",
                            body: strip_display_tag(&source[index + 2..close]).to_string(),
                        });
                        index = close + 2;
                    }
                    None => {
                        formulas.push(FormulaSpan {
                            line,
                            style: "display",
                            body: strip_display_tag(&source[index + 2..]).to_string(),
                        });
                        index = bytes.len();
                    }
                }
            }
            b'$' => {
                let line = line_number(source, index);
                if let Some(close) = find_inline_close(bytes, index + 1) {
                    if close > index + 1 {
                        formulas.push(FormulaSpan {
                            line,
                            style: "inline",
                            body: source[index + 1..close].to_string(),
                        });
                    }
                    index = close + 1;
                } else {
                    index += 1;
                }
            }
            byte => index += char_len(byte),
        }
    }
    formulas
}

fn char_len(first_byte: u8) -> usize {
    match first_byte {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

fn find_backtick_run(bytes: &[u8], from: usize, run: usize) -> Option<usize> {
    let mut index = from;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let length = bytes[index..]
                .iter()
                .take_while(|byte| **byte == b'`')
                .count();
            if length == run {
                return Some(index);
            }
            index += length;
        } else {
            index += 1;
        }
    }
    None
}

fn find_unescaped(bytes: &[u8], from: usize, delimiter: &[u8]) -> Option<usize> {
    let mut index = from;
    while index + delimiter.len() <= bytes.len() {
        if bytes[index] == b'\\' {
            index += 2;
            continue;
        }
        if &bytes[index..index + delimiter.len()] == delimiter {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn find_inline_close(bytes: &[u8], from: usize) -> Option<usize> {
    let mut index = from;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'\n' => return None,
            b'$' => return Some(index),
            _ => index += 1,
        }
    }
    None
}

fn find_bracket_close(bytes: &[u8], from: usize) -> Option<usize> {
    let mut index = from;
    while index + 1 < bytes.len() {
        match bytes[index] {
            b'\\' if bytes[index + 1] == b']' => return Some(index),
            b'\\' => index += 2,
            _ => index += 1,
        }
    }
    None
}

fn find_bracket_inline_close(bytes: &[u8], from: usize) -> Option<usize> {
    let mut index = from;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' if bytes.get(index + 1) == Some(&b')') => return Some(index),
            b'\\' => index += 2,
            b'\n' => return None,
            _ => index += 1,
        }
    }
    None
}

/// Removes a trailing top-level `\\tag{...}` or `\\tag*{...}` from a display
/// body, matching the live preview, which draws the tag in the right margin.
fn strip_display_tag(source: &str) -> &str {
    let trimmed = source.trim_end();
    let Some(tag_start) = trailing_math_tag_start(trimmed) else {
        return source;
    };
    let body = trimmed[..tag_start].trim_end();
    if body.is_empty() { source } else { body }
}

fn trailing_math_tag_start(source: &str) -> Option<usize> {
    let mut search_end = source.len();
    while let Some(index) = source[..search_end].rfind("\\tag") {
        if source[..index].ends_with('\\') {
            search_end = index;
            continue;
        }
        let brace_offset = match source[index + "\\tag".len()..].strip_prefix('*') {
            Some(_) => index + "\\tag*".len(),
            None => index + "\\tag".len(),
        };
        if source.as_bytes().get(brace_offset) != Some(&b'{') {
            search_end = index;
            continue;
        }
        let Some(close) = matching_brace(source, brace_offset) else {
            search_end = index;
            continue;
        };
        if close + 1 != source.len() {
            return None;
        }
        return Some(index);
    }
    None
}

fn matching_brace(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut escaped = false;
    for (offset, character) in text.get(open..)?.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn line_number(source: &str, offset: usize) -> usize {
    1 + source[..offset.min(source.len())]
        .matches('\n')
        .count()
}

fn render_formulas(
    spans: &[FormulaSpan],
    png_dir: Option<&Path>,
    diagnostics: &mut Vec<DiagnosticEntry>,
) -> Vec<Value> {
    let theme = math_render::MathTheme::default();
    let mut rendered = Vec::with_capacity(spans.len());
    for (index, span) in spans.iter().enumerate() {
        let style = if span.style == "display" {
            math_render::MathStyle::Display
        } else {
            math_render::MathStyle::Inline
        };
        match math_render::render_to_svg(&span.body, style, &theme) {
            Ok(math) => {
                let mut entry = json!({
                    "line": span.line,
                    "style": span.style,
                    "ok": true,
                    "width_em": round3(math.width_em),
                    "height_em": round3(math.height_em),
                    "depth_em": round3(math.depth_em),
                });
                if let Some(dir) = png_dir {
                    let target = dir.join(format!("formula-{}.png", index + 1));
                    match rasterize(&math.svg, &target) {
                        Ok(()) => entry["png"] = json!(target.display().to_string()),
                        Err(message) => {
                            entry["png_error"] = json!(message);
                            diagnostics.push(DiagnosticEntry {
                                line: span.line,
                                source: "formula",
                                message: format!("PNG failed: {message}"),
                            });
                        }
                    }
                }
                rendered.push(entry);
            }
            Err(error) => {
                let message = format!("{error:#}");
                diagnostics.push(DiagnosticEntry {
                    line: span.line,
                    source: "formula",
                    message: message.clone(),
                });
                rendered.push(json!({
                    "line": span.line,
                    "style": span.style,
                    "ok": false,
                    "error": message,
                }));
            }
        }
    }
    rendered
}

fn rasterize(svg: &str, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default())
        .map_err(|error| error.to_string())?;
    let size = tree.size();
    let width = ((size.width() * 2.0).ceil() as u32).max(1);
    let height = ((size.height() * 2.0).ceil() as u32).max(1);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| "formula image has no pixels".to_string())?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(
            width as f32 / size.width(),
            height as f32 / size.height(),
        ),
        &mut pixmap.as_mut(),
    );
    pixmap
        .save_png(target)
        .map_err(|error| error.to_string())
}

fn semantic_report(
    note: &Path,
    source: &str,
    diagnostics: &mut Vec<DiagnosticEntry>,
) -> Value {
    let index = mathed_code_tree::SemanticIndex::build_index(source);
    let defs: Vec<Value> = index
        .outline_entries()
        .into_iter()
        .map(|entry| {
            json!({
                "name": entry.name,
                "line": line_number(source, entry.range.start),
                "uses": entry.uses,
            })
        })
        .collect();

    let mut seen_dangling = HashSet::new();
    let dangling: Vec<Value> = index
        .unresolved_occurrences()
        .into_iter()
        .filter(|occurrence| seen_dangling.insert(occurrence.name.clone()))
        .map(|occurrence| {
            json!({
                "name": occurrence.name,
                "line": line_number(source, occurrence.range.start),
            })
        })
        .collect();

    let cross_refs = citations::build_cross_ref_index(source);
    for occurrence in &cross_refs.unresolved {
        diagnostics.push(DiagnosticEntry {
            line: line_number(source, occurrence.range.start),
            source: "citations",
            message: format!("Unresolved cross-reference `{}`", occurrence.key),
        });
    }
    for duplicate in &cross_refs.duplicates {
        diagnostics.push(DiagnosticEntry {
            line: line_number(source, duplicate.range.start),
            source: "citations",
            message: format!("Duplicate cross-reference target `{}`", duplicate.key),
        });
    }
    let refs_targets: Vec<Value> = cross_refs
        .targets
        .iter()
        .map(|target| {
            json!({
                "key": target.key,
                "kind": target.kind.as_str(),
                "number": target.number,
                "label": target.label(),
                "line": line_number(source, target.range.start),
            })
        })
        .collect();
    let mut unresolved_refs: Vec<Value> = cross_refs
        .unresolved
        .iter()
        .map(|occurrence| {
            json!({
                "key": occurrence.key,
                "line": line_number(source, occurrence.range.start),
            })
        })
        .collect();

    let references = mathed_code_tree::map_references(source);
    for statement in references.unresolved_refs() {
        let line = line_number(source, statement.range.start);
        diagnostics.push(DiagnosticEntry {
            line,
            source: "citations",
            message: format!("Unresolved reference `#{}`", statement.target),
        });
        unresolved_refs.push(json!({
            "key": format!("#{}", statement.target),
            "line": line,
        }));
    }

    let (mut bib_keys, bib_files) = load_bibliography(note, diagnostics);
    for statement in &references.bibliographies {
        let format = statement.format.as_deref().unwrap_or("bibtex");
        let Some(body) = source.get(statement.body.clone()) else {
            continue;
        };
        match format {
            "bibtex" | "biblatex" => {
                for entry in citations::parse_bibliography(body) {
                    bib_keys.insert(entry.key.to_string());
                }
            }
            "yaml" => {
                for key in citations::parse_yaml_bibliography_keys(body) {
                    bib_keys.insert(key);
                }
            }
            _ => {}
        }
    }
    let mut resolved_cites = Vec::new();
    let mut unresolved_cites = Vec::new();
    for (range, key) in citations::citation_keys_in(source) {
        let line = line_number(source, range.start);
        if citations::is_cross_ref_key(&key) {
            if bib_keys.contains(key.as_ref()) {
                diagnostics.push(DiagnosticEntry {
                    line,
                    source: "citations",
                    message: format!(
                        "Citation key `{key}` collides with a cross-reference; cross-reference wins"
                    ),
                });
            }
        } else if bib_keys.contains(key.as_ref()) {
            resolved_cites.push(json!({"key": key, "line": line}));
        } else {
            unresolved_cites.push(json!({"key": key, "line": line}));
        }
    }
    for key in references.citation_keys() {
        let line = line_number(source, key.range.start);
        if bib_keys.contains(key.key.as_str()) {
            resolved_cites.push(json!({"key": key.key, "line": line}));
        } else {
            unresolved_cites.push(json!({"key": key.key, "line": line}));
        }
    }

    json!({
        "defs": defs,
        "dangling": dangling,
        "refs": {
            "targets": refs_targets,
            "unresolved": unresolved_refs,
        },
        "cites": {
            "bibliography": bib_files,
            "resolved": resolved_cites,
            "unresolved": unresolved_cites,
        },
    })
}

fn load_bibliography(
    note: &Path,
    diagnostics: &mut Vec<DiagnosticEntry>,
) -> (HashSet<String>, Vec<String>) {
    let directory = note.parent().unwrap_or_else(|| Path::new("."));
    let mut paths = Vec::new();
    let configured = directory.join("refs/refs.bib");
    if configured.is_file() {
        paths.push(configured);
    }
    match fs::read_dir(directory) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        let path = entry.path();
                        if path.extension().is_some_and(|extension| extension == "bib") {
                            paths.push(path);
                        }
                    }
                    Err(error) => diagnostics.push(DiagnosticEntry {
                        line: 1,
                        source: "citations",
                        message: format!("cannot list {}: {error}", directory.display()),
                    }),
                }
            }
        }
        Err(error) => diagnostics.push(DiagnosticEntry {
            line: 1,
            source: "citations",
            message: format!("cannot list {}: {error}", directory.display()),
        }),
    }
    paths.sort();
    paths.dedup();

    let mut keys = HashSet::new();
    let mut files = Vec::new();
    for path in paths {
        match fs::read_to_string(&path) {
            Ok(source) => {
                files.push(path.display().to_string());
                for entry in citations::parse_bibliography(&source) {
                    keys.insert(entry.key.to_string());
                }
            }
            Err(error) => diagnostics.push(DiagnosticEntry {
                line: 1,
                source: "citations",
                message: format!("cannot read {}: {error}", path.display()),
            }),
        }
    }
    (keys, files)
}

fn round3(value: f32) -> f64 {
    (f64::from(value) * 1000.0).round() / 1000.0
}

fn diff_reports(first: &Value, second: &Value) -> Value {
    let first_formulas = first["formulas"].as_array().cloned().unwrap_or_default();
    let second_formulas = second["formulas"].as_array().cloned().unwrap_or_default();
    let formulas_changed = first_formulas
        .iter()
        .zip(second_formulas.iter())
        .filter(|(old, new)| old != new)
        .count();
    let formulas_added = second_formulas.len().saturating_sub(first_formulas.len());
    let formulas_removed = first_formulas.len().saturating_sub(second_formulas.len());

    let empty = Vec::new();
    let first_figures = first["figures"].as_array().unwrap_or(&empty);
    let second_figures = second["figures"].as_array().unwrap_or(&empty);
    let mut figures_changed = Vec::new();
    for (index, new_figure) in second_figures.iter().enumerate() {
        let Some(old_figure) = first_figures.get(index) else {
            continue;
        };
        let mut fields = serde_json::Map::new();
        for field in ["kind", "w", "h", "app_id", "launch", "line"] {
            if old_figure[field] != new_figure[field] {
                fields.insert(
                    field.to_string(),
                    json!([old_figure[field], new_figure[field]]),
                );
            }
        }
        if !fields.is_empty() {
            figures_changed.push(json!({
                "id": format!("f{index}"),
                "fields": fields,
            }));
        }
    }
    let figures_added = second_figures.len().saturating_sub(first_figures.len());
    let figures_removed = first_figures.len().saturating_sub(second_figures.len());

    let defs_delta = name_delta(
        &first["semantic"]["defs"],
        &second["semantic"]["defs"],
        "name",
    );
    let uses_moved = first["semantic"]["defs"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter_map(|old| {
            let name = old["name"].as_str()?;
            let new = second["semantic"]["defs"]
                .as_array()?
                .iter()
                .find(|candidate| candidate["name"].as_str() == Some(name))?;
            (old["uses"] != new["uses"]).then(|| json!({
                "name": name,
                "uses": [old["uses"], new["uses"]],
            }))
        })
        .collect::<Vec<_>>();
    let dangling_delta = name_delta(
        &first["semantic"]["dangling"],
        &second["semantic"]["dangling"],
        "name",
    );
    let refs_delta = name_delta(
        &first["semantic"]["refs"]["unresolved"],
        &second["semantic"]["refs"]["unresolved"],
        "key",
    );
    let cites_delta = name_delta(
        &first["semantic"]["cites"]["unresolved"],
        &second["semantic"]["cites"]["unresolved"],
        "key",
    );

    let tree_fields = ["bash", "jupyter", "formals", "kernels"];
    let mut trees = serde_json::Map::new();
    for field in tree_fields {
        if first["trees"][field] != second["trees"][field] {
            trees.insert(
                field.to_string(),
                json!([first["trees"][field], second["trees"][field]]),
            );
        }
    }

    json!({
        "formulas": {
            "added": formulas_added,
            "removed": formulas_removed,
            "changed": formulas_changed,
        },
        "figures": {
            "added": figures_added,
            "removed": figures_removed,
            "changed": figures_changed,
        },
        "defs": {
            "added": defs_delta.0,
            "removed": defs_delta.1,
            "uses_moved": uses_moved,
        },
        "dangling": {
            "added": dangling_delta.0,
            "removed": dangling_delta.1,
        },
        "refs": {
            "unresolved_added": refs_delta.0,
            "unresolved_removed": refs_delta.1,
        },
        "cites": {
            "unresolved_added": cites_delta.0,
            "unresolved_removed": cites_delta.1,
        },
        "trees": trees,
        "diagnostics": {
            "first": first["diagnostics"].as_array().map_or(0, Vec::len),
            "second": second["diagnostics"].as_array().map_or(0, Vec::len),
        },
    })
}

fn name_delta(first: &Value, second: &Value, field: &str) -> (Vec<Value>, Vec<Value>) {
    let empty = Vec::new();
    let first_items = first.as_array().unwrap_or(&empty);
    let second_items = second.as_array().unwrap_or(&empty);
    let first_names: HashSet<&str> = first_items
        .iter()
        .filter_map(|item| item[field].as_str())
        .collect();
    let second_names: HashSet<&str> = second_items
        .iter()
        .filter_map(|item| item[field].as_str())
        .collect();
    let added = second_items
        .iter()
        .filter(|item| {
            item[field]
                .as_str()
                .is_some_and(|name| !first_names.contains(name))
        })
        .cloned()
        .collect();
    let removed = first_items
        .iter()
        .filter(|item| {
            item[field]
                .as_str()
                .is_some_and(|name| !second_names.contains(name))
        })
        .cloned()
        .collect();
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(source: &str) -> Vec<(String, &'static str)> {
        scan_formulas(source, &[])
            .into_iter()
            .map(|span| (span.body, span.style))
            .collect()
    }

    #[test]
    fn scans_bracket_delimiters() {
        let source = "Inline \\(a+b\\) and display \\[\n\\frac{a}{b}\n\\] done";
        let found = spans(source);
        assert_eq!(
            found,
            vec![
                ("a+b".to_string(), "inline"),
                ("\n\\frac{a}{b}\n".to_string(), "display"),
            ]
        );
    }

    #[test]
    fn strips_display_math_tag_from_body() {
        let source = "$$ x = 1 \\tag{7} $$\n\\[ y = 2 \\tag*{A} \\]";
        let found = spans(source);
        assert_eq!(
            found,
            vec![
                (" x = 1".to_string(), "display"),
                (" y = 2".to_string(), "display"),
            ]
        );
    }

    #[test]
    fn ignores_delimiters_inside_code() {
        let source = "`$x$` and \\(`$y$`\\)";
        let found = spans(source);
        assert_eq!(found, vec![("`$y$`".to_string(), "inline")]);
    }

    #[test]
    fn keeps_tag_inside_environment() {
        let source = "$$ \\begin{aligned} a \\tag{1} \\end{aligned} $$";
        let found = spans(source);
        assert_eq!(found.len(), 1);
        assert!(found[0].0.contains("\\tag{1}"));
    }
}
