//! Marker-scoped agent edits and inline approval strips for Composer.
//!
//! A `#id` marker grants an agent edit capability over the span that the
//! marker covers. Proposals outside that span are refused before any buffer
//! edit can happen. Pending proposals render an Olo-style amber strip with
//! Accept and Reject actions; accepted edits land as one buffer transaction
//! tagged with agent origin so Loro records a single agent commit.

use std::ops::Range;

use collections::HashMap;
use gpui::{
    AnyElement, App, ClickEvent, Entity, EntityId, Global, IntoElement, ParentElement,
    SharedString, Styled, Window,
};
use language::Buffer;
use ui::prelude::*;

use crate::composer_helm::{WARNING_AMBER, WARNING_INK, warning_ink_hsla};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalError {
    NoDocument,
    InvalidMarkerId(String),
    UnknownMarker(String),
    InvalidRange {
        range: Range<usize>,
        document_len: usize,
    },
    NotCharBoundary {
        offset: usize,
    },
    OutOfSpan {
        granted: Range<usize>,
        requested: Range<usize>,
    },
    AlreadyPending(String),
}

impl std::fmt::Display for ApprovalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDocument => write!(formatter, "the editor has no single document buffer"),
            Self::InvalidMarkerId(id) => write!(formatter, "invalid marker id {id:?}"),
            Self::UnknownMarker(id) => write!(formatter, "marker #{id} has no span"),
            Self::InvalidRange {
                range,
                document_len,
            } => write!(
                formatter,
                "edit range {:?} is outside the document of {document_len} bytes",
                range
            ),
            Self::NotCharBoundary { offset } => {
                write!(formatter, "offset {offset} is not a UTF-8 char boundary")
            }
            Self::OutOfSpan { granted, requested } => write!(
                formatter,
                "edit range {:?} is outside the granted marker span {:?}",
                requested, granted
            ),
            Self::AlreadyPending(marker_id) => write!(
                formatter,
                "marker #{marker_id} already has a pending agent edit"
            ),
        }
    }
}

impl std::error::Error for ApprovalError {}

/// An attenuated edit capability over the span covered by one `#id` marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkerSliceCap {
    marker_id: String,
    span: Range<usize>,
}

impl MarkerSliceCap {
    /// Grant an edit capability over the first `#id` marker in `document`.
    pub fn grant(document: &str, marker_id: &str) -> Result<Self, ApprovalError> {
        if marker_id.is_empty() || !marker_id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(ApprovalError::InvalidMarkerId(marker_id.to_owned()));
        }
        let span = mathed_code_tree::marker_span(document, marker_id)
            .ok_or_else(|| ApprovalError::UnknownMarker(marker_id.to_owned()))?;
        Ok(Self {
            marker_id: marker_id.to_owned(),
            span,
        })
    }

    pub fn marker_id(&self) -> &str {
        &self.marker_id
    }

    pub fn span(&self) -> Range<usize> {
        self.span.clone()
    }

    /// True when `range` stays inside the granted span. Marker anchors are
    /// outside the span, so an edit can never remove them.
    pub fn contains(&self, range: &Range<usize>) -> bool {
        range.start <= range.end
            && range.start >= self.span.start
            && range.end <= self.span.end
    }
}

/// A proposed agent edit inside a marker span. The document is not changed
/// until the proposal is accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingAgentEdit {
    cap: MarkerSliceCap,
    before: String,
    after: String,
    range: Range<usize>,
    replacement: String,
}

impl PendingAgentEdit {
    /// Propose replacing `range` with `replacement`. The range must lie inside
    /// the marker span and on UTF-8 char boundaries.
    pub fn propose(
        document: &str,
        cap: &MarkerSliceCap,
        range: Range<usize>,
        replacement: &str,
    ) -> Result<Self, ApprovalError> {
        let document_len = document.len();
        if range.start > range.end || range.end > document_len {
            return Err(ApprovalError::InvalidRange { range, document_len });
        }
        for offset in [range.start, range.end] {
            if !document.is_char_boundary(offset) {
                return Err(ApprovalError::NotCharBoundary { offset });
            }
        }
        if !cap.contains(&range) {
            return Err(ApprovalError::OutOfSpan {
                granted: cap.span(),
                requested: range,
            });
        }
        let mut after = String::with_capacity(
            document_len - (range.end - range.start) + replacement.len(),
        );
        after.push_str(
            document
                .get(..range.start)
                .ok_or(ApprovalError::NotCharBoundary { offset: range.start })?,
        );
        after.push_str(replacement);
        after.push_str(
            document
                .get(range.end..)
                .ok_or(ApprovalError::NotCharBoundary { offset: range.end })?,
        );
        Ok(Self {
            cap: cap.clone(),
            before: document.to_owned(),
            after,
            range,
            replacement: replacement.to_owned(),
        })
    }

