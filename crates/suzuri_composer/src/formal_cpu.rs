//! Tier-0 derived `\formal` verdict cards from `verdict.axioms` ledgers.
//!
//! The host never rewrites the source line. Each `\formal` statement that
//! names a `proof:` module gets a derived card below its caption line, built
//! from the fail-closed parser in `mathed_code_tree::formal_seam` and painted
//! with the built-in bitmap face so no solver or GPU is linked.

use std::path::Path;

use mathed_code_tree::{
    ExpandContext, VerdictClass, expand, parse_verdict_ledger, resolve_verdict_ledger,
};

use crate::l10_cpu::sanitize_text;
use crate::math_cpu::{MathBlock, MathPlacement, RenderedFormula};
use crate::surface::{Color, CpuSurface};
use crate::text::{cell_width, draw_text, TextScale};
use crate::tiles::Rect;
use crate::view::ViewColors;

/// Fill of a formal verdict card.
pub const FORMAL_CARD_BACKGROUND: Color = Color {
    r: 248,
    g: 248,
    b: 245,
    a: 255,
};
/// Slate border for an admitted verdict.
pub const FORMAL_ADMITTED_BORDER: Color = Color {
    r: 94,
    g: 110,
    b: 132,
    a: 255,
};
/// Amber border for a refused or malformed verdict.
pub const FORMAL_REFUSED_BORDER: Color = Color {
    r: 227,
    g: 160,
    b: 8,
    a: 255,
};
/// Blue border for an admitted verdict weaker than an unbounded proof.
pub const FORMAL_BOUNDED_BORDER: Color = Color {
    r: 46,
    g: 116,
    b: 178,
    a: 255,
};
/// Largest derived verdict card height; a runaway provenance string is clipped.
pub const MAX_FORMAL_BLOCK_HEIGHT: u32 = 4096;

struct VerdictCard {
    lines: Vec<String>,
    border: Color,
}

/// Build derived verdict cards for every `\formal` statement in `text` whose
/// `proof:` metadata resolves to a readable `verdict.axioms` ledger.
pub fn formal_image_blocks(
    text: &str,
    base_directory: Option<&Path>,
    usable_width: u32,
    scale: TextScale,
    line_height: u32,
    colors: ViewColors,
) -> Vec<MathBlock> {
    if !text.contains("\\formal") {
        return Vec::new();
    }
    let Ok(trees) = expand(text, &ExpandContext::default()) else {
        return Vec::new();
    };
    let width = usable_width.max(1);
    let line_height = line_height.max(1);
    let mut blocks = Vec::new();
    for formal in &trees.formals {
        let Some(proof_id) = formal.spec.proof_id.as_deref() else {
            continue;
        };
        let Some(path) = resolve_verdict_ledger(base_directory, proof_id) else {
            continue;
        };
        let card = match std::fs::read_to_string(&path) {
            Ok(ledger_text) => verdict_card(&ledger_text, colors),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => VerdictCard {
                lines: vec![
                    "✗ Formal ledger failed".to_string(),
                    sanitize_text(&format!("could not read {}: {error}", path.display())),
                ],
                border: colors.formal_refused_border(),
            },
        };
        let Some(block) = render_card(
            formal.caption_start,
            text,
            card,
            width,
            scale,
            line_height,
            colors.text,
            colors,
        ) else {
            continue;
        };
        blocks.push(block);
    }
    blocks
}

