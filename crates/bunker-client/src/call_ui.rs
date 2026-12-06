use eframe::egui::{
    self, Align, Color32, CornerRadius, Layout, Pos2, Rect, Response, Stroke, Ui, Vec2,
};

use crate::ui::{ACCENT, BORDER, MUTED, WARNING};

#[derive(Clone, Copy)]
pub enum Icon {
    Mic,
    Speaker,
    Screen,
    ScreenSound,
    Reconnect,
    Leave,
}

pub fn action_width(ui: &Ui, label: &str) -> f32 {
    let text = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::TextStyle::Small.resolve(ui.style()),
        MUTED,
    );
    (text.size().x + 2.0).max(44.0)
}

pub fn action(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    hint: &str,
    enabled: bool,
    selected: bool,
) -> Response {
    ui.allocate_ui_with_layout(
        Vec2::new(action_width(ui, label), 58.0),
        Layout::top_down(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            action_contents(ui, icon, label, hint, enabled, selected)
        },
    )
    .inner
}

fn action_contents(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    hint: &str,
    enabled: bool,
    selected: bool,
) -> Response {
    let response = ui
        .add_enabled(
            enabled,
            egui::Button::new("")
                .min_size(Vec2::splat(42.0))
                .corner_radius(17)
                .selected(selected),
        )
        .on_hover_text(hint);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, hint));
    let is_muted = selected && matches!(icon, Icon::Mic | Icon::Speaker);
    let color = if !enabled {
        MUTED.gamma_multiply(0.45)
    } else if is_muted || matches!(icon, Icon::Leave) {
        WARNING
    } else if selected || response.hovered() {
        ACCENT
    } else {
        Color32::from_rgb(220, 232, 235)
    };
    paint(ui, response.rect.center(), icon, is_muted, color);
    ui.label(
        egui::RichText::new(label)
            .small()
            .color(if enabled { color } else { MUTED }),
    );
    response
}

fn paint(ui: &Ui, center: Pos2, icon: Icon, muted: bool, color: Color32) {
    let painter = ui.painter();
    let stroke = Stroke::new(1.6, color);
    let p = |x, y| center + Vec2::new(x, y);
    let line = |a: (f32, f32), b: (f32, f32)| {
        painter.line_segment([p(a.0, a.1), p(b.0, b.1)], stroke);
    };
    let path = |points: &[(f32, f32)]| {
        painter.add(egui::Shape::line(
            points.iter().map(|&(x, y)| p(x, y)).collect(),
            stroke,
        ));
    };
    match icon {
        Icon::Mic => {
            painter.rect_stroke(
                Rect::from_min_max(p(-3.1, -9.0), p(3.1, 2.7)),
                3,
                stroke,
                egui::StrokeKind::Middle,
            );
            path(&[
                (-6.3, -1.0),
                (-6.3, 1.8),
                (-4.2, 5.3),
                (0.0, 6.4),
                (4.2, 5.3),
                (6.3, 1.8),
                (6.3, -1.0),
            ]);
            line((0.0, 6.4), (0.0, 9.0));
            line((-3.2, 9.0), (3.2, 9.0));
        }
        Icon::Speaker => {
            path(&[
                (-9.0, -3.1),
                (-5.0, -3.1),
                (0.0, -7.5),
                (0.0, 7.5),
                (-5.0, 3.1),
                (-9.0, 3.1),
                (-9.0, -3.1),
            ]);
            if !muted {
                path(&[(3.1, -4.7), (5.8, -2.7), (6.4, 0.0), (5.8, 2.7), (3.1, 4.7)]);
                path(&[
                    (5.6, -7.6),
                    (9.0, -4.4),
                    (10.0, 0.0),
                    (9.0, 4.4),
                    (5.6, 7.6),
                ]);
            }
        }
        Icon::Screen | Icon::ScreenSound => {
            painter.rect_stroke(
                Rect::from_min_max(p(-9.0, -7.5), p(9.0, 5.0)),
                CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
            line((-4.0, 8.5), (4.0, 8.5));
            if matches!(icon, Icon::ScreenSound) {
                path(&[
                    (-5.0, -1.0),
                    (-3.0, -1.0),
                    (-1.0, -4.0),
                    (1.0, 2.0),
                    (3.0, -1.0),
                    (5.0, -1.0),
                ]);
            }
        }
        Icon::Reconnect => {
            let points = (0..=16)
                .map(|i| {
                    let angle = -0.5 + i as f32 * -5.0 / 16.0;
                    (angle.cos() * 7.6, angle.sin() * 7.6)
                })
                .collect::<Vec<_>>();
            path(&points);
            path(&[(6.7, -9.0), (6.7, -3.6), (1.5, -4.4)]);
        }
        Icon::Leave => {
            path(&[
                (-9.0, 3.0),
                (-8.0, -1.2),
                (-4.4, -4.0),
                (0.0, -4.8),
                (4.4, -4.0),
                (8.0, -1.2),
                (9.0, 3.0),
                (5.0, 4.2),
                (3.4, 0.8),
                (-3.4, 0.8),
                (-5.0, 4.2),
                (-9.0, 3.0),
            ]);
        }
    }
    if muted {
        painter.line_segment([p(-9.0, 9.0), p(9.0, -9.0)], Stroke::new(3.6, BORDER));
        line((-9.0, 9.0), (9.0, -9.0));
    }
}
