//! Effects panel on Right Shift. In the game (playing in the world) the
//! launcher window comes up over Minecraft in a compact «effects only»
//! mode; Right Shift again, Esc or × puts the window back where it was and
//! returns focus to the game. In the launcher the same panel takes the
//! whole window.

use crate::app::Launcher;
use crate::theme::{self, Skin};
use crate::widgets::{self, Btn};
use egui::{Align, Align2, Layout, Pos2, Rect, Sense, Stroke, Ui, Vec2};
use std::time::Instant;

/// Compact panel size over the game, in points.
const PANEL_W: f32 = 900.0;
const PANEL_H: f32 = 780.0;
/// Corner radius of the panel window: sharper than the launcher's 18.
pub const PANEL_RADIUS: u8 = 6;
/// The launcher's normal minimum size (main.rs).
const NORMAL_MIN: Vec2 = Vec2::new(960.0, 620.0);
const PANEL_MIN: Vec2 = Vec2::new(520.0, 420.0);

pub struct EffectsPanel {
    /// Opened from the game: the window was moved over Minecraft.
    pub over_game: bool,
    /// Window geometry to restore (outer position, inner size) and whether
    /// it was minimized (it steps aside while the game runs).
    restore: Option<(Pos2, Vec2)>,
    was_minimized: bool,
    mc_hwnd: usize,
    pub opened_at: Instant,
}

impl EffectsPanel {
    /// The panel inside the launcher window (rail button, Right Shift in
    /// the launcher): nothing moves.
    pub fn in_window() -> Self {
        Self { over_game: false, restore: None, was_minimized: false, mc_hwnd: 0, opened_at: Instant::now() }
    }
}

/// Panel rectangle centred over the game window (`mc` in screen pixels),
/// in points; never larger than the game window, never off its screen.
pub fn panel_rect_over(mc: (i32, i32, i32, i32), ppp: f32) -> Rect {
    let ppp = ppp.max(0.5);
    let game = Rect::from_min_max(
        Pos2::new(mc.0 as f32 / ppp, mc.1 as f32 / ppp),
        Pos2::new(mc.2 as f32 / ppp, mc.3 as f32 / ppp),
    );
    let w = PANEL_W.min(game.width() - 24.0).max(PANEL_MIN.x);
    let h = PANEL_H.min(game.height() - 24.0).max(PANEL_MIN.y);
    let min = Pos2::new(game.center().x - w / 2.0, game.center().y - h / 2.0);
    Rect::from_min_size(Pos2::new(min.x.max(game.left()), min.y.max(game.top())).round(), Vec2::new(w, h).round())
}

impl Launcher {
    /// Right Shift (or the rail button): open, or close when open.
    pub fn toggle_effects_panel(&mut self, ctx: &egui::Context, from_game: bool) {
        if self.effects_panel.is_some() {
            self.close_effects_panel(ctx);
        } else {
            self.open_effects_panel(ctx, from_game);
        }
    }

