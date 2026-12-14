//! Farben und Stil für Dark- und Light-Mode.

use eframe::egui::{self, Color32, CornerRadius, Stroke, Theme, Visuals};

pub const ACCENT: Color32 = Color32::from_rgb(0xE0, 0x6C, 0x2B); // Rost-Orange
pub const ACCENT_LIGHT: Color32 = Color32::from_rgb(0xC4, 0x55, 0x16);
pub const GREEN: Color32 = Color32::from_rgb(0x3F, 0xB9, 0x50);
pub const RED: Color32 = Color32::from_rgb(0xE5, 0x48, 0x4D);
pub const YELLOW: Color32 = Color32::from_rgb(0xD9, 0x9A, 0x1E);

pub fn folder_color(dark: bool) -> Color32 {
    if dark { Color32::from_rgb(0xF2, 0xB8, 0x4B) } else { Color32::from_rgb(0xD9, 0x95, 0x1E) }
}

pub fn file_color(ext: &str, dark: bool) -> Color32 {
    let (d, l) = match ext {
        "exe" | "msi" | "bat" | "cmd" | "ps1" => ((0x7A, 0xC8, 0x7A), (0x2E, 0x8B, 0x3E)),
        "zip" | "7z" | "rar" | "tar" | "gz" | "zst" | "iso" => ((0xC8, 0x9B, 0xF0), (0x7B, 0x4C, 0xB8)),
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "ico" => ((0x6C, 0xC4, 0xE8), (0x1E, 0x7E, 0xB0)),
        "mp4" | "mkv" | "avi" | "mov" | "mp3" | "wav" | "flac" => ((0xF0, 0x86, 0x9A), (0xC0, 0x3A, 0x55)),
        "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "cs" | "java" | "go" | "json" | "toml" | "xml" | "yml" | "yaml" => {
            ((0xF0, 0x9A, 0x5A), (0xB8, 0x5A, 0x1A))
        }
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" => ((0xA8, 0xB4, 0xC8), (0x50, 0x5C, 0x70)),
        _ => ((0x9A, 0xA0, 0xAA), (0x70, 0x76, 0x80)),
    };
    let (r, g, b) = if dark { d } else { l };
    Color32::from_rgb(r, g, b)
}

pub fn icon_for(entry_is_dir: bool, ext: &str) -> &'static str {
    if entry_is_dir {
        return "🗀";
    }
    match ext {
        "zip" | "7z" | "rar" | "tar" | "gz" | "zst" | "iso" => "📦",
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "ico" => "🖼",
        "mp4" | "mkv" | "avi" | "mov" => "🎞",
        "mp3" | "wav" | "flac" | "ogg" => "🎵",
        "exe" | "msi" | "bat" | "cmd" | "ps1" => "⚙",
        "pdf" | "doc" | "docx" | "txt" | "md" => "🗎",
        _ => "🗋",
    }
}

pub fn apply(ctx: &egui::Context) {
    ctx.set_visuals_of(Theme::Dark, dark());
    ctx.set_visuals_of(Theme::Light, light());
    for theme in [Theme::Dark, Theme::Light] {
        ctx.style_mut_of(theme, |s| {
            s.spacing.item_spacing = egui::vec2(8.0, 5.0);
            s.spacing.button_padding = egui::vec2(8.0, 4.0);
            s.spacing.interact_size.y = 24.0;
            s.spacing.scroll.floating = true;
            s.text_styles.iter_mut().for_each(|(ts, f)| {
                if matches!(ts, egui::TextStyle::Body | egui::TextStyle::Button) {
                    f.size = 13.5;
                }
            });
        });
    }
}

fn common(v: &mut Visuals, accent: Color32) {
    let r = CornerRadius::same(6);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.inactive.corner_radius = r;
    v.widgets.hovered.corner_radius = r;
    v.widgets.active.corner_radius = r;
    v.widgets.open.corner_radius = r;
    v.selection.bg_fill = accent.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0, accent);
    v.hyperlink_color = accent;
}

fn dark() -> Visuals {
    let mut v = Visuals::dark();
    common(&mut v, ACCENT);
    v.panel_fill = Color32::from_rgb(0x1C, 0x1E, 0x24);
    v.window_fill = Color32::from_rgb(0x23, 0x26, 0x2D);
    v.extreme_bg_color = Color32::from_rgb(0x15, 0x17, 0x1B);
    v.faint_bg_color = Color32::from_rgb(0x21, 0x24, 0x2A);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x2E, 0x32, 0x3A));
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x2A, 0x2D, 0x35);
    v.widgets.inactive.bg_fill = Color32::from_rgb(0x2A, 0x2D, 0x35);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x34, 0x38, 0x42);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(0x3C, 0x41, 0x4C);
    v
}

fn light() -> Visuals {
    let mut v = Visuals::light();
    common(&mut v, ACCENT_LIGHT);
    v.panel_fill = Color32::from_rgb(0xF6, 0xF7, 0xF9);
    v.window_fill = Color32::WHITE;
    v.extreme_bg_color = Color32::WHITE;
    v.faint_bg_color = Color32::from_rgb(0xF0, 0xF2, 0xF5);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0xDD, 0xE0, 0xE6));
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0xEA, 0xEC, 0xF0);
    v.widgets.inactive.bg_fill = Color32::from_rgb(0xEA, 0xEC, 0xF0);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0xE0, 0xE3, 0xE9);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(0xD6, 0xDA, 0xE1);
    v
}
