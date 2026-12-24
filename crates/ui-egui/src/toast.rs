//! A short always-on-top notice. It stays visible while the main window is parked off-screen.

use crate::UiApp;
use eframe::egui::{self, Pos2, ViewportBuilder, ViewportId};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Notice {
    pub title: String,
    pub detail: String,
    pub until: Instant,
    /// Progress notice shown over a capture: excluded from screenshots, no Dismiss button.
    pub progress: bool,
    pub excluded: bool,
}

/// Window title of the progress notice (unique so it can be found and hidden from capture).
const PROGRESS_TITLE: &str = "screenIt scrolling";
/// Window title of non-progress notices (distinct from the main window title).
const NOTICE_TITLE: &str = "screenIt notice";

impl Notice {
    /// "Scrolling capture: page N" while a scrolling capture runs.
    pub fn scrolling(page: usize) -> Self {
        Self {
            title: screenit_i18n::tf("toast.scrolling", &[("n", &page.to_string())]),
            detail: screenit_i18n::t("toast.scrolling.detail"),
            until: Instant::now() + Duration::from_secs(3),
            progress: true,
            excluded: false,
        }
    }

    /// `saved` is true when the text was also written into the library.
    pub fn copied(detail: &str, saved: bool) -> Self {
        let key = if saved {
            "toast.copied_saved"
        } else {
            "toast.copied"
        };
        let preview: String = detail.chars().take(120).collect();
        Self {
            title: screenit_i18n::t(key),
            detail: screenit_i18n::display(&preview),
            until: Instant::now() + Duration::from_secs(6),
            progress: false,
            excluded: false,
        }
    }
}

pub fn drive(app: &mut UiApp, ctx: &egui::Context) {
    let Some(notice) = app.toast.clone() else {
        return;
    };
    if Instant::now() >= notice.until {
        app.toast = None;
        return;
    }
    ctx.request_repaint_after(Duration::from_millis(200));
    let ppp = ctx.pixels_per_point().max(0.1);
    let (ax, ay) = screenit_platform::window::cursor_pos().unwrap_or((0, 0));
    let (ox, oy, w, h) = match screenit_platform::window::work_area_at(ax, ay) {
        Some((wx, wy, ww, wh)) => (
            wx as f32 / ppp,
            wy as f32 / ppp,
            ww.max(1) as f32 / ppp,
            wh.max(1) as f32 / ppp,
        ),
        None => {
            let (mw, mh) = ctx.input(|i| {
                i.viewport()
                    .monitor_size
                    .map(|s| (s.x, s.y))
                    .unwrap_or((1280.0, 800.0))
            });
            (0.0, 0.0, mw, mh)
        }
    };
    let extra_lines = (notice.detail.chars().count() / 48).min(4) as f32;
    let height = if notice.progress { 76.0 } else { 96.0 } + extra_lines * 16.0;
    let builder = ViewportBuilder::default()
        .with_title(if notice.progress {
            PROGRESS_TITLE
        } else {
            NOTICE_TITLE
        })
        .with_decorations(false)
        .with_always_on_top()
        .with_transparent(true)
        .with_taskbar(false)
        .with_active(false)
        .with_inner_size([420.0, height])
        .with_position(Pos2::new(
            (ox + w - 436.0).max(ox + 16.0),
            (oy + h - height - 16.0).max(oy + 16.0),
        ));
    let mut dismiss = false;
    ctx.show_viewport_immediate(ViewportId::from_hash_of("scit-toast"), builder, |ui, _| {
        egui::Frame::default()
            .fill(crate::theme::SURFACE)
            .stroke(egui::Stroke::new(1.0, crate::theme::BORDER))
            .corner_radius(8)
            .inner_margin(14)
            .show(ui, |ui| {
                ui.with_layout(crate::column_layout(), |ui| {
                    ui.label(
                        egui::RichText::new(&notice.title)
                            .size(13.5)
                            .strong()
                            .color(crate::theme::TEXT),
                    );
                    if !notice.detail.is_empty() {
                        ui.label(
                            egui::RichText::new(&notice.detail)
                                .size(12.0)
                                .color(crate::theme::MUTED),
                        );
                    }
                    if !notice.progress {
                        dismiss = ui.button(screenit_i18n::t("toast.dismiss")).clicked();
                    }
                });
            });
    });
    if notice.progress && !notice.excluded {
        // Keep the notice out of the pictures being taken (cached once applied).
        if screenit_platform::window::exclude_from_capture(PROGRESS_TITLE)
            && let Some(n) = &mut app.toast
        {
            n.excluded = true;
        }
    }
    if dismiss {
        app.toast = None;
    }
}
