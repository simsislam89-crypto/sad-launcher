//! Панель эффектов (правый Shift в игре): вкладки «Эффекты» и
//! «Автоматизация». Всё своё: лаунчер правит шейдеры, текстуры и модели
//! игры и её options.txt — без модов и без скачанных ресурспаков.

use crate::app::Launcher;
use crate::automation::{self, BindTarget};
use crate::effects::{self, EffectsConfig};
use crate::theme::{self, Skin};
use crate::widgets::{self, Btn};
use egui::{Align, Layout, RichText, Ui};

/// Tabs of the panel.
pub const TAB_EFFECTS: u8 = 0;
pub const TAB_AUTOMATION: u8 = 1;

/// What one frame of the panel asks for.
#[derive(Default)]
struct Out {
    /// Settings changed (saved when the mouse is let go).
    changed: bool,
    /// Rebuild the effects pack now (the game reloads it).
    apply: bool,
}

impl Out {
    fn toggled(&mut self) {
        self.changed = true;
        self.apply = true;
    }
}

impl Launcher {
    pub fn view_effects(&mut self, ui: &mut Ui, skin: &Skin) {
        let mut out = Out::default();
        let mut reset_now = false;
        let mut start_bind: Option<BindTarget> = None;
        let snap = self.auto_snap.clone();

        // ---- tabs + game status + reset
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (tab, label) in [(TAB_EFFECTS, "Эффекты"), (TAB_AUTOMATION, "Автоматизация")] {
                if widgets::chip(ui, skin, label, self.effects_tab == tab).clicked() {
                    self.effects_tab = tab;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if widgets::button_sized(ui, skin, "Сбросить всё", Btn::Ghost, true, 26.0, 11.0, 10.0).clicked() {
                    reset_now = true;
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new(if snap.mc_running { "игра запущена — меняется сразу" } else { "игра не запущена — включится при запуске" })
                        .font(theme::mono(9.5))
                        .color(if snap.mc_running { skin.green() } else { skin.faint() }),
                );
                widgets::status_dot(ui, if snap.mc_running { skin.green() } else { skin.faint() }, snap.mc_running);
            });
        });
        // Only failures get a line: an info line appearing and vanishing
        // above the list made every switch jump by a row under the mouse.
        if let Some((false, msg)) = &self.effects_status {
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new(msg).font(theme::body(11.5)).color(skin.red())).wrap());
        }
        ui.add_space(8.0);

        let mut scroll = egui::ScrollArea::vertical().id_salt("effects-scroll").auto_shrink([false, false]);
        // Developer screenshots: MADRID_DEV_SCROLL=<px> opens the panel scrolled.
        if let Some(px) = std::env::var("MADRID_DEV_SCROLL").ok().and_then(|v| v.parse::<f32>().ok()) {
            if ui.ctx().cumulative_frame_nr() < 30 {
                scroll = scroll.vertical_scroll_offset(px);
            }
        }
        scroll.show(ui, |ui| {
            ui.set_width(ui.available_width());
            if self.effects_tab == TAB_AUTOMATION {
                self.automation_tab(ui, skin, &snap, &mut out, &mut start_bind);
            } else {
                self.effects_tab_body(ui, skin, &mut out);
            }
            ui.add_space(16.0);
        });

        if out.changed {
            self.effects.anti_afk_secs = automation::clamp_interval_secs(self.effects.anti_afk_secs);
            self.effects.autoclicker_ms = automation::clamp_click_ms(self.effects.autoclicker_ms);
            self.effects.autoclicker_cps = (1000.0 / self.effects.autoclicker_ms as f32).clamp(1.0, 1000.0);
            self.automation.update_from_config(&self.effects);
            self.effects_dirty = true;
        }
        // A slider changes the value on every frame of a drag: the file is
        // written once, when the mouse is let go.
        if self.effects_dirty && !ui.input(|i| i.pointer.any_down()) {
            self.effects_dirty = false;
            effects::save(&self.effects);
        }
        if let Some(target) = start_bind {
            if self.bind_capture == Some(target) {
                self.bind_capture = None;
                self.automation.set_capturing_bind(false);
            } else {
                self.bind_capture = Some(target);
                self.automation.set_capturing_bind(true);
            }
        }
        if reset_now {
            self.effects = EffectsConfig::default();
            self.effects_dirty = false;
            effects::save(&self.effects);
            self.automation.update_from_config(&self.effects);
            self.apply_effects_now(true);
        } else if out.apply {
            self.apply_effects_now(false);
        }
    }

    fn effects_tab_body(&mut self, ui: &mut Ui, skin: &Skin, out: &mut Out) {
        let mc = self.effects_mc();
        let has_jar = effects::client_jar(&self.cfg, &mc).is_some();
        let e = &mut self.effects;

        if !has_jar {
            theme::card_frame(skin).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Свет, туман и текстуры делаются из файлов самой игры: появятся, когда Minecraft {mc} будет скачан. Остальное работает уже сейчас."

                        ))
                        .font(theme::body(11.5))
                        .color(skin.dim()),
                    )
                    .wrap(),
                );
            });
            ui.add_space(10.0);
        }

        // ---------------- свет и обзор
        widgets::section_label(ui, skin, "СВЕТ И ОБЗОР");
        ui.add_space(6.0);
        theme::card_frame(skin).show(ui, |ui| {
            ui.set_width(ui.available_width());

            if effect_row(ui, skin, &mut e.fullbright, "Светло в темноте", "Пещеры, ночь, Незер и Энд видно без факелов и зелья ночного зрения.", None) {
                out.toggled();
            }
            if e.fullbright {
                // Brightness 1…15 shown as strength 10…100 %.
                let mut s = ((e.fullbright_gamma - 1.0) / 14.0).clamp(effects::STRENGTH_MIN, 1.0);
                if strength_slider(ui, skin, &mut s, out) {
                    e.fullbright_gamma = (1.0 + s * 14.0).round().clamp(1.0, 15.0);
                }
            }

            divider(ui, skin);
            if effect_row(ui, skin, &mut e.no_fluid, "Видно под водой и в лаве", "Нет синей пелены и мутного тумана под водой, нет огненной завесы в лаве.", None) {
                out.toggled();
            }
            if e.no_fluid {
                sub_chips(ui, |ui| {
                    if widgets::chip(ui, skin, "Под водой", e.no_fluid_water).clicked() {
                        e.no_fluid_water = !e.no_fluid_water;
                        out.toggled();
                    }
                    if widgets::chip(ui, skin, "В лаве", e.no_fluid_lava).clicked() {
                        e.no_fluid_lava = !e.no_fluid_lava;
                        out.toggled();
                    }
                });
                if e.no_fluid_water {
                    note(ui, skin, "Под водой туман снимается целиком — на суше он тоже пропадёт.");
                }
            }

            divider(ui, skin);
            if effect_row(ui, skin, &mut e.custom_fog, "Туман вдали", "Убрать туман на горизонте или отодвинуть его, чтобы видеть дальше.", None) {
                out.toggled();
            }
            if e.custom_fog {
                sub_chips(ui, |ui| {
                    if widgets::chip(ui, skin, "Убрать совсем", e.fog_disable).clicked() {
                        e.fog_disable = true;
                        out.toggled();
                    }
                    if widgets::chip(ui, skin, "Отодвинуть", !e.fog_disable).clicked() {
                        e.fog_disable = false;
                        out.toggled();
                    }
                });
                if !e.fog_disable {
                    // Fog distance ×1/density: strength = 1 − density.
                    let mut s = (1.0 - e.fog_density).clamp(effects::STRENGTH_MIN, 0.95);
                    if strength_slider(ui, skin, &mut s, out) {
                        e.fog_density = (1.0 - s).clamp(0.05, 0.9);
                    }
                }
                note(ui, skin, "С модами Sodium / Embeddium туман на ландшафте не меняется.");
            }
        });

        ui.add_space(14.0);

        // ---------------- чистый экран
        widgets::section_label(ui, skin, "ЧИСТЫЙ ЭКРАН");
        ui.add_space(6.0);
        theme::card_frame(skin).show(ui, |ui| {
            ui.set_width(ui.available_width());

            if effect_row(ui, skin, &mut e.no_bad_effects, "Без слепоты, Тьмы и тошноты", "Зелье слепоты и Тьма Вардена не закрывают обзор, тошнота не качает экран.", None) {
                out.toggled();
            }
            if e.no_bad_effects {
                sub_chips(ui, |ui| {
                    if widgets::chip(ui, skin, "Слепота", e.anti_blindness).clicked() {
                        e.anti_blindness = !e.anti_blindness;
                        out.toggled();
                    }
                    if widgets::chip(ui, skin, "Тьма Вардена", e.anti_darkness).clicked() {
                        e.anti_darkness = !e.anti_darkness;
                        out.toggled();
                    }
                    if widgets::chip(ui, skin, "Тошнота", e.anti_nausea).clicked() {
                        e.anti_nausea = !e.anti_nausea;
                        out.toggled();
                    }
                });
                note(ui, skin, "Слепота и туман Тьмы — сразу; пульс Тьмы и тошнота — после перезапуска игры.");
            }

            divider(ui, skin);
            if effect_row(ui, skin, &mut e.no_fire, "Огонь на экране", "Пламя, когда горишь, не закрывает пол-экрана.", None) {
                out.toggled();
            }
            if e.no_fire {
                sub_chips(ui, |ui| {
                    if widgets::chip(ui, skin, "Ниже", !e.no_fire_hide).clicked() {
                        e.no_fire_hide = false;
                        out.toggled();
                    }
                    if widgets::chip(ui, skin, "Убрать", e.no_fire_hide).clicked() {
                        e.no_fire_hide = true;
                        out.toggled();
                    }
                });
                if !e.no_fire_hide {
                    strength_slider(ui, skin, &mut e.fire_strength, out);
                }
            }

            divider(ui, skin);
            if effect_row(ui, skin, &mut e.no_hurt_cam, "Без тряски от урона", "Камера не дёргается и не наклоняется, когда бьют.", None) {
                out.toggled();
            }
            if e.no_hurt_cam {
                note(ui, skin, "Включится после перезапуска игры.");
            }

            divider(ui, skin);
            if effect_row(ui, skin, &mut e.no_weather, "Без дождя и снега", "Не видно капель и снежинок, молнии не вспыхивают на весь экран. Плюс к FPS.", None) {
                out.toggled();
            }

            divider(ui, skin);
            if effect_row(ui, skin, &mut e.no_particles, "Меньше частиц", "Убирает выбранные частицы — меньше мусора на экране и больше FPS.", None) {
                out.toggled();
            }
            if e.no_particles {
                sub_chips(ui, |ui| {
                    for (label, flag) in [
                        ("Взрывы", &mut e.part_explosions),
                        ("Дым", &mut e.part_smoke),
                        ("Зелья", &mut e.part_potions),
                        ("Криты", &mut e.part_blocks),
                    ] {
                        if widgets::chip(ui, skin, label, *flag).clicked() {
                            *flag = !*flag;
                            out.toggled();
                        }
                    }
                });
            }

            divider(ui, skin);
            if effect_row(ui, skin, &mut e.no_overlay, "Без тыквы, инея и тотема", "Надетая тыква не закрывает обзор, рыхлый снег не замораживает экран, тотем не вспыхивает.", None) {
                out.toggled();
            }
            if e.no_overlay {
                sub_chips(ui, |ui| {
                    for (label, flag) in [("Тыква", &mut e.ov_pumpkin), ("Иней", &mut e.ov_snow), ("Тотем", &mut e.ov_totem)] {
                        if widgets::chip(ui, skin, label, *flag).clicked() {
                            *flag = !*flag;
                            out.toggled();
                        }
                    }
                });
            }
        });

        ui.add_space(14.0);

        // ---------------- мир и предметы
        ui.horizontal(|ui| {
            widgets::section_label(ui, skin, "МИР И ПРЕДМЕТЫ");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let all_on = effects::OWN_EFFECTS.iter().all(|x| e.own_mut(x.id).map(|(on, _)| *on).unwrap_or(false));
                if widgets::button_sized(ui, skin, if all_on { "Выключить все" } else { "Включить все" }, Btn::Outline, true, 24.0, 10.5, 10.0).clicked() {
                    for x in effects::OWN_EFFECTS.iter() {
                        if let Some((on, _)) = e.own_mut(x.id) {
                            *on = !all_on;
                        }
                    }
                    out.toggled();
                }
            });
        });
        ui.add_space(6.0);
        theme::card_frame(skin).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (i, x) in effects::OWN_EFFECTS.iter().enumerate() {
                if i > 0 {
                    divider(ui, skin);
                }
                let Some((on, strength)) = e.own_mut(x.id) else { continue };
                if effect_row(ui, skin, on, x.title, x.desc, None) {
                    out.toggled();
                }
                if *on {
                    strength_slider(ui, skin, strength, out);
                }
            }
        });
    }

    fn automation_tab(
        &mut self,
        ui: &mut Ui,
        skin: &Skin,
        snap: &automation::AutomationSnapshot,
        out: &mut Out,
        start_bind: &mut Option<BindTarget>,
    ) {
        if !cfg!(windows) {
            // Key capture and input injection are Win32 APIs.
            theme::card_frame(skin).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Автокликер и защита от кика пока работают только на Windows.").font(theme::body(12.5)).color(skin.dim()));
            });
            return;
        }
        let capturing_ac = self.bind_capture == Some(BindTarget::Autoclicker);
        let capturing_afk = self.bind_capture == Some(BindTarget::AntiAfk);
        let e = &mut self.effects;

        widgets::section_label(ui, skin, "АВТОКЛИКЕР");
        ui.add_space(6.0);
        theme::card_frame(skin).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let state = if !e.autoclicker {
                None
            } else if !snap.mc_running {
                Some("ждёт запуска игры".to_string())
            } else if snap.mc_focused {
                Some(format!("кликает · {} кликов", snap.click_count))
            } else {
                Some("пауза — окно игры не активно".to_string())
            };
            if effect_row(
                ui,
                skin,
                &mut e.autoclicker,
                "Автокликер",
                "Кликает только в окно Minecraft: в мире — по прицелу, в инвентаре — в окно игры. В другое окно клик не уйдёт.",
                state.as_deref(),
            ) {
                out.changed = true;
            }
            sub_chips(ui, |ui| {
                if widgets::chip(ui, skin, "Левая кнопка", !e.autoclicker_rmb).clicked() {
                    e.autoclicker_rmb = false;
                    out.changed = true;
                }
                if widgets::chip(ui, skin, "Правая кнопка", e.autoclicker_rmb).clicked() {
                    e.autoclicker_rmb = true;
                    out.changed = true;
                }
            });
            let cur_ms = automation::clamp_click_ms(e.autoclicker_ms);
            labeled_slider(ui, skin, &format!("Пауза между кликами: {cur_ms} мс (~{} в секунду)", (1000.0 / cur_ms as f32).round() as u32), |ui| {
                let mut ms_f = cur_ms as f32;
                if widgets::slider(ui, skin, &mut ms_f, 1.0, 250.0).changed() {
                    e.autoclicker_ms = (ms_f.round() as u32).clamp(1, 1000);
                    out.changed = true;
                }
            });
            sub_chips(ui, |ui| {
                for (label, ms) in [("5 мс", 5u32), ("10 мс", 10), ("25 мс", 25), ("50 мс", 50), ("100 мс", 100)] {
                    if widgets::chip(ui, skin, label, e.autoclicker_ms == ms).clicked() {
                        e.autoclicker_ms = ms;
                        out.changed = true;
                    }
                }
                let text = if capturing_ac { "Нажмите клавишу или кнопку мыши 4–5…".to_string() } else { format!("Включать клавишей: {}", automation::bind_display(&e.autoclicker_bind)) };
                if widgets::button_icon(ui, skin, crate::icons::Icon::Keyboard, &text, if capturing_ac { Btn::Primary } else { Btn::Outline }, true, 26.0, 10.0, 9.0).clicked() {
                    *start_bind = Some(BindTarget::Autoclicker);
                }
            });
        });

        ui.add_space(14.0);
        widgets::section_label(ui, skin, "ЗАЩИТА ОТ КИКА ЗА БЕЗДЕЙСТВИЕ");
        ui.add_space(6.0);
        theme::card_frame(skin).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let state = if !e.anti_afk {
                None
            } else if snap.mc_running {
                let left = snap.next_afk_in.unwrap_or(automation::clamp_interval_secs(e.anti_afk_secs));
                Some(format!("работает · следующий шаг через {left} с"))
            } else {
                Some("ждёт запуска игры".to_string())
            };
            if effect_row(
                ui,
                skin,
                &mut e.anti_afk,
                "Не кикать за АФК",
                "По таймеру делает короткий шаг вперёд, чтобы сервер не выкинул за бездействие. Только когда открыт Minecraft.",
                state.as_deref(),
            ) {
                out.changed = true;
            }
            let secs = automation::clamp_interval_secs(e.anti_afk_secs);
            let label = if secs >= 120 && secs % 60 == 0 { format!("Шаг раз в {} мин", secs / 60) } else { format!("Шаг раз в {secs} с") };
            labeled_slider(ui, skin, &label, |ui| {
                let mut s = e.anti_afk_secs as f32;
                if widgets::slider(ui, skin, &mut s, 5.0, 3600.0).changed() {
                    let step = if s > 300.0 { 30.0 } else { 5.0 };
                    e.anti_afk_secs = (((s / step).round() * step) as u32).clamp(5, 3600);
                    out.changed = true;
                }
            });
            sub_chips(ui, |ui| {
                for (label, preset) in [("30 с", 30u32), ("1 мин", 60), ("5 мин", 300), ("15 мин", 900), ("30 мин", 1800), ("60 мин", 3600)] {
                    if widgets::chip(ui, skin, label, e.anti_afk_secs == preset).clicked() {
                        e.anti_afk_secs = preset;
                        out.changed = true;
                    }
                }
                let text = if capturing_afk { "Нажмите клавишу (Esc — отмена)…".to_string() } else { format!("Включать клавишей: {}", automation::bind_display(&e.anti_afk_bind)) };
                if widgets::button_icon(ui, skin, crate::icons::Icon::Keyboard, &text, if capturing_afk { Btn::Primary } else { Btn::Outline }, true, 26.0, 10.0, 9.0).clicked() {
                    *start_bind = Some(BindTarget::AntiAfk);
                }
            });
        });
    }
}

