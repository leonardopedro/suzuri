use std::ops::Range;

/// A pending completion: replace `replace` with `with`; `preview` is
/// what the frontend draws without changing the document until commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub replace: Range<usize>,
    pub with: String,
    pub preview: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionEntry {
    pub ascii: &'static str,
    pub glyph: &'static str,
}

pub const COMPLETIONS: &[CompletionEntry] = &[
    CompletionEntry { ascii: "->", glyph: "→" },
    CompletionEntry { ascii: "<-", glyph: "←" },
    CompletionEntry { ascii: "<=>", glyph: "⇔" },
    CompletionEntry { ascii: "=>", glyph: "⇒" },
    CompletionEntry { ascii: "|->", glyph: "↦" },
    CompletionEntry { ascii: "<->", glyph: "↔" },
    CompletionEntry { ascii: "->>", glyph: "⟶" },
    CompletionEntry { ascii: "<=", glyph: "≤" },
    CompletionEntry { ascii: ">=", glyph: "≥" },
    CompletionEntry { ascii: "!=", glyph: "≠" },
    CompletionEntry { ascii: "~=", glyph: "≃" },
    CompletionEntry { ascii: ":=", glyph: "≔" },
    CompletionEntry { ascii: "<<", glyph: "≪" },
    CompletionEntry { ascii: ">>", glyph: "≫" },
    CompletionEntry { ascii: "\\alpha", glyph: "α" },
    CompletionEntry { ascii: "\\beta", glyph: "β" },
    CompletionEntry { ascii: "\\gamma", glyph: "γ" },
    CompletionEntry { ascii: "\\delta", glyph: "δ" },
    CompletionEntry { ascii: "\\epsilon", glyph: "ε" },
    CompletionEntry { ascii: "\\zeta", glyph: "ζ" },
    CompletionEntry { ascii: "\\eta", glyph: "η" },
    CompletionEntry { ascii: "\\theta", glyph: "θ" },
    CompletionEntry { ascii: "\\iota", glyph: "ι" },
    CompletionEntry { ascii: "\\kappa", glyph: "κ" },
    CompletionEntry { ascii: "\\lambda", glyph: "λ" },
    CompletionEntry { ascii: "\\mu", glyph: "μ" },
    CompletionEntry { ascii: "\\nu", glyph: "ν" },
    CompletionEntry { ascii: "\\xi", glyph: "ξ" },
    CompletionEntry { ascii: "\\pi", glyph: "π" },
    CompletionEntry { ascii: "\\rho", glyph: "ρ" },
    CompletionEntry { ascii: "\\sigma", glyph: "σ" },
    CompletionEntry { ascii: "\\tau", glyph: "τ" },
    CompletionEntry { ascii: "\\upsilon", glyph: "υ" },
    CompletionEntry { ascii: "\\phi", glyph: "φ" },
    CompletionEntry { ascii: "\\chi", glyph: "χ" },
    CompletionEntry { ascii: "\\psi", glyph: "ψ" },
    CompletionEntry { ascii: "\\omega", glyph: "ω" },
    CompletionEntry { ascii: "\\Gamma", glyph: "Γ" },
    CompletionEntry { ascii: "\\Delta", glyph: "Δ" },
    CompletionEntry { ascii: "\\Theta", glyph: "Θ" },
    CompletionEntry { ascii: "\\Lambda", glyph: "Λ" },
    CompletionEntry { ascii: "\\Xi", glyph: "Ξ" },
    CompletionEntry { ascii: "\\Pi", glyph: "Π" },
    CompletionEntry { ascii: "\\Sigma", glyph: "Σ" },
    CompletionEntry { ascii: "\\Phi", glyph: "Φ" },
    CompletionEntry { ascii: "\\Psi", glyph: "Ψ" },
    CompletionEntry { ascii: "\\Omega", glyph: "Ω" },
    CompletionEntry { ascii: "\\hbar", glyph: "ℏ" },
    CompletionEntry { ascii: "\\infty", glyph: "∞" },
    CompletionEntry { ascii: "\\partial", glyph: "∂" },
    CompletionEntry { ascii: "\\nabla", glyph: "∇" },
    CompletionEntry { ascii: "\\ell", glyph: "ℓ" },
    CompletionEntry { ascii: "\\times", glyph: "×" },
    CompletionEntry { ascii: "\\cdot", glyph: "⋅" },
    CompletionEntry { ascii: "\\pm", glyph: "±" },
    CompletionEntry { ascii: "\\mp", glyph: "∓" },
    CompletionEntry { ascii: "\\div", glyph: "÷" },
    CompletionEntry { ascii: "\\sum", glyph: "∑" },
    CompletionEntry { ascii: "\\prod", glyph: "∏" },
    CompletionEntry { ascii: "\\int", glyph: "∫" },
    CompletionEntry { ascii: "\\oint", glyph: "∮" },
    CompletionEntry { ascii: "\\forall", glyph: "∀" },
    CompletionEntry { ascii: "\\exists", glyph: "∃" },
    CompletionEntry { ascii: "\\in", glyph: "∈" },
    CompletionEntry { ascii: "\\notin", glyph: "∉" },
    CompletionEntry { ascii: "\\subset", glyph: "⊂" },
    CompletionEntry { ascii: "\\supset", glyph: "⊃" },
    CompletionEntry { ascii: "\\subseteq", glyph: "⊆" },
    CompletionEntry { ascii: "\\supseteq", glyph: "⊇" },
    CompletionEntry { ascii: "\\cup", glyph: "∪" },
    CompletionEntry { ascii: "\\cap", glyph: "∩" },
    CompletionEntry { ascii: "\\land", glyph: "∧" },
    CompletionEntry { ascii: "\\lor", glyph: "∨" },
    CompletionEntry { ascii: "\\neg", glyph: "¬" },
    CompletionEntry { ascii: "\\top", glyph: "⊤" },
    CompletionEntry { ascii: "\\bot", glyph: "⊥" },
    CompletionEntry { ascii: "\\emptyset", glyph: "∅" },
];

