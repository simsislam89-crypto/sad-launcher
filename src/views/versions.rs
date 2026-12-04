//! Version picker on «Старт»: downloaded versions on top, the rest of the
//! Mojang list below, loader chips, search, Pomme at the bottom. Picking a
//! version makes it the active build — «Играть» runs (or downloads) it.

use super::{search_field, short_date, truncate};
use crate::app::Launcher;
use crate::loader::{Loader, Spec};
use crate::minecraft::{self, InstalledVersion, VersionSummary};
use crate::theme::{self, Skin};
use crate::util;
use crate::widgets::{self, Btn};
use egui::{Align, Align2, CornerRadius, Layout, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2};
use std::path::PathBuf;

const LOADERS: [Loader; 5] = [Loader::Forge, Loader::NeoForge, Loader::Fabric, Loader::Quilt, Loader::Vanilla];
/// Rows of the «not downloaded» list drawn at once (search narrows it).
const AVAILABLE_LIMIT: usize = 120;

/// What a click in the picker asks for.
enum Pick {
    Installed(String),
    Available(Spec),
}

/// Downloaded versions shown in the picker: helper vanilla folders under a
/// loader are hidden, the search filters by id or release.
pub fn visible_installed<'a>(installed: &'a [InstalledVersion], filter: &str) -> Vec<&'a InstalledVersion> {
    let filter = filter.trim().to_lowercase();
    installed
        .iter()
        .filter(|v| !v.base_only)
        .filter(|v| filter.is_empty() || v.id.to_lowercase().contains(&filter) || v.mc.to_lowercase().contains(&filter))
        .collect()
}

/// Mojang versions that are not downloaded for `loader` yet, newest first.
pub fn visible_available<'a>(
    versions: &'a [VersionSummary],
    installed: &[InstalledVersion],
    loader: Loader,
    snapshots: bool,
    filter: &str,
) -> Vec<&'a VersionSummary> {
    let filter = filter.trim().to_lowercase();
    let installed_specs = minecraft::as_installed(installed);
    versions
        .iter()
        .filter(|v| snapshots || v.kind == "release")
        .filter(|v| filter.is_empty() || v.id.to_lowercase().contains(&filter))
        .filter(|v| crate::loader::pick_installed(&installed_specs, &Spec::new(&v.id, loader, "")).is_none())
        .take(AVAILABLE_LIMIT)
        .collect()
}

