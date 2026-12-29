//! L10 Stage C GPUI host renderer: mounts the retained-tree UI that an
//! untrusted `.avm` v3 cell describes through `UI_TAG_DESCRIBE` /
//! `UI_TAG_PATCH`.
//!
//! The wire grammar and host policy live in `host_protocol`, shared with the
//! Tier-0 CPU renderer. This file renders closed `Kind::{Panel, Label, Button,
//! Math}` nodes as GPUI elements, with `Math` routed through
//! `math_render::PreparedMath`. Style tokens resolve against the host policy,
//! and pinned tokens are applied last so the mount boundary stays the last
//! writer.

use std::sync::Arc;

use gpui::{AnyElement, App, IntoElement, MouseButton, ParentElement, Styled, Window, hsla, px, rgb};
use math_render::{MathElement, MathStyle};
use ui::prelude::*;

pub use host_protocol::{
    Applied, Element, Kind, L10Content, L10Stream, LFI_MESSAGE, LFI_RING_CONTROL,
    LFI_RING_FULL, LFI_RING_GENERATION, LFI_RING_INDEX, LFI_RING_SLOT_LENGTH, LFI_UI_FRAME,
    LFI_UI_KIND, LFI_UI_NODE, LFI_UI_TOKEN, MAX_DEPTH, MAX_FIELDS, MAX_MESSAGE_BYTES, MAX_NODES,
    Message, Mount, Mounted, NodeId, Patch, Policy, RING_CONTROL_BYTES, RingLayout, TokenRule, Wire,
    describe_message, host_policy, mount, patch_message, parse_l10_content, parse_l10_info,
    ring_init, ring_pop, ring_push, with_l10_rolled_up, L10Spec, UI_TAG_DESCRIBE,
    UI_TAG_PATCH,
};

use super::{MATH_FONT_SCALE, prepared_math};

/// Replace control and bidi-format characters in untrusted module text with
/// spaces. Line breaks stay because labels lay them out as explicit breaks,
/// not host-chrome hazards.
pub fn sanitize_ui_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character == '\n' || !is_ui_hazard(character) {
                character
            } else {
                ' '
            }
        })
        .collect()
}

fn is_ui_hazard(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Callback fired when a mounted L10 `Kind::Button` node is clicked.
pub type L10ButtonHandler = Arc<dyn Fn(NodeId, &mut Window, &mut App)>;

/// Renders one mounted L10 node subtree. `Math` nodes route straight through
/// `math_render::PreparedMath`; when the compile is still pending the LaTeX
/// source stands in.
pub fn render_node(
    mount: &Mount,
    id: NodeId,
    content: &L10Content,
    cx: &mut App,
) -> AnyElement {
    render_node_with_handler(mount, id, content, None, cx)
}

/// Renders one mounted L10 node subtree, forwarding `Kind::Button` clicks to
/// `on_button_click`.
pub fn render_node_with_handler(
    mount: &Mount,
    id: NodeId,
    content: &L10Content,
    on_button_click: Option<&L10ButtonHandler>,
    cx: &mut App,
) -> AnyElement {
    let Some(node) = mount.get(id) else {
        return gpui::div().into_any_element();
    };
    match node.kind {
        Kind::Panel => {
            let gap = node.style.get("gap").copied().unwrap_or(4) as f32;
            let padding = node.style.get("padding").copied().unwrap_or(4) as f32;
            let mut panel = gpui::div()
                .flex()
                .flex_col()
                .gap(px(gap))
                .p(px(padding))
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border);
            for child in &node.children {
                panel = panel.child(render_node_with_handler(
                    mount,
                    *child,
                    content,
                    on_button_click,
                    cx,
                ));
            }
            panel.into_any_element()
        }
        Kind::Label => {
            let content_id = node.style.get("content").copied().unwrap_or(0);
            let text = sanitize_ui_text(content.label(content_id));
            gpui::div()
                .text_color(cx.theme().colors().text)
                .child(text)
                .into_any_element()
        }
        Kind::Button => {
            let content_id = node.style.get("content").copied().unwrap_or(0);
            let text = sanitize_ui_text(content.label(content_id));
            let mut button = gpui::div()
                .id(("l10-button", id))
                .px(px(10.0))
                .py(px(4.0))
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border)
                .bg(hsla(0.0, 0.0, 0.5, 0.12))
                .text_color(cx.theme().colors().text)
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(text);
            if let Some(handler) = on_button_click.cloned() {
                button = button.on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    handler(id, window, cx);
                });
            }
            button.into_any_element()
        }
        Kind::Math => {
            let content_id = node.style.get("content").copied().unwrap_or(0);
            let source = content.math(content_id).to_string();
            if source.is_empty() {
                return gpui::div().into_any_element();
            }
            let font_size = node.style.get("size").copied().unwrap_or(16) as f32;
            let source: gpui::SharedString = source.into();
            if let Some(prepared) = prepared_math(&source, MathStyle::Display, cx) {
                let math_em = font_size * MATH_FONT_SCALE;
                MathElement::new(prepared, math_em, cx.theme().colors().text).into_any_element()
            } else {
                let display_source = sanitize_ui_text(&source);
                gpui::div()
                    .text_color(cx.theme().colors().text)
                    .child(display_source)
                    .into_any_element()
            }
        }
    }
}

