//! Olo-Helm responsive tile strip for Composer.
//!
//! Phones (360–412 dp) keep the single-column document flow. Wide tablet and
//! desktop viewports may show live terminals, agents, and L10 modules in a
//! horizontally scrollable strip beside the editor. Tile identity accents and
//! semantic status colours stay separate: neutral slate for calm work,
//! amber for warnings, and never green for in-progress text.

use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, Hsla, IntoElement,
    MouseButton, ParentElement, Render, SharedString, Styled, Subscription, WeakEntity, Window,
    actions, px,
};

use ui::prelude::*;
use workspace::{
    Event as WorkspaceEvent, Pane, Panel, Workspace,
    dock::{DockPosition, PanelEvent},
};

actions!(
    composer_helm,
    [
        /// Focuses the Composer Helm tile strip.
        ToggleFocus
    ]
);

/// Width at or above which the optional Helm strip may appear.
pub const HELM_STRIP_MIN_WIDTH_DP: f32 = 960.0;
/// Minimum width of one Helm tile before the strip scrolls horizontally.
pub const HELM_TILE_MIN_WIDTH_DP: f32 = 220.0;
/// Height of the compact tile title strip.
pub const HELM_TILE_HEADER_HEIGHT: f32 = 26.0;

/// Neutral slate used for calm meters and in-progress work.
pub const CALM_SLATE: u32 = 0x5E6E84;
/// Lighter slate for secondary calm labels.
pub const CALM_SLATE_LIGHT: u32 = 0x8C9DB3;
/// True amber for warnings and pending approvals.
pub const WARNING_AMBER: u32 = 0xE3A008;
/// High-contrast ink that stays readable on the amber strip.
pub const WARNING_INK: u32 = 0x1A1A1A;
/// Error accent, kept distinct from the amber warning role.
pub const ERROR_RED: u32 = 0xC0392B;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerLayout {
    /// Phones and narrow split views: document blocks only.
    SingleColumn,
    /// Wide views: the document plus an optional Helm tile strip.
    HelmStrip,
}