impl Launcher {
    /// The «ВЕРСИЯ» block: the active version as a dropdown that opens the
    /// full list in place.
    pub fn version_picker(&mut self, ui: &mut Ui, skin: &Skin, width: f32) {
        let installed = self.installed();
        let spec = self.active_spec();
        let compatible = self.compatible_version();
        let installing_active = self.install.as_ref().map(|t| t.spec == spec && !t.finished).unwrap_or(false);

        // ---- the closed dropdown
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 52.0), Sense::click());
        let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered() || self.version_picker_open, 0.14);
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(14), theme::lerp_color(skin.card(), skin.card_hover(), hover));
        p.rect_stroke(
            rect,
            CornerRadius::same(14),
            Stroke::new(1.0, theme::lerp_color(skin.line_soft(), skin.line(), hover)),
            egui::StrokeKind::Inside,
        );
        let ready = compatible.is_some();
        p.circle_filled(
            Pos2::new(rect.left() + 18.0, rect.center().y).round(),
            3.5,
            if ready { skin.green() } else { skin.faint() },
        );
        let text_w = (width - 190.0).max(120.0);
        widgets::text_fit(
            p,
            Pos2::new(rect.left() + 32.0, rect.center().y - 8.0).round(),
            Align2::LEFT_CENTER,
            &spec.title(),
            theme::body(14.0),
            skin.ink(),
            text_w,
        );
        let meta = match (&compatible, installing_active) {
            (_, true) => "скачивается — игра откроется сама".to_string(),
            (Some(id), _) => format!("скачана · {id}"),
            (None, _) => "не скачана — скачается при «Играть»".to_string(),
        };
        widgets::text_fit(
            p,
            Pos2::new(rect.left() + 32.0, rect.center().y + 10.0).round(),
            Align2::LEFT_CENTER,
            &meta,
            theme::mono(9.5),
            skin.faint(),
            text_w,
        );
        let open_t = ui.ctx().animate_bool_with_time(resp.id.with("open"), self.version_picker_open, 0.16);
        chevron(p, Pos2::new(rect.right() - 22.0, rect.center().y).round(), open_t, skin.dim());
        p.text(
            Pos2::new(rect.right() - 40.0, rect.center().y).round(),
            Align2::RIGHT_CENTER,
            if self.version_picker_open { "Свернуть" } else { "Сменить версию" },
            theme::body(11.5),
            skin.dim(),
        );
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if resp.clicked() {
            self.version_picker_open = !self.version_picker_open;
            self.confirm_delete = None;
        }
        if !self.version_picker_open {
            return;
        }

        // ---- the open list
        let versions = self.shared.versions();
        let loading = self.shared.versions_loading();
        let error = self.shared.versions_error();
        if versions.is_empty() && !loading && error.is_empty() {
            minecraft::spawn_manifest(self.shared.clone());
        }
        let loader = Loader::parse(&self.cfg.loader);
        let mut pick: Option<Pick> = None;
        let mut delete_req: Option<String> = None;
        let mut folder_req: Option<PathBuf> = None;
        let mut refresh = false;
        let mut install_pomme = false;
        let mut play_pomme = false;
        let mut delete_pomme = false;
        let mut confirm = self.confirm_delete.clone();

        ui.add_space(6.0);
        theme::card_frame(skin).show(ui, |ui| {
            ui.set_width(width - 34.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                ui.label(RichText::new("ЗАГРУЗЧИК").font(theme::mono(9.5)).color(skin.faint()));
                for l in LOADERS {
                    if widgets::chip(ui, skin, l.label(), loader == l).clicked() && loader != l {
                        self.cfg.loader = l.id().into();
                        self.save_cfg();
                    }
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                let field_w = (ui.available_width() - 210.0).clamp(140.0, 320.0);
                let resp = search_field(ui, skin, "version-search", &mut self.versions_filter, "Поиск версии: 1.21, 1.20.1…", field_w);
                if self.focus_search {
                    self.focus_search = false;
                    resp.request_focus();
                }
                if widgets::chip(ui, skin, "Снапшоты", self.versions_all).clicked() {
                    self.versions_all = !self.versions_all;
                }
                if widgets::button_sized(ui, skin, "Обновить", Btn::Ghost, !loading, 26.0, 11.0, 10.0).clicked() {
                    refresh = true;
                }
            });
            ui.add_space(8.0);

            egui::ScrollArea::vertical()
                .id_salt("version-picker-scroll")
                .max_height(340.0)
                // Inside the «Старт» scroll the free height is tiny: without
                // this the list shrank to one row.
                .min_scrolled_height(340.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let downloaded = visible_installed(&installed, &self.versions_filter);
                    widgets::section_label(ui, skin, &format!("СКАЧАНЫ · {}", downloaded.len()));
                    ui.add_space(4.0);
                    if downloaded.is_empty() {
                        ui.label(
                            RichText::new(if self.versions_filter.trim().is_empty() {
                                "Пока ничего не скачано — выберите версию ниже."
                            } else {
                                "Среди скачанных такой нет."
                            })
                            .font(theme::body(11.5))
                            .color(skin.faint()),
                        );
                    }
                    for v in downloaded {
                        let current = compatible.as_deref() == Some(v.id.as_str());
                        let is_confirm = confirm.as_deref() == Some(v.id.as_str());
                        let (choose, folder, delete) = installed_row(ui, skin, v, current, is_confirm);
                        if choose {
                            pick = Some(Pick::Installed(v.id.clone()));
                        }
                        if folder {
                            folder_req = Some(self.cfg.game_dir().join("versions").join(&v.id));
                        }
                        if delete {
                            if is_confirm {
                                delete_req = Some(v.id.clone());
                                confirm = None;
                            } else {
                                confirm = Some(v.id.clone());
                            }
                        }
                    }

                    ui.add_space(12.0);
                    widgets::section_label(ui, skin, &format!("НЕ СКАЧАНЫ · {}", loader.label().to_uppercase()));
                    ui.add_space(4.0);
                    if versions.is_empty() && loading {
                        ui.label(RichText::new("Загружаю список Mojang…").font(theme::body(11.5)).color(skin.faint()));
                    } else if versions.is_empty() && !error.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "Список версий недоступен: {}. Скачанные версии работают.",
                                    truncate(&error, 140)
                                ))
                                .font(theme::body(11.5))
                                .color(skin.red()),
                            )
                            .wrap(),
                        );
                    } else {
                        let list = visible_available(&versions, &installed, loader, self.versions_all, &self.versions_filter);
                        if list.is_empty() {
                            ui.label(RichText::new("Ничего не найдено.").font(theme::body(11.5)).color(skin.faint()));
                        }
                        let shown = list.len();
                        for v in list {
                            let s = Spec::new(&v.id, loader, "");
                            let installing = self.install.as_ref().map(|t| t.spec == s && !t.finished).unwrap_or(false);
                            let current = spec.mc == v.id && spec.loader == loader;
                            if available_row(ui, skin, v, current, installing) {
                                pick = Some(Pick::Available(s));
                            }
                        }
                        if shown == AVAILABLE_LIMIT {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!("Показаны первые {AVAILABLE_LIMIT} — уточните поиск."))
                                    .font(theme::mono(9.0))
                                    .color(skin.faint()),
                            );
                        }
                    }

                    ui.add_space(12.0);
                    widgets::section_label(ui, skin, "ДРУГОЙ КЛИЕНТ");
                    ui.add_space(4.0);
                    let (i, pl, d) = self.pomme_row(ui, skin);
                    install_pomme = i;
                    play_pomme = pl;
                    delete_pomme = d;
                    ui.add_space(4.0);
                });
        });
        self.confirm_delete = confirm;

        if refresh {
            minecraft::spawn_manifest(self.shared.clone());
        }
        if install_pomme {
            self.start_pomme_install(ui.ctx());
        }
        if play_pomme {
            self.launch_pomme();
        }
        if delete_pomme {
            match crate::pomme::remove() {
                Ok(_) => self.toast("Pomme удалён"),
                Err(e) => self.toast(format!("Не удалить: {e}")),
            }
        }
        if let Some(dir) = folder_req {
            util::open_path(&dir);
        }
        if let Some(id) = delete_req {
            let dir = self.cfg.game_dir().join("versions").join(&id);
            // Instant: the folder is renamed away, files go in the background.
            crate::remove::queue(format!("Версия {id}"), &dir);
            if self.cfg.selected_version == id {
                self.cfg.selected_version.clear();
            }
            self.save_cfg();
            self.refresh_installed();
        }
        match pick {
            Some(Pick::Installed(id)) => {
                let (loader, mc, lv) = minecraft::describe_version(&self.cfg.game_dir(), &id);
                self.select_version(Spec::new(&mc, loader, &lv), Some(id));
            }
            Some(Pick::Available(s)) => self.select_version(s, None),
            None => {}
        }
    }

    /// Makes `spec` the active build (its own folder) and closes the list.
    pub fn select_version(&mut self, spec: Spec, installed_id: Option<String>) {
        if self.shared.is_game_running() {
            self.toast("Сначала закройте игру");
            return;
        }
        let profile = match crate::profiles::upsert_spec_profile(&self.cfg, &spec, installed_id.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                self.toast(format!("Не удалось создать папку сборки: {e}"));
                return;
            }
        };
        if let Err(e) = crate::profiles::switch_profile(&mut self.cfg, &profile.id) {
            self.toast(format!("Не переключить версию: {e}"));
            return;
        }
        if let Some(id) = installed_id {
            self.cfg.selected_version = id;
            self.save_cfg();
        }
        self.invalidate_profile_state();
        self.touch_mods();
        self.version_picker_open = false;
        self.versions_filter.clear();
        self.toast(if self.compatible_version().is_some() {
            format!("Выбрана {} — жмите «Играть»", spec.title())
        } else {
            format!("Выбрана {} — скачается при «Играть»", spec.title())
        });
    }

    /// Pomme as one row of the list: download / play / remove.
    fn pomme_row(&mut self, ui: &mut Ui, skin: &Skin) -> (bool, bool, bool) {
        let ready = crate::pomme::installed();
        let task = self.pomme_task.as_ref().map(|t| (t.stage.clone(), t.frac(), t.finished));
        let downloading = task.as_ref().map(|t| !t.2).unwrap_or(false);
        let (mut install, mut play, mut delete) = (false, false, false);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 46.0), Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(10), skin.card_hover());
        let text_w = (rect.width() - 230.0).max(100.0);
        widgets::text_fit(
            ui.painter(),
            Pos2::new(rect.left() + 12.0, rect.center().y - 8.0),
            Align2::LEFT_CENTER,
            "Pomme · клиент на Rust + Vulkan",
            theme::body(12.5),
            skin.ink(),
            text_w,
        );
        widgets::text_fit(
            ui.painter(),
            Pos2::new(rect.left() + 12.0, rect.center().y + 9.0),
            Align2::LEFT_CENTER,
            if ready { "без Java: открывает последний мир сразу · просит вход Microsoft" } else { "один exe ~30 МБ, свой одиночный мир" },
            theme::mono(9.0),
            skin.faint(),
            text_w,
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_min_size(Pos2::new(rect.right() - 214.0, rect.center().y - 14.0), Vec2::new(206.0, 28.0)))
                .layout(Layout::right_to_left(Align::Center)),
        );
        if ready {
            play = widgets::button_sized(&mut child, skin, "Играть", Btn::Primary, true, 26.0, 11.0, 12.0).clicked();
            delete = widgets::button_sized(&mut child, skin, "Удалить", Btn::Ghost, true, 26.0, 11.0, 10.0).clicked();
        } else {
            install = widgets::button_sized(
                &mut child,
                skin,
                if downloading { "Скачиваю…" } else { "Скачать" },
                Btn::Outline,
                !downloading,
                26.0,
                11.0,
                11.0,
            )
            .clicked();
        }
        if let Some((stage, frac, false)) = task {
            ui.add_space(4.0);
            ui.label(RichText::new(stage).font(theme::mono(9.0)).color(skin.faint()));
            widgets::progress_bar(ui, skin, frac);
        }
        (install, play, delete)
    }
}