    pub fn cap(&self) -> &MarkerSliceCap {
        &self.cap
    }

    pub fn range(&self) -> Range<usize> {
        self.range.clone()
    }

    pub fn replacement(&self) -> &str {
        &self.replacement
    }

    pub fn original_text(&self) -> &str {
        &self.before
    }

    pub fn proposed_text(&self) -> &str {
        &self.after
    }

    /// The single byte delta the accepted edit applies to the document.
    pub fn delta(&self) -> Option<mathed_code_tree::ByteDelta> {
        mathed_code_tree::diff_delta(&self.before, &self.after)
    }

    /// Character operations from the current text to the proposal, using the
    /// same streaming diff the agent edit pipeline uses.
    pub fn char_operations(&self) -> Vec<streaming_diff::CharOperation> {
        let mut diff = streaming_diff::StreamingDiff::new(self.before.clone());
        let mut operations = diff.push_new(&self.after);
        operations.extend(diff.finish());
        operations
    }

    /// Compact `+inserted -deleted` byte summary for the approval strip.
    pub fn summary(&self) -> String {
        match self.delta() {
            Some(delta) => format!("+{} -{}", delta.inserted.len(), delta.range.len()),
            None => "+0 -0".to_owned(),
        }
    }

    /// Compact single-line summary plus short before/after snippet for display
    /// in the inline approval strip.
    pub fn preview(&self) -> String {
        let Some(delta) = self.delta() else {
            return "+0 -0".to_owned();
        };
        let removed = truncate_snippet(&self.before[delta.range.clone()], 24);
        let inserted = truncate_snippet(&delta.inserted, 24);
        format!(
            "+{} -{} · \"{removed}\" → \"{inserted}\"",
            delta.inserted.len(),
            delta.range.len()
        )
    }
}

fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let single_line = text.replace('\n', "↵").replace('\r', "");
    let mut chars = single_line.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

/// Pending marker-scoped edits, keyed by the document buffer and marker id.
/// The store is global so the agent edit pipeline can stage a proposal on the
/// buffer without holding an editor handle; every editor showing that buffer
/// renders the strip from here.
#[derive(Default)]
pub struct PendingApprovals {
    by_buffer: HashMap<(EntityId, String), PendingAgentEdit>,
}

impl Global for PendingApprovals {}

/// Stage `replacement` for `range` inside the marker span on `buffer`. The
/// buffer is not changed until [`accept_buffer_agent_edit`] runs.
pub(crate) fn propose_on_buffer(
    buffer: &Entity<Buffer>,
    marker_id: &str,
    range: Range<usize>,
    replacement: &str,
    cx: &mut App,
) -> Result<(), ApprovalError> {
    let document = buffer.read_with(cx, |buffer, _| buffer.text());
    let cap = MarkerSliceCap::grant(&document, marker_id)?;
    let proposal = PendingAgentEdit::propose(&document, &cap, range, replacement)?;
    let key = (buffer.entity_id(), marker_id.to_owned());
    let store = cx.default_global::<PendingApprovals>();
    if store.by_buffer.contains_key(&key) {
        return Err(ApprovalError::AlreadyPending(marker_id.to_owned()));
    }
    store.by_buffer.insert(key, proposal);
    Ok(())
}

/// Pending proposals for one document buffer, sorted by marker id.
pub(crate) fn pending_for_buffer(
    buffer_id: EntityId,
    cx: &App,
) -> Vec<(String, PendingAgentEdit)> {
    let Some(store) = cx.try_global::<PendingApprovals>() else {
        return Vec::new();
    };
    let mut pending: Vec<_> = store
        .by_buffer
        .iter()
        .filter(|((id, _), _)| *id == buffer_id)
        .map(|((_, marker_id), edit)| (marker_id.clone(), edit.clone()))
        .collect();
    pending.sort_by(|left, right| left.0.cmp(&right.0));
    pending
}

