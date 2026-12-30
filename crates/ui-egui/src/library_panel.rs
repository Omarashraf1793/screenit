//! Library view (captures grouped by day with async thumbnails loaded via `VideoWorker`).

use crate::icons::{self, Icon};
use crate::video_worker::LibThumbReq;
use crate::{UiApp, View, theme};
use eframe::egui;
use serde_json::{Value, json};
use std::path::PathBuf;

/// Thumbnail box in logical points.
const THUMB_W: f32 = 220.0;
const THUMB_H: f32 = 138.0;

/// Local calendar day and clock time of a unix timestamp.
pub(crate) fn day_and_time(secs: i64) -> (String, String) {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|d| d.with_timezone(&chrono::Local))
        .map(|d| {
            (
                d.format("%A, %d %B %Y").to_string(),
                d.format("%H:%M:%S").to_string(),
            )
        })
        .unwrap_or_else(|| ("Unknown date".into(), String::new()))
}

/// Group entries (already newest first) by local day, keeping order.
pub(crate) fn group_by_day(entries: &[Value]) -> Vec<(String, Vec<&Value>)> {
    let mut groups: Vec<(String, Vec<&Value>)> = Vec::new();
    for e in entries {
        let (day, _) = day_and_time(e["created"].as_i64().unwrap_or(0));
        match groups.last_mut() {
            Some((d, v)) if *d == day => v.push(e),
            _ => groups.push((day, vec![e])),
        }
    }
    groups
}

fn same_path_str(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        let s = s.replace('/', "\\");
        if cfg!(windows) {
            s.to_ascii_lowercase()
        } else {
            s
        }
    };
    norm(a) == norm(b)
}

impl UiApp {
    /// Enqueue an async thumbnail decode for a library or Recent Captures entry.
    pub(crate) fn queue_thumb(&mut self, e: &Value, ctx: &egui::Context) {
        let id = e["id"].as_u64().unwrap_or(0);
        if id == 0 || self.thumbs.contains_key(&id) || self.thumb_pending.contains(&id) {
            return;
        }
        if e["kind"].as_str() == Some("text") {
            self.store_thumb(id, None);
            return;
        }
        let Some(p) = e["path"].as_str() else {
            self.store_thumb(id, None);
            return;
        };
        if !std::path::Path::new(p).exists() {
            return;
        }
        let is_video = e["kind"].as_str() == Some("video");
        if self.video_worker.request_lib_thumb(
            LibThumbReq {
                id,
                path: PathBuf::from(p),
                is_video,
            },
            ctx,
        ) {
            self.thumb_pending.insert(id);
        }
    }

    pub(crate) fn store_thumb(&mut self, id: u64, tex: Option<egui::TextureHandle>) {
        const MAX_THUMBS: usize = 200;
        self.thumb_order.retain(|&x| x != id);
        self.thumb_order.push_back(id);
        self.thumbs.insert(id, tex);
        while self.thumb_order.len() > MAX_THUMBS {
            if let Some(old) = self.thumb_order.pop_front() {
                self.thumbs.remove(&old);
            }
        }
    }