pub fn composer_layout(viewport_width: f32) -> ComposerLayout {
    if viewport_width >= HELM_STRIP_MIN_WIDTH_DP {
        ComposerLayout::HelmStrip
    } else {
        ComposerLayout::SingleColumn
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileStatus {
    Idle,
    Running,
    Pending,
    Warning,
    Refused,
}

impl TileStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Pending => "pending",
            Self::Warning => "warning",
            Self::Refused => "refused",
        }
    }

    /// Semantic status colour. In-progress work uses calm slate, never green.
    pub fn role(self) -> ColorRole {
        match self {
            Self::Idle => ColorRole::Calm,
            Self::Running => ColorRole::Calm,
            Self::Pending => ColorRole::Warning,
            Self::Warning => ColorRole::Warning,
            Self::Refused => ColorRole::Error,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorRole {
    /// Neutral status for idle and in-progress work.
    Calm,
    /// Amber status for warnings and pending approvals.
    Warning,
    /// Error status, kept apart from amber warnings.
    Error,
}

pub fn color_role_hsla(role: ColorRole) -> Hsla {
    match role {
        ColorRole::Calm => gpui::rgb(CALM_SLATE).into(),
        ColorRole::Warning => gpui::rgb(WARNING_AMBER).into(),
        ColorRole::Error => gpui::rgb(ERROR_RED).into(),
    }
}

pub fn warning_ink_hsla() -> Hsla {
    gpui::rgb(WARNING_INK).into()
}

/// A tile in the Helm strip. `accent` is the project/module identity colour
/// and never signals status.
#[derive(Clone)]
pub struct HelmTile {
    pub key: SharedString,
    pub title: SharedString,
    pub kind: SharedString,
    pub status: TileStatus,
    pub accent: Hsla,
}

#[derive(Clone)]
struct PanelTile {
    tile: HelmTile,
    pane: WeakEntity<Pane>,
    item_index: usize,
}

fn item_kind_label(item: &dyn workspace::ItemHandle, cx: &App) -> SharedString {
    let event = item
        .telemetry_event_text(cx)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if event.contains("terminal") {
        "terminal".into()
    } else if event.contains("wayland") {
        "wayland".into()
    } else if event.contains("agent") || event.contains("assistant") {
        "agent".into()
    } else {
        "editor".into()
    }
}

fn render_tile_card(
    index: usize,
    tile: &HelmTile,
    surface: Hsla,
    border: Hsla,
    full_width: bool,
    on_click: Option<Box<dyn Fn(&mut Window, &mut App)>>,
) -> gpui::AnyElement {
    let status_color = color_role_hsla(tile.status.role());
    let status_ink = if matches!(tile.status.role(), ColorRole::Warning) {
        warning_ink_hsla()
    } else {
        gpui::white()
    };
    let header = h_flex()
        .h(gpui::px(HELM_TILE_HEADER_HEIGHT))
        .items_center()
        .gap_1()
        .px_2()
        .bg(tile.accent)
        .child(
            Label::new(tile.title.clone())
                .size(LabelSize::XSmall)
                .color(Color::Custom(gpui::white())),
        )
        .child(div().flex_1())
        .child(
            div()
                .px_1()
                .rounded_sm()
                .bg(status_color)
                .child(
                    Label::new(tile.status.label())
                        .size(LabelSize::XSmall)
                        .color(Color::Custom(status_ink)),
                ),
        );
    let body = v_flex()
        .px_2()
        .py_1()
        .gap_1()
        .child(
            Label::new(tile.kind.clone())
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        );
    let mut card = v_flex()
        .id(("composer-helm-tile", index))
        .border_1()
        .border_color(border)
        .rounded_md()
        .overflow_hidden()
        .bg(surface)
        .child(header)
        .child(body);
    if full_width {
        card = card.w_full();
    } else {
        card = card.flex_none().min_w(gpui::px(HELM_TILE_MIN_WIDTH_DP));
    }
    if let Some(handler) = on_click {
        card = card
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                handler(window, cx);
            });
    }
    card.into_any_element()
}

/// Renders the Helm strip. It is meant for wide viewports only; callers pick
/// it with [`composer_layout`] and keep phones on single-column blocks.
pub fn render_helm_strip(tiles: &[HelmTile], cx: &App) -> gpui::AnyElement {
    if tiles.is_empty() {
        return div().into_any_element();
    }
    let colors = cx.theme().colors();
    let surface = colors.elevated_surface_background;
    let border = colors.border;
    let mut strip = h_flex()
        .id("composer-helm-strip")
        .debug_selector(|| "composer-helm-strip".into())
        .w_full()
        .items_stretch()
        .gap_2()
        .p_2()
        .overflow_x_scroll();
    for (index, tile) in tiles.iter().enumerate() {
        strip = strip.child(render_tile_card(index, tile, surface, border, false, None));
    }
    strip.into_any_element()
}

/// Renders the Composer container for a viewport width in logical pixels. Phones
/// keep the document single-column. Wide views place the optional Helm strip
/// beside the document.
pub fn render_composer_shell(
    viewport_width: f32,
    document: AnyElement,
    tiles: &[HelmTile],
    cx: &App,
) -> AnyElement {
    if matches!(composer_layout(viewport_width), ComposerLayout::HelmStrip) && !tiles.is_empty() {
        return h_flex()
            .id("composer-helm-layout")
            .debug_selector(|| "composer-helm-layout".into())
            .w_full()
            .items_start()
            .child(v_flex().flex_1().min_w_0().child(document))
            .child(
                div()
                    .w(gpui::px(360.))
                    .flex_none()
                    .child(render_helm_strip(tiles, cx)),
            )
            .into_any_element();
    }
    v_flex()
        .id("composer-single-column")
        .debug_selector(|| "composer-single-column".into())
        .w_full()
        .child(document)
        .into_any_element()
}

/// Right-dock panel that shows the Helm stack of open workspace items. It
/// starts open only on wide viewports, so phones keep the single-column flow.
pub struct ComposerHelmPanel {
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    _subscriptions: Vec<Subscription>,
}