/// LaTeX commands offered while a command name is typed inside math.
///
/// Hand-picked rather than the whole of KaTeX: the list is read at a glance
/// on a terminal screen, and these are the commands a formula typed at a
/// prompt reaches for.
pub const LATEX_COMMANDS: &[&str] = &[
    "\\Delta",
    "\\Gamma",
    "\\Lambda",
    "\\Leftarrow",
    "\\Leftrightarrow",
    "\\Omega",
    "\\Phi",
    "\\Pi",
    "\\Psi",
    "\\Re",
    "\\Rightarrow",
    "\\Sigma",
    "\\Theta",
    "\\approx",
    "\\bar",
    "\\begin",
    "\\binom",
    "\\bmod",
    "\\cap",
    "\\cdot",
    "\\cdots",
    "\\cos",
    "\\cup",
    "\\ddot",
    "\\ddots",
    "\\dfrac",
    "\\div",
    "\\dot",
    "\\end",
    "\\equiv",
    "\\exists",
    "\\forall",
    "\\frac",
    "\\gamma",
    "\\geq",
    "\\gg",
    "\\hat",
    "\\hbar",
    "\\in",
    "\\infty",
    "\\int",
    "\\langle",
    "\\lceil",
    "\\ldots",
    "\\lfloor",
    "\\leq",
    "\\lim",
    "\\ll",
    "\\log",
    "\\mapsto",
    "\\mathbf",
    "\\mathbb",
    "\\mathcal",
    "\\mathrm",
    "\\max",
    "\\min",
    "\\nabla",
    "\\neq",
    "\\notin",
    "\\oint",
    "\\operatorname",
    "\\overline",
    "\\partial",
    "\\pm",
    "\\prod",
    "\\propto",
    "\\qquad",
    "\\quad",
    "\\rangle",
    "\\rceil",
    "\\rfloor",
    "\\right",
    "\\sim",
    "\\sqrt",
    "\\subset",
    "\\subseteq",
    "\\sum",
    "\\supset",
    "\\tan",
    "\\text",
    "\\tfrac",
    "\\tilde",
    "\\times",
    "\\to",
    "\\underline",
    "\\underset",
    "\\vec",
    "\\vdots",
    "\\xrightarrow",
];

pub fn is_run_char(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(
            character,
            '\\' | '-' | '>' | '<' | '=' | ':' | '|' | '!' | '_' | '~'
        )
}

/// Whether byte position `at` in `text` is inside a math fence (`$..$`),
/// honoring `\$` escapes.
pub fn in_math(text: &str, at: usize) -> bool {
    let at = at.min(text.len());
    let mut inside = false;
    let mut chars = text[..at].char_indices();
    while let Some((_, character)) = chars.next() {
        if character == '\\' {
            chars.next();
            continue;
        }
        if character == '$' {
            inside = !inside;
        }
    }
    inside
}

fn backward_run(text: &str, at: usize) -> (usize, &str) {
    let at = at.min(text.len());
    let bytes = text.as_bytes();
    let mut start = at;
    while start > 0 && is_run_char(bytes[start - 1] as char) {
        start -= 1;
    }
    (start, &text[start..at])
}

/// The entry an ASCII run completes to, if any.
///
/// Exact match wins; otherwise the run must be the strict prefix of exactly
/// one entry. Ambiguity means "keep typing".
pub fn completion_entry_for_run(run: &str) -> Option<&'static CompletionEntry> {
    if let Some(entry) = COMPLETIONS.iter().find(|entry| entry.ascii == run) {
        return Some(entry);
    }
    let mut matches = COMPLETIONS
        .iter()
        .filter(|entry| entry.ascii.len() > run.len() && entry.ascii.starts_with(run));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