    /// Full library view: captures grouped by day, newest first, with async thumbnails.
    pub(crate) fn library_view(&mut self, ui: &mut egui::Ui) {
        let cache_key = format!("{}\0{}", self.lib_query, self.lib_kind);
        let stale = self.lib_cache.0 != self.doc_rev
            || self.lib_cache.1 != cache_key
            || self
                .lib_cache
                .2
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(1500));
        if stale {
            let mut params = serde_json::Map::new();
            if !self.lib_query.is_empty() {
                params.insert("text".into(), json!(self.lib_query));
            }
            if !self.lib_kind.is_empty() {
                params.insert("kind".into(), json!(self.lib_kind));
            }
            let fresh = self
                .session
                .dispatch("library.list", &Value::Object(params))
                .ok()
                .and_then(|v| v.get("entries").cloned())
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            self.lib_cache = (
                self.doc_rev,
                cache_key,
                Some(std::time::Instant::now()),
                fresh,
            );
        }
        let entries = self.lib_cache.3.clone();
        crate::h_row(ui, |ui| {
            ui.label(
                egui::RichText::new(screenit_i18n::t("lib.title"))
                    .size(22.0)
                    .strong(),
            );
            ui.label(
                egui::RichText::new(screenit_i18n::tf(
                    "lib.count",
                    &[("n", &entries.len().to_string())],
                ))
                .size(13.0)
                .color(theme::MUTED),
            );
            ui.with_layout(crate::far_layout(), |ui| {
                egui::Frame::default()
                    .fill(theme::SURFACE)
                    .stroke(egui::Stroke::new(1.0, theme::BORDER))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (r, _) = ui
                                .allocate_exact_size(egui::Vec2::splat(16.0), egui::Sense::hover());
                            icons::paint(ui.painter(), Icon::Search, r, theme::MUTED);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.lib_query)
                                    .hint_text(screenit_i18n::t("lib.search"))
                                    .frame(egui::Frame::NONE)
                                    .desired_width(220.0),
                            );
                            if !self.lib_query.is_empty()
                                && theme::icon_button(ui, Icon::Close, "Clear search", false, 18.0)
                                    .clicked()
                            {
                                self.lib_query.clear();
                            }
                        });
                    });
            });
        });
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (kind, label) in [
                ("", "All"),
                ("image", "Images"),
                ("video", "Videos"),
                ("text", "Text"),
            ] {
                if theme::tab_pill(ui, Icon::Library, label, self.lib_kind == kind).clicked() {
                    self.lib_kind = kind;
                }
            }
        });
        ui.add_space(10.0);
        if entries.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    egui::RichText::new(screenit_i18n::t("lib.empty"))
                        .size(18.0)
                        .strong(),
                );
                ui.label(
                    egui::RichText::new(
                        "Captures are filed here by day and time as you take them.",
                    )
                    .color(theme::MUTED),
                );
            });
        }
        let mut action: Option<(&'static str, u64)> = None;
        let ctx = ui.ctx().clone();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (day, items) in group_by_day(&entries) {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(day).size(14.5).strong());
                        ui.label(
                            egui::RichText::new(format!("{}", items.len()))
                                .size(12.0)
                                .color(theme::MUTED),
                        );
                    });
                    ui.add_space(4.0);
                    let gap = 14.0;
                    let cols =
                        (((ui.available_width() + gap) / (THUMB_W + gap)).floor() as usize).max(1);
                    for row in items.chunks(cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(gap, gap);
                            for e in row.iter().copied() {
                                let id = e["id"].as_u64().unwrap_or(0);
                                self.queue_thumb(e, &ctx);
                                ui.push_id(id, |ui| {
                                    let (resp, title_str) = self.card_base(ui, e, id);
                                    let title =
                                        e["title"].as_str().unwrap_or("(untitled)").to_string();
                                    let mut del_clicked = false;
                                    let mut del_hovered = false;
                                    if ui.rect_contains_pointer(resp.rect) {
                                        let btn = egui::Rect::from_min_size(
                                            egui::pos2(
                                                resp.rect.max.x - 28.0,
                                                resp.rect.min.y + 8.0,
                                            ),
                                            egui::Vec2::splat(22.0),
                                        );
                                        let dr = ui.interact(
                                            btn,
                                            ui.scope_id().with(("lib-del", id)),
                                            egui::Sense::click(),
                                        );
                                        del_hovered = dr.hovered();
                                        ui.painter().rect_filled(
                                            btn,
                                            4.0,
                                            if del_hovered {
                                                theme::DANGER
                                            } else {
                                                egui::Color32::from_black_alpha(180)
                                            },
                                        );
                                        icons::paint(
                                            ui.painter(),
                                            Icon::Trash,
                                            btn.shrink(5.0),
                                            egui::Color32::WHITE,
                                        );
                                        if dr.on_hover_text("Delete capture").clicked() {
                                            del_clicked = true;
                                        }
                                    }
                                    if !del_hovered {
                                        resp.clone().on_hover_text(title_str);
                                    }
                                    if del_clicked {
                                        self.delete_confirm = Some((id, title.clone()));
                                    } else if resp.clicked() {
                                        action = Some(("open", id));
                                    }
                                    resp.context_menu(|ui| {
                                        ui.set_min_width(170.0);
                                        if ui.button(screenit_i18n::t("lib.copy")).clicked() {
                                            action = Some(("copy", id));
                                            ui.close();
                                        }
                                        if ui.button(screenit_i18n::t("lib.open")).clicked() {
                                            action = Some(("open", id));
                                            ui.close();
                                        }
                                        if ui
                                            .button(
                                                egui::RichText::new("Delete...")
                                                    .color(theme::DANGER_TEXT),
                                            )
                                            .clicked()
                                        {
                                            action = Some(("delete", id));
                                            ui.close();
                                        }
                                    });
                                });
                            }
                        });
                        ui.add_space(gap);
                    }
                }
            });
        if let Some((what, id)) = action {
            match what {
                "open" => self.open_library_entry(id, &entries, &ctx),
                "copy" => {
                    if self
                        .run("library.share", json!({"id": id, "mode": "clipboard"}))
                        .is_some()
                    {
                        self.status = screenit_i18n::t("status.copied");
                    }
                }
                _ => {
                    let title = entries
                        .iter()
                        .find(|e| e["id"].as_u64() == Some(id))
                        .and_then(|e| e["title"].as_str())
                        .unwrap_or("capture")
                        .to_string();
                    self.delete_confirm = Some((id, title));
                }
            }
        }
    }

    pub(crate) fn request_delete_current(&mut self) {
        let target = if self.video_editor.is_open() {
            Some(self.video_editor.path.clone())
        } else {
            self.open_source_path
                .as_ref()
                .or(self.last_saved.as_ref())
                .map(|p| p.to_string_lossy().into_owned())
        };
        let Some(target) = target else {
            self.status = "No saved library item is currently open.".to_string();
            return;
        };
        let entries = self
            .session
            .dispatch("library.list", &json!({}))
            .ok()
            .and_then(|v| v.get("entries").cloned())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        if let Some(e) = entries.iter().find(|e| {
            e["path"]
                .as_str()
                .is_some_and(|p| same_path_str(p, &target))
        }) {
            let id = e["id"].as_u64().unwrap_or(0);
            let title = e["title"].as_str().unwrap_or("capture").to_string();
            if id != 0 {
                self.delete_confirm = Some((id, title));
                return;
            }
        }
        self.status = "This file is not in the library index.".to_string();
    }

    pub(crate) fn clear_open_image(&mut self) {
        let _ = self.session.dispatch("doc.close", &json!({}));
        self.tex = None;
        self.doc_rev = self.doc_rev.wrapping_add(1);
        self.tex_rev = self.doc_rev;
        self.selected = None;
        self.editing = None;
        self.gesture = None;
        self.drag = None;
        self.pen.clear();
        self.sel_synced = None;
        self.reading = None;
        self.last_saved = None;
        self.open_source_path = None;
    }

    pub(crate) fn execute_delete_entry(&mut self, id: u64, delete_file: bool) {
        let removed_path = self
            .session
            .library
            .get(id)
            .map(|e| e.path.to_string_lossy().into_owned());
        let matches_video = removed_path.as_deref().is_some_and(|p| {
            self.video_editor.is_open() && same_path_str(&self.video_editor.path, p)
        });
        let matches_saved = removed_path.as_deref().is_some_and(|p| {
            self.open_source_path
                .as_deref()
                .is_some_and(|l| same_path_str(&l.to_string_lossy(), p))
        });
        if matches_video {
            // Release any open media handle before removing the file on Windows.
            self.video_editor
                .close_with_worker(&mut self.session, Some(&self.video_worker));
            self.open_source_path = None;
        }
        self.thumbs.remove(&id);
        self.thumb_order.retain(|&x| x != id);
        self.thumb_pending.remove(&id);
        self.recent_cache.1 = None;
        self.lib_cache.2 = None;
        if self
            .run(
                "library.delete",
                json!({"id": id, "delete_file": delete_file}),
            )
            .is_some()
        {
            if matches_saved {
                self.clear_open_image();
            }
            self.status = if delete_file {
                "Capture deleted from disk and library.".to_string()
            } else {
                "Capture removed from library list.".to_string()
            };
        }
    }

    pub(crate) fn open_library_entry(&mut self, id: u64, entries: &[Value], ctx: &egui::Context) {
        if self.video_editor.has_unsaved_edits() {
            let same_video = entries
                .iter()
                .find(|e| e["id"].as_u64() == Some(id))
                .is_some_and(|e| {
                    e["kind"].as_str() == Some("video")
                        && e["path"]
                            .as_str()
                            .is_some_and(|p| same_path_str(p, &self.video_editor.path))
                });
            if !same_video {
                self.unsaved_action = Some(crate::UnsavedAction::OpenEntry(id, entries.to_vec()));
                return;
            }
        }
        self.open_library_entry_now(id, entries, ctx);
    }

    pub(crate) fn open_library_entry_now(
        &mut self,
        id: u64,
        entries: &[Value],
        ctx: &egui::Context,
    ) {
        let Some(e) = entries.iter().find(|e| e["id"].as_u64() == Some(id)) else {
            return;
        };
        if e["kind"].as_str() == Some("text") {
            self.video_editor.close(&mut self.session);
            self.clear_open_image();
            let p = e["path"].as_str().map(PathBuf::from);
            self.last_saved = p.clone();
            self.open_source_path = p;
            let body = e["body"].as_str().unwrap_or("").to_string();
            self.reading = Some(screenit_i18n::display(&body));
            self.enter_view(ctx, View::Editor);
            self.status = screenit_i18n::t("status.opened_text");
            return;
        }
        self.reading = None;
        self.gesture = None;
        self.drag = None;
        self.pen.clear();
        if e["kind"].as_str() == Some("video") {
            let path = e["path"].as_str().unwrap_or_default().to_string();
            self.selected = None;
            self.editing = None;
            self.sel_synced = None;
            self.open_source_path = Some(PathBuf::from(&path));
            self.open_video_in_editor(ctx, &path, None);
        } else if self.run("library.open", json!({"id": id})).is_some() {
            self.video_editor.close(&mut self.session);
            self.selected = None;
            self.editing = None;
            self.sel_synced = None;
            let p = e["path"].as_str().map(PathBuf::from);
            self.last_saved = p.clone();
            self.open_source_path = p;
            self.fit = true;
            self.enter_view(ctx, View::Editor);
            self.status = "Opened from library".into();
        }
    }

    /// Saved grab, shown in place of the canvas (read-only). The text is already shaped.
    pub(crate) fn text_view(&mut self, ui: &mut egui::Ui) {
        let Some(text) = &self.reading else {
            return;
        };
        let mut shown = text.as_str();
        egui::Frame::default().inner_margin(18).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut shown)
                        .desired_width(f32::INFINITY)
                        .desired_rows(24)
                        .font(egui::TextStyle::Body),
                );
            });
        });
    }

    /// One library card: rounded thumbnail, capture time and title.
    fn card_base(&self, ui: &mut egui::Ui, e: &Value, id: u64) -> (egui::Response, String) {
        let size = egui::vec2(THUMB_W, THUMB_H + 48.0);
        let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
        let title = e["title"].as_str().unwrap_or("(untitled)").to_string();
        if !ui.is_rect_visible(rect) {
            return (resp, title);
        }
        let p = ui.painter();
        let hovered = resp.hovered();
        p.rect_filled(
            rect,
            8.0,
            if hovered {
                theme::SURFACE3
            } else {
                theme::SURFACE
            },
        );
        p.rect_stroke(
            rect,
            8.0,
            egui::Stroke::new(
                1.0,
                if hovered {
                    theme::SELECTED_BORDER
                } else {
                    theme::BORDER
                },
            ),
            egui::StrokeKind::Inside,
        );
        let thumb = egui::Rect::from_min_size(rect.min, egui::vec2(THUMB_W, THUMB_H)).shrink(6.0);
        p.rect_filled(thumb, 6.0, theme::BG);
        if let Some(Some(t)) = self.thumbs.get(&id) {
            let ts = t.size_vec2();
            let k = (thumb.width() / ts.x.max(1.0)).min(thumb.height() / ts.y.max(1.0));
            let r = egui::Rect::from_center_size(thumb.center(), ts * k);
            p.image(
                t.id(),
                r,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        } else if e["kind"].as_str() != Some("text")
            && e["path"]
                .as_str()
                .is_some_and(|path| !std::path::Path::new(path).exists())
        {
            p.text(
                thumb.center(),
                egui::Align2::CENTER_CENTER,
                "Missing file",
                egui::FontId::proportional(11.5),
                theme::DANGER_TEXT,
            );
        }
        if e["kind"].as_str() == Some("text") {
            let body = e["body"]
                .as_str()
                .unwrap_or(e["title"].as_str().unwrap_or(""));
            let shown = screenit_i18n::display(body);
            let width = thumb.width() - 16.0;
            let rtl = screenit_i18n::is_rtl();
            let galley = if rtl {
                let mut job = egui::text::LayoutJob::simple(
                    shown,
                    egui::FontId::proportional(13.0),
                    theme::TEXT,
                    width,
                );
                job.halign = egui::Align::RIGHT;
                p.layout_job(job)
            } else {
                p.layout(shown, egui::FontId::proportional(13.0), theme::TEXT, width)
            };
            let origin = if rtl {
                egui::pos2(thumb.max.x - 8.0, thumb.min.y + 8.0)
            } else {
                thumb.min + egui::vec2(8.0, 8.0)
            };
            p.with_clip_rect(thumb.shrink(4.0))
                .galley(origin, galley, theme::TEXT);
        } else if e["kind"].as_str() == Some("video") {
            let c = thumb.center();
            p.circle_filled(c, 19.0, egui::Color32::from_black_alpha(150));
            icons::paint(
                p,
                Icon::Play,
                egui::Rect::from_center_size(c + egui::vec2(2.0, 0.0), egui::Vec2::splat(15.0)),
                egui::Color32::WHITE,
            );
        }
        let (_, time) = day_and_time(e["created"].as_i64().unwrap_or(0));
        let title = e["title"].as_str().unwrap_or("(untitled)");
        let short: String = if title.chars().count() > 30 {
            title.chars().take(29).chain(std::iter::once('…')).collect()
        } else {
            title.to_owned()
        };
        let rtl = screenit_i18n::is_rtl();
        let (x, align) = if rtl {
            (rect.max.x - 12.0, egui::Align2::RIGHT_CENTER)
        } else {
            (rect.min.x + 12.0, egui::Align2::LEFT_CENTER)
        };
        let text_clip = p.with_clip_rect(rect.shrink(4.0));
        text_clip.text(
            egui::pos2(x, thumb.max.y + 14.0),
            align,
            time,
            egui::FontId::proportional(13.5),
            theme::TEXT,
        );
        text_clip.text(
            egui::pos2(x, thumb.max.y + 32.0),
            align,
            screenit_i18n::display(&short),
            egui::FontId::proportional(11.5),
            theme::MUTED,
        );
        (resp, title.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_group_by_local_day_in_order() {
        let day = 86_400;
        let base = 1_800_000_000i64 + 4 * 3600 + 1800; // 12:30 UTC, far from any local midnight
        let e = |t: i64| json!({"created": t});
        let entries = vec![e(base + day * 2), e(base + day * 2 - 60), e(base)];
        let g = group_by_day(&entries);
        assert_eq!(g.len(), 2, "two distinct days");
        assert_eq!(g[0].1.len(), 2);
        assert_eq!(g[1].1.len(), 1);
    }
}