/// A ▾ that turns into ▴ as `open` goes 0 → 1.
fn chevron(p: &egui::Painter, c: Pos2, open: f32, color: egui::Color32) {
    let dy = 3.0 * (1.0 - 2.0 * open);
    let pts = [Pos2::new(c.x - 5.0, c.y - dy), Pos2::new(c.x, c.y + dy), Pos2::new(c.x + 5.0, c.y - dy)];
    p.line_segment([pts[0], pts[1]], Stroke::new(1.6, color));
    p.line_segment([pts[1], pts[2]], Stroke::new(1.6, color));
}

fn installed_row(ui: &mut Ui, skin: &Skin, version: &InstalledVersion, current: bool, confirm: bool) -> (bool, bool, bool) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 46.0), Sense::click());
    let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.14);
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(10),
        if current { skin.card_hover() } else { theme::lerp_color(skin.card(), skin.card_hover(), hover) },
    );
    if current {
        ui.painter().rect_stroke(rect, CornerRadius::same(10), Stroke::new(1.0, skin.green().gamma_multiply(0.5)), egui::StrokeKind::Inside);
    }
    let loader = Loader::parse(&version.loader);
    let text_w = (rect.width() - 260.0).max(100.0);
    widgets::text_fit(
        ui.painter(),
        Pos2::new(rect.left() + 12.0, rect.center().y - 8.0).round(),
        Align2::LEFT_CENTER,
        &version.id,
        theme::body(12.5),
        skin.ink(),
        text_w,
    );
    let meta = format!(
        "{} · {}{} · {}",
        version.mc,
        loader.label(),
        if version.loader_version.is_empty() { String::new() } else { format!(" {}", version.loader_version) },
        util::human_bytes(version.size),
    );
    widgets::text_fit(
        ui.painter(),
        Pos2::new(rect.left() + 12.0, rect.center().y + 9.0).round(),
        Align2::LEFT_CENTER,
        &meta,
        theme::mono(9.0),
        skin.faint(),
        text_w,
    );
    let mut choose = resp.clicked() && !current;
    let mut folder = false;
    let mut delete = false;
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_size(Pos2::new(rect.right() - 250.0, rect.center().y - 14.0), Vec2::new(242.0, 28.0)))
            .layout(Layout::right_to_left(Align::Center)),
    );
    if current {
        child.label(RichText::new("выбрана").font(theme::mono(9.5)).color(skin.green()));
    } else if widgets::button_sized(&mut child, skin, "Выбрать", Btn::Outline, true, 26.0, 11.0, 11.0).clicked() {
        choose = true;
    }
    if widgets::button_sized(&mut child, skin, "Папка", Btn::Ghost, true, 26.0, 11.0, 9.0).clicked() {
        folder = true;
        choose = false;
    }
    if widgets::button_sized(&mut child, skin, if confirm { "Точно?" } else { "Удалить" }, if confirm { Btn::Outline } else { Btn::Ghost }, !current, 26.0, 11.0, 9.0).clicked() {
        delete = true;
        choose = false;
    }
    if resp.hovered() && !current {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.add_space(4.0);
    (choose, folder, delete)
}

