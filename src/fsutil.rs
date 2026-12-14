use std::cmp::Ordering;
use std::ffi::c_void;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows::core::HSTRING;

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub modified_str: String,
    pub type_str: String,
    pub hidden: bool,
    pub is_link: bool,
    /// Nur für Suchergebnisse: übergeordneter Ordner (Anzeige).
    pub parent_str: String,
    /// Nur für Laufwerke: freie Bytes.
    pub free: Option<u64>,
}

impl Entry {
    pub fn from_path_meta(path: PathBuf, name: String, meta: &std::fs::Metadata) -> Self {
        let attrs = meta.file_attributes();
        let is_dir = meta.is_dir();
        let modified = meta.modified().ok();
        let type_str = type_label(&name, is_dir);
        Entry {
            name,
            path,
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            modified,
            modified_str: modified.map(format_time).unwrap_or_default(),
            type_str,
            hidden: attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0,
            is_link: attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0,
            parent_str: String::new(),
            free: None,
        }
    }

    pub fn extension_lower(&self) -> String {
        extension_lower(&self.name)
    }
}

pub fn extension_lower(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => name[i + 1..].to_lowercase(),
        _ => String::new(),
    }
}

pub fn type_label(name: &str, is_dir: bool) -> String {
    if is_dir {
        return "Dateiordner".into();
    }
    let ext = extension_lower(name);
    if ext.is_empty() {
        "Datei".into()
    } else {
        format!("{}-Datei", ext.to_uppercase())
    }
}

pub fn is_zip(name: &str) -> bool {
    matches!(extension_lower(name).as_str(), "zip" | "jar" | "nupkg" | "vsix" | "docx" | "xlsx" | "pptx" | "epub")
}

/// Liefert den Servernamen, wenn `p` nur `\\server` ist (ohne Freigabe).
pub fn unc_server(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    let rest = s.strip_prefix(r"\\")?.trim_end_matches(['\\', '/']);
    if rest.is_empty() || rest.starts_with('?') || rest.starts_with('.') || rest.contains(['\\', '/']) {
        return None;
    }
    Some(rest.to_string())
}

/// Wurzel einer UNC-Freigabe (`\\server\freigabe`)? Liefert dann den Server.
pub fn unc_share_root(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    let rest = s.strip_prefix(r"\\")?.trim_end_matches(['\\', '/']);
    let mut parts = rest.split(['\\', '/']);
    let server = parts.next().filter(|x| !x.is_empty() && *x != "?" && *x != ".")?;
    let _share = parts.next().filter(|x| !x.is_empty())?;
    if parts.next().is_some() {
        return None;
    }
    Some(server.to_string())
}

/// Listet die Datei-Freigaben eines Servers (`\\server`).
pub fn list_shares(server: &str) -> Result<Vec<Entry>, String> {
    use windows::Win32::NetworkManagement::NetManagement::{MAX_PREFERRED_LENGTH, NetApiBufferFree};
    use windows::Win32::Storage::FileSystem::{NetShareEnum, SHARE_INFO_1};
    let name = HSTRING::from(format!(r"\\{server}"));
    let mut buf: *mut u8 = std::ptr::null_mut();
    let (mut read, mut total) = (0u32, 0u32);
    let rc = unsafe { NetShareEnum(&name, 1, &mut buf, MAX_PREFERRED_LENGTH, &mut read, &mut total, None) };
    if rc != 0 {
        let msg = std::io::Error::from_raw_os_error(rc as i32);
        return Err(format!(r"\\{server}: {msg}"));
    }
    let mut out = Vec::new();
    unsafe {
        let items = std::slice::from_raw_parts(buf as *const SHARE_INFO_1, read as usize);
        for it in items {
            // Nur Datei-Freigaben (keine Drucker, IPC$ usw.).
            if it.shi1_type.0 & 0xFF != 0 {
                continue;
            }
            let share = it.shi1_netname.to_string().unwrap_or_default();
            let remark = it.shi1_remark.to_string().unwrap_or_default();
            out.push(Entry {
                path: PathBuf::from(format!(r"\\{server}\{share}")),
                hidden: false, // Admin-Freigaben (C$) immer zeigen: auf Servern oft gebraucht
                type_str: if remark.is_empty() { "Netzwerkfreigabe".into() } else { format!("Freigabe – {remark}") },
                name: share,
                is_dir: true,
                size: 0,
                modified: None,
                modified_str: String::new(),
                is_link: false,
                parent_str: String::new(),
                free: None,
            });
        }
        NetApiBufferFree(Some(buf as *const c_void));
    }
    Ok(out)
}