/// Renders the whole mounted tree, rooted at node 0.
pub fn render_mount(mount: &Mount, content: &L10Content, cx: &mut App) -> AnyElement {
    render_mount_with_handler(mount, content, None, cx)
}

/// Renders the whole mounted tree, routing `Kind::Button` clicks to
/// `on_button_click`.
pub fn render_mount_with_handler(
    mount: &Mount,
    content: &L10Content,
    on_button_click: Option<L10ButtonHandler>,
    cx: &mut App,
) -> AnyElement {
    match mount.root() {
        Some(root) => render_node_with_handler(mount, root.id, content, on_button_click.as_ref(), cx),
        None => gpui::div().into_any_element(),
    }
}

/// Renders the inline fail-closed diagnostic for a refused L10 frame, so a bad
/// token or node id stays inside the module's block and leaves host chrome
/// untouched.
pub fn render_refusal(error: &str) -> AnyElement {
    let ink: gpui::Hsla = rgb(0x1A1A1A).into();
    gpui::div()
        .px(px(8.0))
        .py(px(4.0))
        .rounded_md()
        .bg(rgb(0xE3A008))
        .text_color(ink)
        .child(format!("L10 refused: {}", sanitize_ui_text(error)))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(element: Element) -> Message {
        describe_message(&element)
    }

    #[test]
    fn l10_text_sanitizes_control_and_bidi_hazards() {
        assert_eq!(
            sanitize_ui_text("ok\u{202e}x\u{001b}\nline"),
            "ok x \nline"
        );
    }

    #[gpui::test]
    fn a_mounted_tree_and_a_refusal_paint_inside_a_window(cx: &mut gpui::TestAppContext) {
        crate::tests::init_test(cx);
        let tree = Element::new(Kind::Panel)
            .set("gap", 8)
            .child(Element::new(Kind::Label).set("content", 1))
            .child(Element::new(Kind::Button).set("content", 2))
            .child(Element::new(Kind::Math).set("content", 3));
        let policy = host_policy();
        let mount = Mount::from_message(&describe(tree), &policy).expect("a valid description");
        let mut content = L10Content::default();
        content.labels.insert(1, "Status".to_string());
        content.labels.insert(2, "Run".to_string());
        content.math.insert(3, "x + 1".to_string());
        let refusal = format!("{LFI_UI_TOKEN} unknown style token");

        struct L10Probe {
            mount: Mount,
            content: L10Content,
            refusal: String,
        }
        impl gpui::Render for L10Probe {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                gpui::div()
                    .flex()
                    .flex_col()
                    .child(
                        gpui::div()
                            .debug_selector(|| "l10-mount".into())
                            .child(render_mount(&self.mount, &self.content, cx)),
                    )
                    .child(
                        gpui::div()
                            .debug_selector(|| "l10-refusal".into())
                            .child(render_refusal(&self.refusal)),
                    )
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| L10Probe {
            mount,
            content,
            refusal,
        });
        cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(800.)));
        cx.run_until_parked();
        cx.draw(
            gpui::point(gpui::px(0.), gpui::px(0.)),
            gpui::size(gpui::px(360.), gpui::px(800.)),
            |_window, _cx| view.clone().into_any_element(),
        );
        cx.run_until_parked();
        let mounted = cx
            .debug_bounds("l10-mount")
            .expect("the mounted L10 tree paints");
        let refusal = cx
            .debug_bounds("l10-refusal")
            .expect("the refusal diagnostic paints");
        assert!(mounted.size.height > gpui::px(0.));
        assert!(refusal.size.height > gpui::px(0.));
    }
}