fn available_row(ui: &mut Ui, skin: &Skin, version: &VersionSummary, current: bool, installing: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 38.0), Sense::click());
    let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.14);
    if hover > 0.01 || current {
        ui.painter().rect_filled(rect, CornerRadius::same(8), skin.card_hover().gamma_multiply(if current { 1.0 } else { hover }));
    }
    let narrow = rect.width() < 470.0;
    widgets::text_fit(
        ui.painter(),
        Pos2::new(rect.left() + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        &version.id,
        theme::mono(11.5),
        skin.ink(),
        if narrow { 140.0 } else { 200.0 },
    );
    if !narrow {
        ui.painter().text(
            Pos2::new(rect.left() + 220.0, rect.center().y),
            Align2::LEFT_CENTER,
            short_date(&version.release_time),
            theme::mono(9.5),
            skin.faint(),
        );
    }
    let kind = match version.kind.as_str() {
        "release" => "RELEASE",
        "snapshot" => "SNAPSHOT",
        _ => "OLD",
    };
    let badge_x = if narrow { rect.left() + 160.0 } else { rect.left() + 300.0 };
    let badge_rect = Rect::from_min_size(Pos2::new(badge_x, rect.center().y - 9.0), Vec2::new(72.0, 18.0));
    ui.painter().rect_stroke(badge_rect, CornerRadius::same(9), Stroke::new(1.0, skin.line_soft()), egui::StrokeKind::Inside);
    ui.painter().text(badge_rect.center(), Align2::CENTER_CENTER, kind, theme::mono(8.0), skin.faint());

    let mut clicked = resp.clicked() && !current && !installing;
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_size(Pos2::new(rect.right() - 112.0, rect.center().y - 14.0), Vec2::new(104.0, 28.0)))
            .layout(Layout::right_to_left(Align::Center)),
    );
    if installing {
        child.label(RichText::new("Загрузка…").font(theme::mono(9.0)).color(skin.dim()));
    } else if current {
        child.label(RichText::new("выбрана").font(theme::mono(9.5)).color(skin.dim()));
    } else if widgets::button_sized(&mut child, skin, "Выбрать", Btn::Outline, true, 26.0, 11.0, 11.0).clicked() {
        clicked = true;
    }
    if resp.hovered() && !current {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.painter().line_segment(
        [Pos2::new(rect.left(), rect.bottom()), Pos2::new(rect.right(), rect.bottom())],
        Stroke::new(1.0, skin.line_soft()),
    );
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str, kind: &str) -> VersionSummary {
        serde_json::from_value(serde_json::json!({ "id": id, "type": kind, "url": "", "releaseTime": "2024-06-13T08:24:03+00:00" })).unwrap()
    }

    fn installed(id: &str, mc: &str, loader: &str, base_only: bool) -> InstalledVersion {
        InstalledVersion {
            id: id.into(),
            mc: mc.into(),
            loader: loader.into(),
            loader_version: String::new(),
            size: 0,
            has_jar: true,
            base_only,
        }
    }

    #[test]
    fn downloaded_on_top_not_repeated_below() {
        let versions = vec![summary("1.21.4", "release"), summary("24w14a", "snapshot"), summary("1.20.1", "release")];
        let inst = vec![installed("1.20.1", "1.20.1", "vanilla", false), installed("1.20.1-forge-47.4.10", "1.20.1", "forge", false)];
        // Vanilla list: 1.20.1 is downloaded, so only 1.21.4 is left; no snapshots by default.
        let ids: Vec<&str> = visible_available(&versions, &inst, Loader::Vanilla, false, "").iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["1.21.4"]);
        // Fabric 1.20.1 is NOT downloaded even though vanilla and Forge are.
        let ids: Vec<&str> = visible_available(&versions, &inst, Loader::Fabric, true, "").iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["1.21.4", "24w14a", "1.20.1"]);
        let ids: Vec<&str> = visible_available(&versions, &inst, Loader::Fabric, true, " 1.20 ").iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["1.20.1"]);
    }

    #[test]
    fn helper_folders_hidden_and_search_by_release() {
        let inst = vec![
            installed("1.20.1", "1.20.1", "vanilla", true),
            installed("1.20.1-forge-47.4.10", "1.20.1", "forge", false),
            installed("fabric-loader-0.16.9-1.21.1", "1.21.1", "fabric", false),
        ];
        assert_eq!(visible_installed(&inst, "").len(), 2);
        let ids: Vec<&str> = visible_installed(&inst, "1.21").iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["fabric-loader-0.16.9-1.21.1"]);
        assert!(visible_installed(&inst, "забор").is_empty());
    }
}
