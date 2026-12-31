//! Left sidebar: the 14 tools in four groups (格式转换 / 文档结构 / 页面编辑 /
//! 文件处理).
//!
//! Selection crossfades between rows instead of snapping, so switching tools
//! reads as motion rather than a jump.

use egui::{vec2, Color32, CornerRadius, FontFamily, FontId, Stroke, Ui, Vec2};

use crate::model::{ToolGroup, ToolId};
use crate::ui::theme::{
    self, accent, hover_fill, lerp_color, painted_font, row_text_color, SIDEBAR_ROW_H,
};

/// Sidebar width in logical points; roomy enough for labels without wasting the workspace.
const WIDTH: f32 = 220.0;

/// Height of the About entry in the footer. Two lines keep the full version visible.
const ABOUT_ROW_H: f32 = 44.0;

/// What the sidebar produced this frame.
#[derive(Debug, Default)]
pub struct SidebarOutput {
    /// Tool the user selected, if any.
    pub selected: Option<ToolId>,
    /// Appearance the user asked for, when the footer switch was used.
    pub theme: Option<bool>,
    /// The About entry was pressed.
    pub about: bool,
}

/// Draw the sidebar and report the tool / appearance the user picked.
pub fn show(
    ui: &mut Ui,
    current: ToolId,
    icon: Option<&egui::TextureHandle>,
    dark: bool,
) -> SidebarOutput {
    let mut output = SidebarOutput::default();

    let sidebar_frame = egui::Frame::new()
        .fill(theme::sidebar_fill(ui))
        .inner_margin(egui::Margin::symmetric(12, 0));
    egui::Panel::left("sparrow_sidebar")
        .resizable(false)
        .exact_size(WIDTH)
        .frame(sidebar_frame)
        .show(ui, |ui| {
            // The footer is declared first, as a bottom panel: it reserves its
            // own space so the tool list (which fills the rest) can never push
            // it out of view.
            egui::Panel::bottom("sparrow_sidebar_footer")
                .frame(egui::Frame::new().fill(theme::sidebar_fill(ui)))
                .show(ui, |ui| {
                    footer(ui, dark, &mut output);
                });

            app_header(ui, icon);
            ui.add_space(theme::GAP_XS);

            // Tight vertical rhythm. With the 6 pt default gap the list needed
            // ~700 pt and only 10 of the tools fit at the default 900x650
            // window: the last group sat below the fold with no visible scroll
            // bar, so the app looked like it shipped ten tools. Every row and
            // caption fits at the default size again (4 captions, 14 rows).
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for group in ToolGroup::ALL {
                            group_header(ui, group);
                            for tool in group.tools() {
                                if tool_row(ui, tool, tool == current) {
                                    output.selected = Some(tool);
                                }
                            }
                            ui.add_space(theme::GAP_XS);
                        }
                    });
            });
        });

    output
}

/// Sidebar footer: appearance switch and the About entry.
fn footer(ui: &mut Ui, dark: bool, output: &mut SidebarOutput) {
    ui.add_space(theme::GAP_XS);
    ui.painter().hline(
        ui.available_rect_before_wrap().x_range(),
        ui.available_rect_before_wrap().top(),
        theme::hairline(ui),
    );
    ui.add_space(theme::GAP_S);
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("外观").small().weak());
        if let Some(dark) = theme::theme_switch(ui, dark) {
            output.theme = Some(dark);
        }
    });
    ui.add_space(theme::GAP_S);
    if about_row(ui) {
        output.about = true;
    }
    ui.add_space(theme::GAP_XS);
}

/// Footer entry that opens the About dialog.
///
/// Painted rather than built from a stock button so the version can sit on the
/// right edge: a `Button` centres a single label, and the version would then
/// only be discoverable after opening the dialog. The border and hover fill
/// make it read as a button, not as the static text above it.
fn about_row(ui: &mut Ui) -> bool {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, ABOUT_ROW_H), egui::Sense::click());

    let hovered = response.hovered();
    let (fill, stroke) = if hovered {
        (
            hover_fill(ui),
            Stroke::new(1.0, accent(ui).gamma_multiply(0.45)),
        )
    } else {
        (Color32::TRANSPARENT, theme::card_stroke(ui))
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(theme::RADIUS_CTRL),
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );

    let color = if hovered {
        accent(ui)
    } else {
        row_text_color(ui)
    };
    ui.painter().text(
        rect.left_center() + vec2(10.0, -8.0),
        egui::Align2::LEFT_CENTER,
        "关于与隐私",
        FontId::new(12.5, FontFamily::Proportional),
        color,
    );
    // Keep the complete five-position version visible for support requests.
    ui.painter().text(
        rect.left_center() + vec2(10.0, 10.0),
        egui::Align2::LEFT_CENTER,
        crate::version::display(),
        FontId::new(10.5, FontFamily::Proportional),
        ui.visuals().weak_text_color(),
    );

    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.clicked()
}

/// App badge: icon, wordmark and a short product promise.
fn app_header(ui: &mut Ui, icon: Option<&egui::TextureHandle>) {
    ui.add_space(theme::GAP_M);
    ui.horizontal(|ui| {
        if let Some(texture) = icon {
            ui.add(
                egui::Image::from_texture(texture)
                    .fit_to_exact_size(vec2(38.0, 38.0))
                    .corner_radius(CornerRadius::same(10)),
            );
            ui.add_space(theme::GAP_S);
        }
        ui.vertical(|ui| {
            ui.label(
                egui::RichText::new("轻雀 PDF")
                    .strong()
                    .text_style(egui::TextStyle::Heading),
            );
            ui.label(egui::RichText::new("本地 PDF 工具箱").small().weak());
        });
    });
    ui.add_space(theme::GAP_XS);
}

fn group_header(ui: &mut Ui, group: ToolGroup) {
    ui.add_space(8.0);
    ui.label(egui::RichText::new(group.label()).small().weak());
}

/// One tool entry: hand-painted so the selected state can animate.
fn tool_row(ui: &mut Ui, tool: ToolId, active: bool) -> bool {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, SIDEBAR_ROW_H), egui::Sense::click());

    // Crossfade the selection tint; egui drives this value toward the target.
    let t = ui
        .ctx()
        .animate_bool_responsive(ui.scope_id().with(("tool-row", tool)), active);

    if active || response.hovered() {
        let fill = if active {
            theme::accent_soft(ui)
        } else {
            hover_fill(ui)
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(theme::RADIUS_CTRL), fill);
    }

    // Leading indicator bar, fading in with the selection.
    if t > 0.01 {
        let bar = egui::Rect::from_min_size(
            rect.min + vec2(2.0, (rect.height() - 14.0) / 2.0),
            Vec2::new(3.0, 14.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), accent(ui).gamma_multiply(t));
    }

    let color = if active {
        lerp_color(row_text_color(ui), accent(ui), 0.35 + 0.65 * t)
    } else {
        row_text_color(ui)
    };
    let marker = rect.left_center() + vec2(13.0, 0.5);
    ui.painter().circle_filled(
        marker,
        2.5,
        if active {
            accent(ui)
        } else {
            ui.visuals().weak_text_color().gamma_multiply(0.55)
        },
    );
    let text_pos = rect.left_center() + vec2(24.0, 0.5);
    ui.painter().text(
        text_pos,
        egui::Align2::LEFT_CENTER,
        tool.label(),
        painted_font(ui),
        color,
    );

    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.clicked()
}