impl ComposerHelmPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: gpui::AsyncWindowContext,
    ) -> anyhow::Result<gpui::Entity<Self>> {
        let workspace_handle = workspace.clone();
        workspace.update_in(&mut cx, |workspace, _window, cx| {
            let workspace_entity = cx.entity();
            cx.new(|cx| {
                let subscription = cx.subscribe(&workspace_entity, |_, _, event, cx| {
                    if matches!(
                        event,
                        WorkspaceEvent::ItemAdded { .. }
                            | WorkspaceEvent::ItemRemoved { .. }
                            | WorkspaceEvent::ActiveItemChanged
                            | WorkspaceEvent::PaneAdded(_)
                            | WorkspaceEvent::PaneRemoved
                            | WorkspaceEvent::Activate
                    ) {
                        cx.notify();
                    }
                });
                let _ = workspace;
                Self {
                    focus_handle: cx.focus_handle(),
                    workspace: workspace_handle,
                    _subscriptions: vec![subscription],
                }
            })
        })
    }

    fn tiles(&self, cx: &App) -> Vec<PanelTile> {
        const ACCENTS: [u32; 4] = [0x2D6A9F, 0x7A4E9F, 0x2F7D6B, 0x9A6B2F];
        let Some(workspace) = self.workspace.upgrade() else {
            return Vec::new();
        };
        let workspace = workspace.read(cx);
        let active_id = workspace.active_item(cx).map(|item| item.item_id());
        let mut tiles = Vec::new();
        for pane_entity in workspace.panes() {
            let pane_weak = pane_entity.downgrade();
            for (item_index, item) in pane_entity.read(cx).items().enumerate() {
                let id = item.item_id();
                let status = if Some(id) == active_id {
                    TileStatus::Running
                } else {
                    TileStatus::Idle
                };
                tiles.push(PanelTile {
                    tile: HelmTile {
                        key: SharedString::from(format!("item-{}", id.as_u64())),
                        title: item.tab_content_text(0, cx),
                        kind: item_kind_label(item.as_ref(), cx),
                        status,
                        accent: gpui::rgb(ACCENTS[tiles.len() % ACCENTS.len()]).into(),
                    },
                    pane: pane_weak.clone(),
                    item_index,
                });
            }
        }
        tiles
    }
}

impl Focusable for ComposerHelmPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for ComposerHelmPanel {}

impl Panel for ComposerHelmPanel {
    fn persistent_name() -> &'static str {
        "Composer Helm"
    }

    fn panel_key() -> &'static str {
        "composer_helm"
    }

    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        DockPosition::Right
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Right
    }

    fn set_position(
        &mut self,
        _position: DockPosition,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn default_size(&self, _window: &Window, _cx: &App) -> gpui::Pixels {
        px(360.)
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::ListTree)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Composer Helm")
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(ToggleFocus)
    }

    fn starts_open(&self, window: &Window, _cx: &App) -> bool {
        window.viewport_size().width.as_f32() >= HELM_STRIP_MIN_WIDTH_DP
    }

    fn activation_priority(&self) -> u32 {
        1
    }
}

impl Render for ComposerHelmPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport_width = window.viewport_size().width.as_f32();
        let tiles = if matches!(composer_layout(viewport_width), ComposerLayout::HelmStrip) {
            self.tiles(cx)
        } else {
            Vec::new()
        };
        let colors = cx.theme().colors();
        let surface = colors.elevated_surface_background;
        let border = colors.border;
        let mut list = v_flex()
            .id("composer-helm-strip")
            .debug_selector(|| "composer-helm-strip".into())
            .w_full()
            .flex_1()
            .gap_2()
            .p_2()
            .overflow_y_scroll();
        for (index, entry) in tiles.iter().enumerate() {
            let pane = entry.pane.clone();
            let item_index = entry.item_index;
            let on_click = Box::new(move |window: &mut Window, cx: &mut App| {
                pane.update(cx, |pane, cx| {
                    pane.activate_item(item_index, true, true, window, cx);
                })
                .ok();
            });
            list = list.child(render_tile_card(
                index,
                &entry.tile,
                surface,
                border,
                true,
                Some(on_click),
            ));
        }
        v_flex()
            .id("composer-helm-panel")
            .size_full()
            .track_focus(&self.focus_handle)
            .when(!tiles.is_empty(), |this| this.child(list))
    }
}

