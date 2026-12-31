//! Bottom bar: task state, result card, and the primary action.
//!
//! One sticky region below the content. The state signal (dot + label) sits on
//! the left of the action row; the result card appears above it only once a
//! task finished, so idle sessions keep the full window for content.

use egui::{RichText, Ui};

use crate::model::{ConflictPolicy, TaskState, ToolId};
use crate::ui::panels::{PanelAction, PanelView};
use crate::ui::theme;

pub fn show(
    ui: &mut Ui,
    state: &TaskState,
    view: &PanelView,
    busy_elsewhere: Option<ToolId>,
    session_conflict: Option<ConflictPolicy>,
) -> PanelAction {
    let mut action = PanelAction::None;

    // Match the content gutter and give the sticky region its own quiet surface.
    let frame = egui::Frame::side_top_panel(ui.style())
        .fill(theme::card_fill(ui))
        .inner_margin(egui::Margin {
            left: 24,
            right: 24,
            top: 8,
            bottom: 10,
        });

    egui::Panel::bottom("sparrow_bottom")
        .frame(frame)
        .show(ui, |ui| {
            if theme::result_area(ui, state) == theme::ResultAction::RetryInDocuments {
                action = PanelAction::RetryInDocuments;
            }

            let rect = ui.available_rect_before_wrap();
            ui.painter()
                .hline(rect.x_range(), rect.top(), theme::hairline(ui));
            ui.add_space(theme::GAP_S);

            ui.horizontal(|ui| {
                theme::status_dot(ui, dot_color(ui, state));
                ui.label(RichText::new(state_label(state)).strong());

                if let TaskState::Running { progress, message } = state {
                    ui.add_space(theme::GAP_S);
                    ui.add(
                        egui::ProgressBar::new(*progress)
                            .desired_width(140.0)
                            .show_percentage(),
                    );
                    ui.add_sized(
                        [120.0, 24.0],
                        egui::Label::new(RichText::new(message).color(theme::hint_color(ui)))
                            .truncate(),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let busy = state.is_busy();
                    let clickable = !busy && busy_elsewhere.is_none() && view.can_run;
                    if theme::primary_button(ui, "开始执行", clickable).clicked() && clickable {
                        action = PanelAction::Run;
                    }
                    // A task started from another tool remains cancellable here.
                    if busy || busy_elsewhere.is_some() {
                        if theme::button(ui, "取消").clicked() {
                            action = PanelAction::Cancel;
                        }
                        ui.spinner();
                    }
                });
            });

            let show_guidance = busy_elsewhere.is_some()
                || (!state.is_busy() && !view.can_run)
                || session_conflict.is_some();
            if show_guidance {
                ui.add_space(theme::GAP_XS);
                ui.horizontal_wrapped(|ui| {
                    if let Some(running) = busy_elsewhere {
                        theme::hint(
                            ui,
                            &format!("「{}」处理中，完成后可执行当前工具", running.label()),
                        );
                    } else if !state.is_busy() && !view.can_run {
                        theme::hint(ui, view.hint);
                    }

                    if let Some(policy) = session_conflict {
                        ui.label(
                            RichText::new(format!("同名文件：{}", conflict_label(policy)))
                                .small()
                                .color(theme::hint_color(ui)),
                        );
                        if theme::small_button(ui, "重置")
                            .on_hover_text("恢复为「每次都询问」")
                            .clicked()
                        {
                            action = PanelAction::ClearConflictPolicy;
                        }
                    }
                });
            }
        });

    action
}

/// What the remembered answer does, in the words the dialog used.
fn conflict_label(policy: ConflictPolicy) -> &'static str {
    match policy {
        ConflictPolicy::Report => "每次询问",
        ConflictPolicy::Overwrite => "覆盖",
        ConflictPolicy::Unique => "另存为新文件",
    }
}

fn state_label(state: &TaskState) -> &'static str {
    match state {
        TaskState::Idle => "空闲",
        TaskState::Validating => "校验中",
        TaskState::Ready => "就绪",
        TaskState::Running { .. } => "处理中",
        TaskState::Done { .. } => "完成",
        TaskState::Failed { .. } => "失败",
        TaskState::Cancelled => "已取消",
    }
}

fn dot_color(ui: &Ui, state: &TaskState) -> egui::Color32 {
    match state {
        TaskState::Idle | TaskState::Cancelled => ui.visuals().weak_text_color(),
        TaskState::Validating => theme::warning(ui),
        TaskState::Ready | TaskState::Running { .. } => theme::accent(ui),
        TaskState::Done { .. } => theme::success(ui),
        TaskState::Failed { .. } => theme::danger(ui),
    }
}