/// Compute the completion at byte offset `at` in `text`, if any.
///
/// Fires only inside math fences. Exact table match wins; otherwise a
/// run that is the unique prefix of one entry proposes that glyph.
pub fn completion_at(text: &str, at: usize) -> Option<Completion> {
    if !in_math(text, at) {
        return None;
    }
    let (start, run) = backward_run(text, at);
    if run.is_empty() {
        return None;
    }
    let entry = completion_entry_for_run(run)?;
    Some(Completion {
        replace: start..at,
        with: entry.glyph.to_string(),
        preview: entry.glyph.to_string(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatexCompletion {
    pub replace: Range<usize>,
    pub candidates: Vec<&'static str>,
}

/// LaTeX commands that finish the partial command at `at`, inside math.
pub fn latex_completion_at(text: &str, at: usize) -> Option<LatexCompletion> {
    if !in_math(text, at) {
        return None;
    }
    let (start, run) = backward_run(text, at);
    if run.is_empty() {
        return None;
    }
    let name = run.strip_prefix('\\')?;
    if name.is_empty() || name.len() > 16 || !name.chars().all(|character| character.is_ascii_alphabetic()) {
        return None;
    }
    let candidates: Vec<&'static str> = LATEX_COMMANDS
        .iter()
        .copied()
        .filter(|command| command.len() > run.len() && command.starts_with(run))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    Some(LatexCompletion {
        replace: start..at,
        candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_deterministic_and_total() {
        assert!(!COMPLETIONS.is_empty());
        let mut seen = std::collections::HashSet::new();
        for entry in COMPLETIONS {
            assert!(!entry.ascii.is_empty());
            assert!(entry.ascii.chars().all(is_run_char));
            assert!(!entry.glyph.is_empty());
            assert!(seen.insert(entry.ascii), "duplicate ascii run: {:?}", entry.ascii);
        }
        assert!(COMPLETIONS.len() >= 60);
    }

    #[test]
    fn exact_matches_complete_inside_math_only() {
        let completion = completion_at("$ x -> ", 6).expect("arrow inside math");
        assert_eq!(completion.with, "→");
        assert_eq!(completion.replace, 4..6);
        assert_eq!(completion.preview, "→");
        assert!(completion_at("x -> ", 4).is_none());
        assert!(completion_at("$ # ", 3).is_none());
        assert!(completion_at("$#", 2).is_none());
        assert!(completion_at("$#1 ", 4).is_none());
    }

    #[test]
    fn backslash_runs_and_unique_prefixes() {
        let completion = completion_at("$ \\alpha ", 8).expect("full run");
        assert_eq!(completion.with, "α");
        let early = completion_at("$ \\al ", 5).expect("unique prefix");
        assert_eq!(early.with, "α");
        assert!(completion_at("$ \\subs ", 7).is_none());
        assert!(completion_at("$ \\alphabet ", 12).is_none());
        assert!(completion_at("$ a \\$ -> ", 9).is_some());
    }

    #[test]
    fn statement_backslash_never_completes_outside_math() {
        let document = "#1 x #2 \\statement(#1,#2)\n$ \\alpha $";
        let at = document.find("\\statement").expect("statement") + "\\statement".len();
        assert!(completion_at(document, at).is_none());
        let at = document.find("\\alpha").expect("alpha") + "\\alpha".len();
        let completion = completion_at(document, at).expect("alpha inside math");
        assert_eq!(completion.with, "α");
    }

    #[test]
    fn run_boundaries_and_invalidation() {
        assert!(completion_at("$ ->x ", 6).is_none());
        let completion = completion_at("$ <= ", 4).expect("exact <= wins");
        assert_eq!(completion.with, "≤");
        assert!(completion_at("$", 1).is_none());
    }

    #[test]
    fn latex_commands_complete_only_inside_math() {
        let completion = latex_completion_at("$ \\fra ", 6).expect("partial command");
        assert_eq!(completion.replace, 2..6);
        assert_eq!(completion.candidates, vec!["\\frac"]);
        assert!(latex_completion_at("\\fra ", 4).is_none());
        assert!(latex_completion_at("$ \\frac ", 7).is_none());
        assert!(latex_completion_at("$ x", 3).is_none());
    }

    #[test]
    fn delimiter_keeps_the_run_intact() {
        let completion = completion_at("$ a -> ", 6).expect("run before delimiter");
        assert_eq!(completion.replace, 4..6);
        assert_eq!(completion.with, "→");
        assert!(completion_at("$ a ->  ", 7).is_none());
    }
}