/// Listet ein Verzeichnis. Unter Windows liefert `read_dir` die Metadaten direkt
/// aus FindFirstFile/FindNextFile, d. h. ohne zusätzlichen Systemaufruf je Datei.
pub fn list_dir(path: &Path) -> Result<Vec<Entry>, String> {
    if let Some(server) = unc_server(path) {
        return list_shares(&server);
    }
    let rd = std::fs::read_dir(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let mut out = Vec::with_capacity(256);
    for de in rd.flatten() {
        let Ok(meta) = de.metadata() else { continue };
        let name = de.file_name().to_string_lossy().into_owned();
        out.push(Entry::from_path_meta(de.path(), name, &meta));
    }
    Ok(out)
}

pub struct DriveInfo {
    pub root: PathBuf,
    pub label: String,
    pub kind: &'static str,
    pub total: u64,
    pub free: u64,
}

pub fn drives() -> Vec<DriveInfo> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = format!("{letter}:\\");
        let h = HSTRING::from(root.as_str());
        let kind = match unsafe { GetDriveTypeW(&h) } {
            2 => "Wechseldatenträger",
            3 => "Lokaler Datenträger",
            4 => "Netzlaufwerk",
            5 => "CD/DVD",
            6 => "RAM-Disk",
            _ => "Laufwerk",
        };
        let mut name_buf = [0u16; 261];
        let label = if unsafe {
            GetVolumeInformationW(&h, Some(&mut name_buf), None, None, None, None)
        }
        .is_ok()
        {
            let len = name_buf.iter().position(|&c| c == 0).unwrap_or(0);
            String::from_utf16_lossy(&name_buf[..len])
        } else {
            String::new()
        };
        let (free, total) = disk_space(Path::new(&root)).unwrap_or((0, 0));
        out.push(DriveInfo {
            root: PathBuf::from(root),
            label: if label.is_empty() { kind.to_string() } else { label },
            kind,
            total,
            free,
        });
    }
    out
}

/// (frei, gesamt) in Bytes.
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    let h = HSTRING::from(path.as_os_str());
    let mut free = 0u64;
    let mut total = 0u64;
    unsafe { GetDiskFreeSpaceExW(&h, Some(&mut free), Some(&mut total), None) }.ok()?;
    Some((free, total))
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else if v >= 10.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
    .replace('.', ",")
}

pub fn format_time(t: SystemTime) -> String {
    let Ok(ts) = jiff::Timestamp::try_from(t) else { return String::new() };
    ts.to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%d.%m.%Y %H:%M")
        .to_string()
}

/// Natürliche, groß-/kleinschreibungsunabhängige Sortierung ("Datei2" < "Datei10").
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let mut na = String::new();
                    while let Some(&c) = ai.peek() {
                        if c.is_ascii_digit() { na.push(c); ai.next(); } else { break; }
                    }
                    let mut nb = String::new();
                    while let Some(&c) = bi.peek() {
                        if c.is_ascii_digit() { nb.push(c); bi.next(); } else { break; }
                    }
                    let ta = na.trim_start_matches('0');
                    let tb = nb.trim_start_matches('0');
                    let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                } else {
                    let la = ca.to_lowercase().next().unwrap_or(ca);
                    let lb = cb.to_lowercase().next().unwrap_or(cb);
                    if la != lb {
                        return la.cmp(&lb);
                    }
                    ai.next();
                    bi.next();
                }
            }
        }
    }
}

/// Liefert einen freien Namen im Stil "Name (2).ext".
pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or(Path::new(""));
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
    let is_dir = path.is_dir();
    for n in 2.. {
        let cand = if is_dir {
            parent.join(format!("{} ({n})", path.file_name().unwrap_or_default().to_string_lossy()))
        } else {
            parent.join(format!("{stem} ({n}){ext}"))
        };
        if !cand.exists() {
            return cand;
        }
    }
    unreachable!()
}

/// Wandelt einen Pfad für Win32-APIs in die lange Form (`\\?\…`) um, damit
/// auch Pfade über 260 Zeichen funktionieren.
pub fn long_path(p: &Path) -> HSTRING {
    let s = p.as_os_str().to_string_lossy();
    if s.len() < 240 || s.starts_with(r"\\?\") {
        return HSTRING::from(p.as_os_str());
    }
    let s = s.replace('/', "\\");
    if let Some(rest) = s.strip_prefix(r"\\") {
        HSTRING::from(format!(r"\\?\UNC\{rest}"))
    } else {
        HSTRING::from(format!(r"\\?\{s}"))
    }
}

/// Wildcard-Abgleich (`*`, `?`), Eingaben bereits in Kleinbuchstaben.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural() {
        assert_eq!(natural_cmp("Datei2", "Datei10"), Ordering::Less);
        assert_eq!(natural_cmp("a", "B"), Ordering::Less);
        assert_ne!(natural_cmp("x01", "x1"), Ordering::Equal);
    }

    #[test]
    fn wildcard() {
        assert!(wildcard_match("*.rs", "main.rs"));
        assert!(wildcard_match("ma?n.*", "main.rs"));
        assert!(!wildcard_match("*.txt", "main.rs"));
    }

    #[test]
    fn unc() {
        assert_eq!(unc_server(Path::new(r"\\srv01")), Some("srv01".into()));
        assert_eq!(unc_server(Path::new(r"\\srv01\")), Some("srv01".into()));
        assert_eq!(unc_server(Path::new(r"\\srv01\daten")), None);
        assert_eq!(unc_server(Path::new(r"C:\Windows")), None);
        assert_eq!(unc_share_root(Path::new(r"\\srv01\daten\")), Some("srv01".into()));
        assert_eq!(unc_share_root(Path::new(r"\\srv01\daten\x")), None);
    }

    #[test]
    fn sizes() {
        assert_eq!(format_size(500), "500 B");
        assert_eq!(format_size(1536), "1,50 KB");
    }
}