fn divider(ui: &mut Ui, skin: &Skin) {
    ui.add_space(8.0);
    widgets::hairline(ui, skin.line_soft());
    ui.add_space(8.0);
}

/// Indented row of chips under an effect.
fn sub_chips(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::Vec2::new(6.0, 6.0);
        ui.add_space(52.0);
        add(ui);
    });
}

/// A grey hint line under an effect.
fn note(ui: &mut Ui, skin: &Skin, text: &str) {
    ui.horizontal(|ui| {
        ui.add_space(52.0);
        ui.add(egui::Label::new(RichText::new(text).font(theme::mono(9.5)).color(skin.faint())).wrap());
    });
}

fn labeled_slider(ui: &mut Ui, skin: &Skin, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.add_space(52.0);
        ui.label(RichText::new(label).font(theme::mono(11.0)).color(skin.dim()));
        ui.add_space(6.0);
        add(ui);
    });
}

/// «Сила 60 %» with a 10–100 % slider under an effect. True when the value
/// changed; applies to the game when the drag ends or on a click.
fn strength_slider(ui: &mut Ui, skin: &Skin, value: &mut f32, out: &mut Out) -> bool {
    let mut changed = false;
    *value = effects::clamp_strength(*value);
    let label = format!("Сила {:>3} %", (*value * 100.0).round() as u32);
    labeled_slider(ui, skin, &label, |ui| {
        let sl = widgets::slider(ui, skin, value, effects::STRENGTH_MIN, 1.0);
        if sl.changed() {
            *value = effects::clamp_strength((*value * 20.0).round() / 20.0);
            changed = true;
            out.changed = true;
        }
        if sl.drag_stopped() || (sl.clicked() && !sl.dragged()) {
            out.apply = true;
        }
    });
    changed
}

/// Switch + title + plain description (+ grey state on the right of the
/// title). True when switched.
fn effect_row(ui: &mut Ui, skin: &Skin, on: &mut bool, title: &str, desc: &str, state: Option<&str>) -> bool {
    let mut toggled = false;
    ui.horizontal(|ui| {
        if widgets::toggle(ui, skin, on).changed() {
            toggled = true;
        }
        ui.add_space(10.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(title).font(theme::display(14.0)).color(if *on { skin.ink() } else { skin.dim() }));
                if let Some(state) = state {
                    ui.add_space(6.0);
                    ui.label(RichText::new(state).font(theme::mono(9.5)).color(if *on { skin.green() } else { skin.faint() }));
                }
            });
            ui.add(egui::Label::new(RichText::new(desc).font(theme::body(11.5)).color(skin.faint())).wrap());
        });
    });
    toggled
}
