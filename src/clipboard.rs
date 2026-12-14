//! Austausch von Dateien über die Windows-Zwischenablage (CF_HDROP), damit
//! Kopieren/Einfügen auch zwischen CBS Explorer und dem Windows Explorer klappt.

use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;

use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows::core::w;

const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_MOVE: u32 = 2;

struct ClipGuard;
impl Drop for ClipGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn open() -> Option<ClipGuard> {
    for _ in 0..5 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return Some(ClipGuard);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    None
}

fn alloc_bytes(bytes: &[u8]) -> Option<HGLOBAL> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        Some(h)
    }
}

/// Legt Dateien in die Zwischenablage (`cut` = Ausschneiden).
pub fn set_files(paths: &[PathBuf], cut: bool) -> bool {
    let mut list: Vec<u16> = Vec::new();
    for p in paths {
        list.extend(p.as_os_str().encode_wide());
        list.push(0);
    }
    list.push(0);
    let header = DROPFILES {
        pFiles: std::mem::size_of::<DROPFILES>() as u32,
        fWide: true.into(),
        ..Default::default()
    };
    let mut bytes = Vec::with_capacity(std::mem::size_of::<DROPFILES>() + list.len() * 2);
    bytes.extend_from_slice(unsafe {
        std::slice::from_raw_parts(&header as *const DROPFILES as *const u8, std::mem::size_of::<DROPFILES>())
    });
    for c in list {
        bytes.extend_from_slice(&c.to_le_bytes());
    }
    let effect = if cut { DROPEFFECT_MOVE } else { DROPEFFECT_COPY };

    let Some(_g) = open() else { return false };
    unsafe {
        let _ = EmptyClipboard();
        let Some(h) = alloc_bytes(&bytes) else { return false };
        if SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(h.0))).is_err() {
            return false;
        }
        let fmt = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        if let Some(h2) = alloc_bytes(&effect.to_le_bytes()) {
            let _ = SetClipboardData(fmt, Some(HANDLE(h2.0)));
        }
    }
    true
}

/// Liest Dateien aus der Zwischenablage. Rückgabe: (Pfade, ausgeschnitten?)
pub fn get_files() -> Option<(Vec<PathBuf>, bool)> {
    unsafe {
        IsClipboardFormatAvailable(CF_HDROP.0 as u32).ok()?;
    }
    let _g = open()?;
    unsafe {
        let h = GetClipboardData(CF_HDROP.0 as u32).ok()?;
        let hdrop = HDROP(h.0);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(hdrop, i, Some(&mut buf));
            out.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
        let fmt = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        let mut cut = false;
        if let Ok(he) = GetClipboardData(fmt) {
            let p = GlobalLock(HGLOBAL(he.0)) as *const u32;
            if !p.is_null() {
                cut = *p & DROPEFFECT_MOVE != 0;
                let _ = GlobalUnlock(HGLOBAL(he.0));
            }
        }
        Some((out, cut))
    }
}

/// Text (z. B. Pfade) in die Zwischenablage.
pub fn set_text(ctx: &eframe::egui::Context, text: String) {
    ctx.copy_text(text);
}