pub(crate) fn pending_edit(
    buffer_id: EntityId,
    marker_id: &str,
    cx: &App,
) -> Option<PendingAgentEdit> {
    cx.try_global::<PendingApprovals>()
        .and_then(|store| store.by_buffer.get(&(buffer_id, marker_id.to_owned()))) 
        .cloned()
}

/// Remove and return one pending proposal after it is accepted or rejected.
pub(crate) fn remove_pending(
    buffer_id: EntityId,
    marker_id: &str,
    cx: &mut App,
) -> Option<PendingAgentEdit> {
    cx.default_global::<PendingApprovals>()
        .by_buffer
        .remove(&(buffer_id, marker_id.to_owned()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalStatus {
    Pending,
    Accepted,
    Rejected,
    Refused,
}

impl ApprovalStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Refused => "refused",
        }
    }

    /// Pending proposals show Accept and Reject; settled strips are read-only.
    pub fn accepts_input(self) -> bool {
        matches!(self, Self::Pending)
    }
}

/// Render an inline approval strip for a pending agent edit. Pending strips
/// use the amber warning role with dark ink and show one-tap Accept and Reject
/// buttons.
pub fn render_approval_strip(
    marker_id: impl Into<SharedString>,
    summary: impl Into<SharedString>,
    status: ApprovalStatus,
    on_accept: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_reject: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let marker_id = marker_id.into();
    let strip_id = SharedString::from(format!("composer-approval-strip-{marker_id}"));
    let accept_id = SharedString::from(format!("composer-approval-accept-{marker_id}"));
    let reject_id = SharedString::from(format!("composer-approval-reject-{marker_id}"));
    let ink = warning_ink_hsla();
    let mut strip = h_flex()
        .id(strip_id)
        .w_full()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .bg(gpui::rgb(WARNING_AMBER))
        .child(
            Label::new(marker_id)
                .size(LabelSize::XSmall)
                .color(Color::Custom(ink)),
        )
        .child(
            Label::new(summary.into())
                .size(LabelSize::XSmall)
                .color(Color::Custom(ink)),
        )
        .child(div().flex_1())
        .child(
            Label::new(status.label())
                .size(LabelSize::XSmall)
                .color(Color::Custom(ink)),
        );
    if status.accepts_input() {
        let button_bg: gpui::Hsla = gpui::rgb(WARNING_INK).into();
        let button_hover_bg: gpui::Hsla = gpui::rgb(0x2F2F2F).into();
        let button_fg: gpui::Hsla = gpui::white();
        strip = strip
            .child(
                div()
                    .id(accept_id)
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(button_bg)
                    .hover(move |style| style.bg(button_hover_bg))
                    .cursor_pointer()
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |event, window, cx| {
                        cx.stop_propagation();
                        on_accept(event, window, cx);
                    })
                    .child(
                        Label::new("Accept")
                            .size(LabelSize::XSmall)
                            .color(Color::Custom(button_fg)),
                    ),
            )
            .child(
                div()
                    .id(reject_id)
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(button_bg)
                    .hover(move |style| style.bg(button_hover_bg))
                    .cursor_pointer()
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |event, window, cx| {
                        cx.stop_propagation();
                        on_reject(event, window, cx);
                    })
                    .child(
                        Label::new("Reject")
                            .size(LabelSize::XSmall)
                            .color(Color::Custom(button_fg)),
                    ),
            );
    }
    strip.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composer_helm::WARNING_INK;

    #[test]
    fn marker_cap_grants_only_the_marker_span() {
        let document = "#sec Hello #end";
        let cap = MarkerSliceCap::grant(document, "sec").expect("marker span");
        assert_eq!(cap.marker_id(), "sec");
        assert_eq!(cap.span(), 4..11);
        assert_eq!(
            document.get(cap.span()).expect("span text"),
            " Hello ",
            "marker anchors stay outside the span"
        );
        assert!(cap.contains(&(5..10)));
        assert!(!cap.contains(&(0..4)), "start marker cannot be edited");
        assert!(!cap.contains(&(11..15)), "end marker cannot be edited");
    }

    #[test]
    fn paired_statement_markers_define_the_span() {
        let document = "#a Suzuri #b \\def(#a,#b, name: \"title\")\n#c tail";
        let cap = MarkerSliceCap::grant(document, "a").expect("paired span");
        assert_eq!(
            document.get(cap.span()).expect("span text"),
            " Suzuri "
        );
    }

    #[test]
    fn proposal_inside_span_builds_byte_delta_and_outside_span_is_refused() {
        let document = "#sec Hello #end";
        let cap = MarkerSliceCap::grant(document, "sec").expect("marker span");
        let proposal =
            PendingAgentEdit::propose(document, &cap, 5..10, "Hi").expect("valid proposal");
        assert_eq!(proposal.original_text(), document);
        assert_eq!(proposal.proposed_text(), "#sec Hi #end");
        assert_eq!(proposal.range(), 5..10);
        assert_eq!(proposal.replacement(), "Hi");
        let delta = proposal.delta().expect("proposal changes the text");
        let mut rebuilt = proposal.original_text().to_owned();
        rebuilt.replace_range(delta.range.clone(), &delta.inserted);
        assert_eq!(rebuilt, proposal.proposed_text());

        assert_eq!(proposal.summary(), "+1 -4");
        assert_eq!(proposal.preview(), "+1 -4 · \"ello\" → \"i\"");
        let mut streamed = String::new();
        let mut cursor = 0usize;
        for operation in proposal.char_operations() {
            match operation {
                streaming_diff::CharOperation::Insert { text } => streamed.push_str(&text),
                streaming_diff::CharOperation::Delete { bytes } => cursor += bytes,
                streaming_diff::CharOperation::Keep { bytes } => {
                    streamed.push_str(&proposal.original_text()[cursor..cursor + bytes]);
                    cursor += bytes;
                }
            }
        }
        assert_eq!(streamed, proposal.proposed_text());

        let refused = PendingAgentEdit::propose(document, &cap, 0..4, "x");
        assert!(matches!(refused, Err(ApprovalError::OutOfSpan { .. })));
        let after_end = PendingAgentEdit::propose(document, &cap, 11..15, "x");
        assert!(matches!(after_end, Err(ApprovalError::OutOfSpan { .. })));
        let bad_range = PendingAgentEdit::propose(document, &cap, 12..12, "x");
        assert!(matches!(bad_range, Err(ApprovalError::OutOfSpan { .. })));
        let unicode_document = "#sec é #end";
        let unicode_cap = MarkerSliceCap::grant(unicode_document, "sec").expect("marker span");
        let char_boundary =
            PendingAgentEdit::propose(unicode_document, &unicode_cap, 5..6, "x");
        assert!(matches!(
            char_boundary,
            Err(ApprovalError::NotCharBoundary { offset: 6 })
        ));
    }

    #[test]
    fn unknown_and_invalid_markers_are_refused() {
        assert_eq!(
            MarkerSliceCap::grant("#sec hi #end", "next"),
            Err(ApprovalError::UnknownMarker("next".to_owned()))
        );
        assert_eq!(
            MarkerSliceCap::grant("#sec hi #end", ""),
            Err(ApprovalError::InvalidMarkerId(String::new()))
        );
        assert_eq!(
            MarkerSliceCap::grant("#sec hi #end", "a-b"),
            Err(ApprovalError::InvalidMarkerId("a-b".to_owned()))
        );
    }

    #[test]
    fn approval_statuses_keep_pending_interactive() {
        assert!(ApprovalStatus::Pending.accepts_input());
        assert!(!ApprovalStatus::Accepted.accepts_input());
        assert!(!ApprovalStatus::Rejected.accepts_input());
        assert!(!ApprovalStatus::Refused.accepts_input());
        assert_eq!(ApprovalStatus::Pending.label(), "pending");
        assert_eq!(ApprovalStatus::Refused.label(), "refused");
        assert_eq!(WARNING_AMBER, 0xE3A008);
        assert_eq!(WARNING_INK, 0x1A1A1A);
        assert_eq!(warning_ink_hsla(), gpui::rgb(WARNING_INK).into());
    }
}
