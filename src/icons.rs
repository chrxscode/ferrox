//! Echte Windows-Shell-Symbole (wie im Windows Explorer) als egui-Texturen.
//!
//! Für normale Dateien wird das Symbol nur anhand der Endung geholt
//! (`SHGFI_USEFILEATTRIBUTES`, kein Festplattenzugriff) und je Endung gecacht.
//! Programme, Verknüpfungen und Symboldateien haben eigene Symbole: die werden
//! pro Pfad geholt, aber nur auf lokalen Laufwerken (Netzwerk wäre zu langsam).

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HBITMAP, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
};
use windows::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::HSTRING;

use crate::fsutil::{Entry, extension_lower};

/// Endungen, deren Symbol in der Datei selbst steckt.
const PER_FILE: &[&str] = &["exe", "lnk", "ico", "url", "msc", "cpl", "scr", "appref-ms"];
const MAX_PER_FILE_ICONS: usize = 2000;

#[derive(Default)]
pub struct IconCache {
    map: HashMap<String, Option<TextureHandle>>,
    per_file_count: usize,
}

impl IconCache {
    fn load(&mut self, ctx: &egui::Context, key: String, f: impl FnOnce() -> Option<ColorImage>) -> Option<TextureHandle> {
        if let Some(t) = self.map.get(&key) {
            return t.clone();
        }
        let tex = f().map(|img| ctx.load_texture(format!("icon:{key}"), img, TextureOptions::LINEAR));
        self.map.insert(key, tex.clone());
        tex
    }

    /// Symbol eines allgemeinen Ordners.
    pub fn folder(&mut self, ctx: &egui::Context) -> Option<TextureHandle> {
        self.load(ctx, "<folder>".into(), || shell_icon("ordner", FILE_ATTRIBUTE_DIRECTORY, true))
    }

    /// Symbol nach Dateiendung (ohne Festplattenzugriff).
    pub fn by_ext(&mut self, ctx: &egui::Context, name: &str) -> Option<TextureHandle> {
        let ext = extension_lower(name);
        self.load(ctx, format!(".{ext}"), || {
            let fake = if ext.is_empty() { "datei".to_string() } else { format!("datei.{ext}") };
            shell_icon(&fake, FILE_ATTRIBUTE_NORMAL, true)
        })
    }

    /// Echtes Symbol eines Pfads (Laufwerke, Sonderordner wie Desktop/Downloads, Programme).
    pub fn by_path(&mut self, ctx: &egui::Context, path: &Path) -> Option<TextureHandle> {
        let key = format!("path:{}", path.to_string_lossy().to_lowercase());
        let p = path.to_string_lossy().into_owned();
        self.load(ctx, key, || shell_icon(&p, FILE_ATTRIBUTE_NORMAL, false))
    }

    pub fn for_entry(&mut self, ctx: &egui::Context, e: &Entry, in_zip: bool, is_drive: bool) -> Option<TextureHandle> {
        if is_drive {
            return self.by_path(ctx, &e.path).or_else(|| self.folder(ctx));
        }
        if e.is_dir {
            return self.folder(ctx);
        }
        let ext = e.extension_lower();
        let local = !e.path.to_string_lossy().starts_with(r"\\");
        if !in_zip && local && PER_FILE.contains(&ext.as_str()) && self.per_file_count < MAX_PER_FILE_ICONS {
            let key = format!("path:{}", e.path.to_string_lossy().to_lowercase());
            if !self.map.contains_key(&key) {
                self.per_file_count += 1;
            }
            if let Some(t) = self.by_path(ctx, &e.path) {
                return Some(t);
            }
        }
        self.by_ext(ctx, &e.name)
    }
}

fn shell_icon(path: &str, attrs: FILE_FLAGS_AND_ATTRIBUTES, use_attrs: bool) -> Option<ColorImage> {
    let h = HSTRING::from(path);
    let mut info = SHFILEINFOW::default();
    let mut flags = SHGFI_FLAGS(SHGFI_ICON.0 | SHGFI_LARGEICON.0);
    if use_attrs {
        flags = SHGFI_FLAGS(flags.0 | SHGFI_USEFILEATTRIBUTES.0);
    }
    let ok = unsafe { SHGetFileInfoW(&h, attrs, Some(&mut info), std::mem::size_of::<SHFILEINFOW>() as u32, flags) };
    if ok == 0 || info.hIcon.is_invalid() {
        return None;
    }
    let img = unsafe { hicon_to_image(info.hIcon) };
    unsafe {
        let _ = DestroyIcon(info.hIcon);
    }
    img
}

unsafe fn bitmap_bits(hbm: HBITMAP, w: i32, h: i32) -> Option<Vec<u8>> {
    unsafe {
        let dc = CreateCompatibleDC(None);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // von oben nach unten
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(dc, hbm, 0, h as u32, Some(buf.as_mut_ptr() as *mut c_void), &mut bmi, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        (lines > 0).then_some(buf)
    }
}

unsafe fn hicon_to_image(hicon: HICON) -> Option<ColorImage> {
    unsafe {
        let mut ii = ICONINFO::default();
        GetIconInfo(hicon, &mut ii).ok()?;
        let cleanup = |ii: &ICONINFO| {
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
            }
        };
        if ii.hbmColor.is_invalid() {
            cleanup(&ii);
            return None;
        }
        let mut bm = BITMAP::default();
        GetObjectW(HGDIOBJ(ii.hbmColor.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut BITMAP as *mut c_void));
        let (w, h) = (bm.bmWidth, bm.bmHeight);
        if w <= 0 || h <= 0 {
            cleanup(&ii);
            return None;
        }
        let Some(mut px) = bitmap_bits(ii.hbmColor, w, h) else {
            cleanup(&ii);
            return None;
        };
        // Ältere Symbole ohne Alphakanal: Transparenz aus der Maske nehmen.
        let has_alpha = px.chunks_exact(4).any(|c| c[3] != 0);
        if !has_alpha {
            if let Some(mask) = bitmap_bits(ii.hbmMask, w, h) {
                for (c, m) in px.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                    c[3] = if m[0] == 0 { 255 } else { 0 };
                }
            } else {
                px.chunks_exact_mut(4).for_each(|c| c[3] = 255);
            }
        }
        cleanup(&ii);
        // BGRA -> RGBA
        for c in px.chunks_exact_mut(4) {
            c.swap(0, 2);
        }
        Some(ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &px))
    }
}