/// Standalone Composer container view for a document and its live tiles.
pub struct ComposerHelmView {
    pub document: SharedString,
    pub tiles: Vec<HelmTile>,
}

impl Render for ComposerHelmView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport_width = window.viewport_size().width.as_f32();
        render_composer_shell(
            viewport_width,
            div()
                .debug_selector(|| "composer-document".into())
                .child(self.document.clone())
                .into_any_element(),
            &self.tiles,
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones_keep_single_column_and_wide_views_offer_helm() {
        for width in [360.0, 412.0, 600.0, 959.0] {
            assert_eq!(
                composer_layout(width),
                ComposerLayout::SingleColumn,
                "width {width} must stay single-column"
            );
        }
        for width in [960.0, 1280.0, 1600.0] {
            assert_eq!(
                composer_layout(width),
                ComposerLayout::HelmStrip,
                "width {width} may show the Helm strip"
            );
        }
    }

    #[test]
    fn color_roles_keep_in_progress_calm_and_warnings_amber() {
        assert_eq!(TileStatus::Running.role(), ColorRole::Calm);
        assert_eq!(TileStatus::Idle.role(), ColorRole::Calm);
        assert_eq!(TileStatus::Warning.role(), ColorRole::Warning);
        assert_eq!(TileStatus::Pending.role(), ColorRole::Warning);
        assert_eq!(TileStatus::Refused.role(), ColorRole::Error);

        let running = color_role_hsla(TileStatus::Running.role());
        let warning = color_role_hsla(TileStatus::Warning.role());
        assert_ne!(running, warning);
        assert_eq!(running, gpui::rgb(CALM_SLATE).into());
        assert_eq!(warning, gpui::rgb(WARNING_AMBER).into());
        // The amber text ink is dark, so warnings stay readable.
        assert_eq!(warning_ink_hsla(), gpui::rgb(WARNING_INK).into());
    }

    #[gpui::test]
    fn helm_strip_mounts_only_in_a_wide_composer_container(cx: &mut gpui::TestAppContext) {
        crate::tests::init_test(cx);
        let tiles = vec![
            HelmTile {
                key: "figure-1".into(),
                title: "Figure".into(),
                kind: "pty".into(),
                status: TileStatus::Running,
                accent: gpui::rgb(0x2D6A9F).into(),
            },
            HelmTile {
                key: "l10-1".into(),
                title: "Kernel".into(),
                kind: "l10".into(),
                status: TileStatus::Pending,
                accent: gpui::rgb(0x7A4E9F).into(),
            },
        ];
        let (view, cx) = cx.add_window_view(|_, _| ComposerHelmView {
            document: "# Note".into(),
            tiles,
        });

        cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(800.)));
        cx.run_until_parked();
        cx.draw(
            gpui::point(gpui::px(0.), gpui::px(0.)),
            gpui::size(gpui::px(360.), gpui::px(800.)),
            |_window, _cx| view.clone().into_any_element(),
        );
        cx.run_until_parked();
        assert!(cx.debug_bounds("composer-single-column").is_some());
        assert!(cx.debug_bounds("composer-document").is_some());
        assert!(
            cx.debug_bounds("composer-helm-strip").is_none(),
            "phones must not mount the Helm strip"
        );

        cx.simulate_resize(gpui::size(gpui::px(1280.), gpui::px(800.)));
        cx.run_until_parked();
        cx.draw(
            gpui::point(gpui::px(0.), gpui::px(0.)),
            gpui::size(gpui::px(1280.), gpui::px(800.)),
            |_window, _cx| view.clone().into_any_element(),
        );
        cx.run_until_parked();
        let layout = cx
            .debug_bounds("composer-helm-layout")
            .expect("wide view mounts the Helm layout");
        let strip = cx
            .debug_bounds("composer-helm-strip")
            .expect("wide view mounts the Helm strip");
        assert!(cx.debug_bounds("composer-single-column").is_none());
        assert!(strip.size.width > gpui::px(0.));
        assert!(strip.size.height > gpui::px(0.));
        assert_eq!(layout.size.width, gpui::px(1280.));
    }

    #[gpui::test]
    async fn helm_panel_starts_open_only_on_wide_viewports(cx: &mut gpui::TestAppContext) {
        use project::Fs as _;

        crate::tests::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.create_dir("/vault".as_ref())
            .await
            .expect("failed to create the vault");
        fs.insert_file("/vault/Note.md", b"# Note\n".to_vec())
            .await;
        let project = project::Project::test(fs.clone(), ["/vault".as_ref()], cx).await;
        let registry = project.read_with(cx, |project, _| project.languages().clone());
        registry.add(language::markdown_lang());
        let (workspace, cx) = cx
            .add_window_view(|window, cx| workspace::Workspace::test_new(project.clone(), window, cx));
        let path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("/vault/Note.md", cx)
            })
            .expect("the note is in the vault");
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
            .await
            .expect("failed to open the note");
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let panel = ComposerHelmPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("the Helm panel loads");
        cx.run_until_parked();

        cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(800.)));
        cx.run_until_parked();
        assert!(
            !cx.update(|window, cx| panel.read(cx).starts_open(window, cx)),
            "phones must not start with the Helm panel open"
        );
        cx.draw(
            gpui::point(gpui::px(0.), gpui::px(0.)),
            gpui::size(gpui::px(360.), gpui::px(800.)),
            |_window, _cx| panel.clone().into_any_element(),
        );
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("composer-helm-strip").is_none(),
            "phones must not render Helm tiles"
        );

        cx.simulate_resize(gpui::size(gpui::px(1280.), gpui::px(800.)));
        cx.run_until_parked();
        assert!(
            cx.update(|window, cx| panel.read(cx).starts_open(window, cx)),
            "wide viewports start with the Helm panel open"
        );
        cx.draw(
            gpui::point(gpui::px(0.), gpui::px(0.)),
            gpui::size(gpui::px(1280.), gpui::px(800.)),
            |_window, _cx| panel.clone().into_any_element(),
        );
        cx.run_until_parked();
        let strip = cx
            .debug_bounds("composer-helm-strip")
            .expect("wide view renders a tile for the open note");
        assert!(strip.size.width > gpui::px(0.));
        assert!(strip.size.height > gpui::px(0.));

        // Opening a second note must update the panel's tile list reactively.
        fs.insert_file("/vault/Second.md", b"# Second\n".to_vec())
            .await;
        cx.run_until_parked();
        let second_path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("/vault/Second.md", cx)
            })
            .expect("the second note is in the vault");
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(second_path, None, true, window, cx)
            })
            .await
            .expect("failed to open the second note");
        cx.run_until_parked();
        let tiles = panel.read_with(cx, |panel, cx| panel.tiles(cx));
        assert_eq!(tiles.len(), 2, "panel must reflect both open notes");
        assert_eq!(tiles[0].tile.status, TileStatus::Idle);
        assert_eq!(tiles[1].tile.status, TileStatus::Running);

        // Activating the first tile's pane index switches the active item.
        let first_pane = tiles[0].pane.clone();
        let first_index = tiles[0].item_index;
        cx.update(|window, cx| {
            first_pane
                .update(cx, |pane, cx| {
                    pane.activate_item(first_index, true, true, window, cx);
                })
                .expect("pane is alive");
        });
        cx.run_until_parked();
        let tiles = panel.read_with(cx, |panel, cx| panel.tiles(cx));
        assert_eq!(tiles[0].tile.status, TileStatus::Running);
        assert_eq!(tiles[1].tile.status, TileStatus::Idle);
    }
}
