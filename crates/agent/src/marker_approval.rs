//! Approval hook for marker-scoped agent edits of Composer markdown documents.
//!
//! A Composer document uses `#id` markers to grant an agent edit capability
//! over the span each marker covers. The edit pipeline refuses edits that fall
//! outside every marker span and stages in-span edits instead of changing the
//! buffer. The host UI installs a router that stores the pending proposal and
//! shows the Accept/Reject strip.

use std::{ops::Range, sync::Arc};

use gpui::{App, Entity, Global};
use language::{Buffer, LanguageName};

const MARKDOWN: &str = "Markdown";

/// Rule for one marker-scoped edit before it reaches the buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkerEditTarget {
    /// The buffer is not a marked Composer document; edit it directly.
    Unscoped,
    /// The edit lies inside the span of this marker; stage it for approval.
    Marker(String),
}

/// Host hook that stores a marker-scoped proposal and shows it for approval.
pub trait MarkerApprovalRouter: 'static {
    /// Stage `replacement` for the matched `range` inside `marker_id`. The
    /// buffer must stay unchanged until the user accepts the proposal.
    fn stage(
        &self,
        buffer: &Entity<Buffer>,
        marker_id: &str,
        range: Range<usize>,
        replacement: &str,
        cx: &mut App,
    ) -> Result<(), String>;
}

struct MarkerApprovalRouterGlobal {
    router: Arc<dyn MarkerApprovalRouter>,
}

impl Global for MarkerApprovalRouterGlobal {}

/// Install the host approval router. Call once at application start.
pub fn set_marker_approval_router(cx: &mut App, router: Arc<dyn MarkerApprovalRouter>) {
    cx.set_global(MarkerApprovalRouterGlobal { router });
}

/// Classify an edit against the buffer's marker spans. Returns
/// [`MarkerEditTarget::Unscoped`] for non-markdown buffers and markdown
/// documents with no `#id` markers. Edits that overlap markers or fall
/// outside every span are refused.
pub(crate) fn marker_edit_target(
    buffer: &Entity<Buffer>,
    range: Range<usize>,
    cx: &App,
) -> Result<MarkerEditTarget, String> {
    let document = buffer.read_with(cx, |buffer, _| {
        let is_markdown = buffer
            .language()
            .is_some_and(|language| language.name() == LanguageName::new(MARKDOWN));
        is_markdown.then(|| buffer.text())
    });
    let Some(document) = document else {
        return Ok(MarkerEditTarget::Unscoped);
    };
    marker_edit_target_in_text(&document, &range)
}

fn marker_edit_target_in_text(
    document: &str,
    range: &Range<usize>,
) -> Result<MarkerEditTarget, String> {
    let spans = mathed_code_tree::marker_spans(document);
    if spans.is_empty() {
        return Ok(MarkerEditTarget::Unscoped);
    }
    if let Some((marker_id, _)) = spans
        .iter()
        .find(|(_, span)| range.start >= span.start && range.end <= span.end)
    {
        return Ok(MarkerEditTarget::Marker(marker_id.clone()));
    }
    Err(format!(
        "agent edit {range:?} is outside the #id marker spans; \
         marker anchors cannot be edited"
    ))
}

/// Stage a marker-scoped edit through the installed router. Fails closed when
/// no router is installed.
pub(crate) fn stage_marker_edit(
    buffer: &Entity<Buffer>,
    marker_id: &str,
    range: Range<usize>,
    replacement: &str,
    cx: &mut App,
) -> Result<(), String> {
    let router = cx
        .try_global::<MarkerApprovalRouterGlobal>()
        .map(|global| global.router.clone())
        .ok_or_else(|| {
            "no approval UI is installed to approve marker-scoped agent edits".to_owned()
        })?;
    router.stage(buffer, marker_id, range, replacement, cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_edits_are_routed_only_inside_a_marker_span() {
        let document = "#sec Hello #end\nplain";
        assert_eq!(
            marker_edit_target_in_text(document, &(5..10)).expect("in span"),
            MarkerEditTarget::Marker("sec".to_owned())
        );
        let out_of_span = marker_edit_target_in_text(document, &(0..4));
        assert!(
            matches!(out_of_span, Err(ref error) if error.contains("outside the #id marker spans")),
            "editing the marker anchor must be refused: {out_of_span:?}"
        );
        assert!(marker_edit_target_in_text(document, &(11..16)).is_err());
        assert!(marker_edit_target_in_text("plain text", &(0..5)).is_ok());
        assert_eq!(
            marker_edit_target_in_text("plain text", &(0..5)).expect("unscoped"),
            MarkerEditTarget::Unscoped
        );
    }
}