    pub fn open_effects_panel(&mut self, ctx: &egui::Context, from_game: bool) {
        let snap = self.auto_snap.clone();
        let over_game = from_game && snap.mc_rect.is_some();
        let (outer, inner, minimized, ppp) = ctx.input(|i| {
            let v = i.viewport();
            (v.outer_rect, v.inner_rect, v.minimized.unwrap_or(false), v.native_pixels_per_point.unwrap_or(1.0))
        });
        let restore = match (outer, inner) {
            (Some(o), Some(i)) if !minimized => Some((o.min, i.size())),
            _ => None,
        };
        if over_game {
            let rect = panel_rect_over(snap.mc_rect.unwrap_or_default(), ppp);
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(PANEL_MIN));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(rect.size()));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(rect.min));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if !over_game {
            self.effects_panel = Some(EffectsPanel::in_window());
            return;
        }
        self.effects_panel = Some(EffectsPanel {
            over_game,
            restore,
            was_minimized: minimized || self.minimized_for_game,
            mc_hwnd: snap.mc_hwnd,
            opened_at: Instant::now(),
        });
    }

    pub fn close_effects_panel(&mut self, ctx: &egui::Context) {
        let Some(panel) = self.effects_panel.take() else { return };
        // Settings take effect right away; the game reloads them (F3+T) as
        // soon as it is played again.
        self.flush_effects_now();
        if !panel.over_game {
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::Normal));
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(NORMAL_MIN));
        if let Some((pos, size)) = panel.restore {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size.max(NORMAL_MIN)));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(1240.0, 760.0)));
        }
        if panel.was_minimized && self.shared.is_game_running() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        // The worker focuses the game after the launcher is minimized and
        // closes the pause menu that losing focus opened.
        self.automation.return_to_game(panel.mc_hwnd);
    }

    /// Writes pending effect changes and applies them (the game reloads
    /// them as soon as it is played again).
    pub fn flush_effects_now(&mut self) {
        if self.effects_dirty {
            self.effects_dirty = false;
            crate::effects::save(&self.effects);
        }
        self.apply_effects_now(false);
    }

    /// The whole window while the panel is open: a drag bar with ×, then
    /// every effect and automation setting.
    pub fn draw_effects_panel(&mut self, ui: &mut Ui, skin: &Skin) {
        let ctx = ui.ctx().clone();
        let full = ui.max_rect();
        let over_game = self.effects_panel.as_ref().map(|p| p.over_game).unwrap_or(false);
        let bar = Rect::from_min_size(full.min, Vec2::new(full.width(), 44.0));
        let bar_resp = ui.interact(bar, egui::Id::unique("effects-panel-drag"), Sense::click_and_drag());
        if bar_resp.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        let p = ui.painter();
        p.text(
            Pos2::new(bar.left() + 20.0, bar.center().y).round(),
            Align2::LEFT_CENTER,
            "SAD LAUNCHER",
            theme::display(13.0),
            skin.ink(),
        );
        p.text(
            Pos2::new(bar.left() + 134.0, bar.center().y).round(),
            Align2::LEFT_CENTER,
            if over_game { "правый Shift или Esc — назад в игру" } else { "правый Shift или Esc — закрыть" },
            theme::mono(9.5),
            skin.faint(),
        );
        p.line_segment(
            [Pos2::new(full.left() + 1.0, bar.bottom()), Pos2::new(full.right() - 1.0, bar.bottom())],
            Stroke::new(1.0, skin.line_soft()),
        );
        let mut close = false;
        let mut close_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_min_size(Pos2::new(bar.right() - 150.0, bar.top() + 8.0), Vec2::new(138.0, 28.0)))
                .layout(Layout::right_to_left(Align::Center)),
        );
        if widgets::button_sized(&mut close_ui, skin, if over_game { "В игру" } else { "Закрыть" }, Btn::Outline, true, 26.0, 11.0, 12.0).clicked() {
            close = true;
        }

        let body = Rect::from_min_max(Pos2::new(full.left(), bar.bottom() + 1.0), full.max);
        let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(body).layout(Layout::top_down(Align::Min)));
        egui::Frame::new()
            .inner_margin(egui::Margin { left: 20, right: 20, top: 14, bottom: 14 })
            .show(&mut body_ui, |ui| {
                ui.set_width(ui.available_width());
                let appear = self.effects_panel.as_ref().map(|p| theme::arrive(&ctx, p.opened_at, 0.0, 0.18)).unwrap_or(1.0);
                if appear < 1.0 {
                    ui.multiply_opacity(0.35 + 0.65 * appear);
                }
                self.view_effects(ui, skin);
            });
        if close {
            self.close_effects_panel(&ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_sits_inside_the_game_window() {
        // 1920×1080 game at 100 %: 900×780 in the middle.
        let r = panel_rect_over((0, 0, 1920, 1080), 1.0);
        assert_eq!(r.size(), Vec2::new(900.0, 780.0));
        assert_eq!(r.center(), Pos2::new(960.0, 540.0));
        // 150 % scaling: points, not pixels.
        let r = panel_rect_over((0, 0, 1920, 1080), 1.5);
        assert!(r.max.x <= 1280.0 && r.max.y <= 720.0, "{r:?}");
        // A small 854×480 window: the panel shrinks to its minimum, still
        // starts inside the game window.
        let r = panel_rect_over((100, 100, 954, 580), 1.0);
        assert!(r.width() >= PANEL_MIN.x && r.height() >= PANEL_MIN.y);
        assert!(r.min.x >= 100.0 && r.min.y >= 100.0, "{r:?}");
        // Second monitor on the left (negative coordinates).
        let r = panel_rect_over((-1920, 0, 0, 1080), 1.0);
        assert!(r.min.x < 0.0 && r.max.x <= 0.0, "{r:?}");
    }
}
