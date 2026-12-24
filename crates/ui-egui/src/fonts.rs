//! System fallback fonts for scripts egui's bundled fonts lack (Arabic, Japanese, Chinese).
//! Nothing is redistributed: the fonts come from the user's Windows installation.

use eframe::egui;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

fn font_cache() -> &'static Mutex<HashMap<String, Arc<egui::FontData>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<egui::FontData>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_font(dir: &std::path::Path, names: &[&str]) -> Option<(String, Arc<egui::FontData>)> {
    for name in names {
        let key = format!("system-{name}");
        if let Ok(g) = font_cache().lock()
            && let Some(data) = g.get(&key)
        {
            return Some((key, Arc::clone(data)));
        }
        let Ok(bytes) = std::fs::read(dir.join(name)) else {
            continue;
        };
        let data = Arc::new(egui::FontData::from_owned(bytes));
        if let Ok(mut g) = font_cache().lock() {
            g.insert(key.clone(), Arc::clone(&data));
        }
        return Some((key, data));
    }
    None
}

fn candidates(code: &str) -> &'static [&'static str] {
    match code.split('-').next().unwrap_or(code) {
        // Tahoma and Arial contain the Arabic presentation forms the shaper emits. Segoe UI
        // relies on OpenType shaping, which this renderer does not do, so it is not used.
        // Simplified Arabic was tried: several of its presentation forms are empty boxes.
        "ar" => &["tahoma.ttf", "arial.ttf"],
        "ja" => &["YuGothM.ttc", "meiryo.ttc", "msgothic.ttc"],
        "zh" => &["msyh.ttc", "msyh.ttf", "simsun.ttc"],
        // Kept as a fallback so Arabic text (a toast, a grab) still draws in other languages.
        _ => &["tahoma.ttf", "arial.ttf"],
    }
}

/// Install the egui defaults plus the first available system font for `code`.
pub fn install(ctx: &egui::Context, code: &str) {
    let mut defs = egui::FontDefinitions::default();
    let dir = std::env::var_os("WINDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "C:\\Windows".into())
        .join("Fonts");
    let base = code.split('-').next().unwrap_or(code);
    if let Some((key, data)) = load_font(&dir, candidates(code)) {
        defs.font_data.insert(key.clone(), data);
        let primary = base == "ar";
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            let list = defs.families.entry(family).or_default();
            if primary {
                // First, so Arabic presentation forms are taken from this font. The bundled
                // font has no Arabic, and a later fallback is skipped when an earlier font
                // claims the codepoint with an empty box.
                list.insert(0, key.clone());
            } else {
                list.push(key.clone());
            }
        }
    }
    // Keep Arabic readable even when the UI is set to Chinese/Japanese.
    if matches!(base, "ja" | "zh")
        && let Some((key, data)) = load_font(&dir, &["tahoma.ttf", "arial.ttf"])
    {
        defs.font_data.entry(key.clone()).or_insert(data);
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            defs.families.entry(family).or_default().push(key.clone());
        }
    }
    ctx.set_fonts(defs);
}