fn verdict_card(ledger_text: &str, colors: ViewColors) -> VerdictCard {
    let ledger = match parse_verdict_ledger(ledger_text) {
        Ok(ledger) => ledger,
        Err(reason) => {
            return VerdictCard {
                lines: vec!["✗ Formal ledger refused".to_string(), sanitize_text(&reason)],
                border: colors.formal_refused_border(),
            };
        }
    };
    let admitted = ledger.is_admitted();
    let proved = ledger.verdict_class == VerdictClass::Proved;
    let mut lines = Vec::new();
    if admitted {
        let class = if proved {
            String::new()
        } else {
            format!(", class {}", ledger.verdict_class.as_str())
        };
        lines.push(format!(
            "✓ Formal ledger admitted: {} ({}{class})",
            ledger.module, ledger.outcome
        ));
    } else {
        lines.push(format!(
            "✗ Formal ledger not admitted: {} ({})",
            ledger.module, ledger.outcome
        ));
    }
    lines.push(format!(
        "{} · {} edge(s) · {} axiom(s)",
        ledger.solver,
        ledger.edges.len(),
        ledger.axioms.len()
    ));
    if let Some(profile) = &ledger.machine_profile {
        lines.push(format!(
            "machine profile: {} sha256 {} ({})",
            profile.name, profile.sha256, profile.provenance
        ));
    }
    if let Some(profile) = &ledger.host_profile {
        lines.push(format!(
            "host profile: {} sha256 {} ({})",
            profile.name, profile.sha256, profile.provenance
        ));
    }
    let lines = lines
        .into_iter()
        .map(|line| sanitize_text(&line))
        .collect();
    VerdictCard {
        lines,
        border: if !admitted {
            colors.formal_refused_border()
        } else if proved {
            colors.formal_admitted_border()
        } else {
            colors.formal_bounded_border()
        },
    }
}

fn render_card(
    anchor: usize,
    text: &str,
    card: VerdictCard,
    width: u32,
    scale: TextScale,
    line_height: u32,
    text_color: Color,
    colors: ViewColors,
) -> Option<MathBlock> {
    let pad = scale.pixels(crate::view::PADDING).max(1);
    let columns = (width.saturating_sub(pad.saturating_mul(2)) / cell_width(scale)).max(1) as usize;
    let mut lines = Vec::new();
    for line in card.lines {
        lines.extend(wrap_text(&line, columns));
    }
    let height = pad
        .saturating_mul(2)
        .saturating_add(lines.len() as u32 * line_height)
        .min(MAX_FORMAL_BLOCK_HEIGHT)
        .max(line_height);
    let mut surface = CpuSurface::new(width, height).ok()?;
    surface.fill_rect(Rect::new(0, 0, width, height), colors.card_background());
    let bottom = i32::try_from(height.saturating_sub(1)).unwrap_or(i32::MAX);
    let right = i32::try_from(width.saturating_sub(1)).unwrap_or(i32::MAX);
    surface.fill_rect(Rect::new(0, 0, width, 1), card.border);
    surface.fill_rect(Rect::new(0, bottom, width, 1), card.border);
    surface.fill_rect(Rect::new(0, 0, 1, height), card.border);
    surface.fill_rect(Rect::new(right, 0, 1, height), card.border);
    for (index, line) in lines.iter().enumerate() {
        draw_text(
            &mut surface,
            pad as i32,
            (pad + index as u32 * line_height) as i32,
            line,
            scale,
            text_color,
        );
    }
    let formula = RenderedFormula {
        width,
        height,
        baseline: line_height,
        pixels: surface.to_premultiplied_rgba(),
    };
    let first_line = text
        .get(..anchor)
        .map_or(0, |prefix| prefix.matches('\n').count());
    Some(MathBlock {
        source: anchor..anchor,
        first_line,
        last_line: first_line,
        rows: height.div_ceil(line_height).max(1) as usize,
        placement: MathPlacement::BelowLine,
        formula,
    })
}

fn wrap_text(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut lines = Vec::new();
    for source_line in text.split('\n') {
        if source_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut count = 0usize;
        for character in source_line.chars() {
            if count == columns {
                lines.push(std::mem::take(&mut current));
                count = 0;
            }
            current.push(character);
            count += 1;
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_region::is_hazard;

    #[test]
    fn formal_card_lines_sanitize_control_and_bidi_hazards() {
        let digest = "a".repeat(64);
        let ledger = format!(
            "schema = 1\nmodule = De\u{202e}mo\noutcome = admitted\nsolver = why\u{001b}3\n\
             machine_profile = per\u{200f}space\n\
             machine_profile_sha256 = {digest}\n\
             machine_profile_provenance = per\u{202e}space\n"
        );
        let card = verdict_card(&ledger, ViewColors::default());
        assert!(
            card.lines
                .iter()
                .all(|line| !line.chars().any(is_hazard)),
            "formal card kept a hazard: {:?}",
            card.lines
        );
        assert!(
            card.lines
                .iter()
                .any(|line| line.contains("De mo"))
        );
        assert!(
            card.lines
                .iter()
                .any(|line| line.contains("why 3"))
        );
    }
}
