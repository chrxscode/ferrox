//! Löschvorschläge für die Speicheranalyse: erkennt aus dem Scan-Baum
//! temporäre Dateien, Caches, Absturzberichte, Build-Ordner, alte Downloads,
//! große alte Dateien – und sucht im Hintergrund nach doppelten Dateien.
//!
//! Es wird hier nichts gelöscht; die Vorschläge liefern nur Pfade und
//! Baum-Schlüssel, die Oberfläche fragt nach und löscht.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::usage::{RowKey, UsageTree};

const MIB: u64 = 1024 * 1024;
const DAY: i64 = 86_400;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Category {
    Temp,
    Cache,
    RecycleBin,
    Dumps,
    WindowsLeftovers,
    DevBuild,
    OldDownloads,
    LargeOld,
    Duplicates,
}

impl Category {
    pub const ALL: [Category; 9] = [
        Category::Temp,
        Category::Cache,
        Category::RecycleBin,
        Category::Dumps,
        Category::WindowsLeftovers,
        Category::DevBuild,
        Category::OldDownloads,
        Category::LargeOld,
        Category::Duplicates,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Category::Temp => "Temporäre Dateien",
            Category::Cache => "Caches (Browser, Programme)",
            Category::RecycleBin => "Papierkorb",
            Category::Dumps => "Absturzberichte und alte Protokolle",
            Category::WindowsLeftovers => "Windows-Update-Reste",
            Category::DevBuild => "Entwickler-Ordner (Build, Abhängigkeiten)",
            Category::OldDownloads => "Alte Installer und Archive in Downloads",
            Category::LargeOld => "Große, lange unveränderte Dateien",
            Category::Duplicates => "Doppelte Dateien",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Category::Temp => "🗑",
            Category::Cache => "🔄",
            Category::RecycleBin => "♻",
            Category::Dumps => "⚠",
            Category::WindowsLeftovers => "🖥",
            Category::DevBuild => "🔧",
            Category::OldDownloads => "⬇",
            Category::LargeOld => "🐘",
            Category::Duplicates => "📑",
        }
    }

    /// „sicher“ = wird von Windows/Programmen nicht mehr gebraucht oder neu erzeugt.
    pub fn safe(self) -> bool {
        matches!(
            self,
            Category::Temp | Category::Cache | Category::RecycleBin | Category::Dumps | Category::WindowsLeftovers
        )
    }

    /// Wird beim ersten Anzeigen automatisch angehakt?
    pub fn preselect(self) -> bool {
        // Den Papierkorb leeren ist endgültig – das soll bewusst gewählt werden.
        self.safe() && self != Category::RecycleBin
    }

    pub fn hint(self) -> &'static str {
        match self {
            Category::Temp => "Nur Einträge, die seit mindestens einem Tag unverändert sind. Gerade benutzte Dateien werden übersprungen.",
            Category::Cache => "Wird bei Bedarf automatisch neu angelegt. Den Browser bzw. das Programm vorher schließen.",
            Category::RecycleBin => "Leert den Papierkorb des Laufwerks endgültig (Windows fragt noch einmal nach).",
            Category::Dumps => "Speicherabbilder nach Abstürzen und alte Protokolldateien – nur für Fehleranalysen nützlich.",
            Category::WindowsLeftovers => "Reste von Windows-Upgrades und bereits installierte Update-Downloads. Braucht Administratorrechte.",
            Category::DevBuild => "Lässt sich mit dem Build-Werkzeug wiederherstellen (npm install, cargo build …) – kostet aber Zeit.",
            Category::OldDownloads => "Installationsdateien und Archive, die seit über 90 Tagen unverändert sind.",
            Category::LargeOld => "Über 500 MB und seit über einem Jahr unverändert. Bitte einzeln prüfen.",
            Category::Duplicates => "Inhaltlich identische Dateien. Die älteste Kopie bleibt immer erhalten. Vorsicht bei Dateien, die ein Programm oder Spiel braucht.",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Special {
    /// Papierkorb des Laufwerks leeren (SHEmptyRecycleBin) statt Dateien löschen.
    EmptyRecycleBin,
}

#[derive(Clone, Debug)]
pub struct Suggestion {
    pub cat: Category,
    /// Eindeutige Kennung (für das Häkchen).
    pub id: RowKey,
    /// Angezeigter Pfad.
    pub path: PathBuf,
    /// Was gelöscht wird (Ordner oder Dateien des Baums).
    pub keys: Vec<RowKey>,
    pub size: u64,
    pub reason: String,
    pub admin: bool,
    pub special: Option<Special>,
}

/// Bekannte Orte, einmal pro Analyse ermittelt (alles klein geschrieben, ohne „\“ am Ende).
struct Known {
    admin_needed: bool,
    windir: String,
    system_dirs: Vec<String>,
    now: i64,
}

impl Known {
    fn new() -> Self {
        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        let windir = norm(&env("WINDIR", r"C:\Windows"));
        let system_dirs = vec![
            windir.clone(),
            norm(&env("ProgramFiles", r"C:\Program Files")),
            norm(&env("ProgramFiles(x86)", r"C:\Program Files (x86)")),
            norm(&env("ProgramData", r"C:\ProgramData")),
        ];
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        Known { admin_needed: !is_admin(), windir, system_dirs, now }
    }

    fn age_days(&self, mtime: i64) -> i64 {
        if mtime <= 0 { 0 } else { (self.now - mtime) / DAY }
    }
}

fn norm(p: &str) -> String {
    p.trim_end_matches('\\').to_lowercase()
}

fn lower(p: &Path) -> String {
    norm(&p.to_string_lossy())
}

fn under(p: &str, base: &str) -> bool {
    p == base || (p.len() > base.len() && p.starts_with(base) && p.as_bytes()[base.len()] == b'\\')
}

fn ext(name: &str) -> String {
    crate::fsutil::extension_lower(name)
}

pub fn is_admin() -> bool {
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

/// Erzeugt alle Vorschläge (ohne Duplikate) aus dem Baum.
pub fn analyze(tree: &UsageTree) -> Vec<Suggestion> {
    let k = Known::new();
    let n = tree.nodes.len();
    // Jüngste Änderung je Ordner (inkl. Unterordner); Kinder haben größere IDs.
    let mut newest = vec![0i64; n];
    for id in (0..n).rev() {
        let node = &tree.nodes[id];
        if node.removed {
            continue;
        }
        let f = node.files.iter().filter(|f| !f.removed).map(|f| f.mtime).max().unwrap_or(0);
        newest[id] = newest[id].max(f);
        if let Some(p) = node.parent {
            newest[p] = newest[p].max(newest[id]);
        }
    }
    let mut out = Vec::new();
    let mut ctx = Walk { tree, k: &k, newest: &newest, out: &mut out };
    ctx.visit(0, false, false);
    out.retain(|s| s.size > 0 && !s.keys.is_empty());
    out.sort_by(|a, b| a.cat.cmp(&b.cat).then(b.size.cmp(&a.size)));
    out
}

struct Walk<'a> {
    tree: &'a UsageTree,
    k: &'a Known,
    newest: &'a [i64],
    out: &'a mut Vec<Suggestion>,
}

impl Walk<'_> {
    fn dir(&mut self, cat: Category, id: usize, reason: impl Into<String>, admin: bool, min: u64) {
        let tree = self.tree;
        let node = &tree.nodes[id];
        if node.size < min {
            return;
        }
        self.out.push(Suggestion {
            cat,
            id: RowKey::Dir(id),
            path: node.path.clone(),
            keys: vec![RowKey::Dir(id)],
            size: node.size,
            reason: reason.into(),
            admin,
            special: None,
        });
    }

    fn file(&mut self, cat: Category, d: usize, i: usize, reason: impl Into<String>, admin: bool) {
        let tree = self.tree;
        let node = &tree.nodes[d];
        let f = &node.files[i];
        self.out.push(Suggestion {
            cat,
            id: RowKey::File(d, i),
            path: node.path.join(&*f.name),
            keys: vec![RowKey::File(d, i)],
            size: f.size,
            reason: reason.into(),
            admin,
            special: None,
        });
    }

    /// Inhalt eines Ordners (nicht den Ordner selbst), nur was seit `min_age` Tagen unverändert ist.
    fn contents(&mut self, cat: Category, id: usize, min_age: i64, reason: &str, admin: bool) {
        let tree = self.tree;
        let node = &tree.nodes[id];
        let mut keys = Vec::new();
        let mut size = 0;
        for &c in &node.children {
            let ch = &tree.nodes[c];
            if !ch.removed && self.k.age_days(self.newest[c]) >= min_age {
                keys.push(RowKey::Dir(c));
                size += ch.size;
            }
        }
        for (i, f) in node.files.iter().enumerate() {
            if !f.removed && self.k.age_days(f.mtime) >= min_age {
                keys.push(RowKey::File(id, i));
                size += f.size;
            }
        }
        let count = keys.len();
        self.out.push(Suggestion {
            cat,
            id: RowKey::Dir(id),
            path: node.path.clone(),
            keys,
            size,
            reason: format!("{reason} ({count} Einträge)"),
            admin,
            special: None,
        });
    }

    fn visit(&mut self, id: usize, system: bool, in_downloads: bool) {
        let tree = self.tree;
        let node = &tree.nodes[id];
        if node.removed {
            return;
        }
        let p = lower(&node.path);
        let name = node.name.to_lowercase();
        let admin_needed = self.k.admin_needed;

        // --- Ordner-Regeln (Treffer = nicht weiter absteigen) ---------------
        if name == "$recycle.bin" {
            if node.size > 0 {
                let drive = node.path.parent().map(Path::to_path_buf).unwrap_or_default();
                self.out.push(Suggestion {
                    cat: Category::RecycleBin,
                    id: RowKey::Dir(id),
                    path: drive.clone(),
                    keys: vec![RowKey::Dir(id)],
                    size: node.size,
                    reason: format!("Papierkorb von {} leeren", drive.display()),
                    admin: false,
                    special: Some(Special::EmptyRecycleBin),
                });
            }
            return;
        }
        if p.ends_with(r"\appdata\local\temp") || p == format!(r"{}\temp", self.k.windir) {
            let admin = under(&p, &self.k.windir) && admin_needed;
            self.contents(Category::Temp, id, 1, "Temporärer Ordner", admin);
            return;
        }
        if p == format!(r"{}\softwaredistribution\download", self.k.windir) {
            self.contents(Category::WindowsLeftovers, id, 0, "Heruntergeladene, bereits installierte Updates", admin_needed);
            return;
        }
        if node.depth == 1 && matches!(name.as_str(), "windows.old" | "$windows.~bt" | "$windows.~ws" | "$getcurrent") {
            self.dir(Category::WindowsLeftovers, id, "Reste eines Windows-Upgrades", admin_needed, 1);
            return;
        }
        if matches!(name.as_str(), "crashdumps" | "livekernelreports" | "minidump") {
            let admin = under(&p, &self.k.windir) && admin_needed;
            self.dir(Category::Dumps, id, "Ordner mit Absturzberichten", admin, MIB);
            return;
        }
        // Build-Ordner nur in eigenen Projekten vorschlagen – nie in installierten
        // Programmen (VS Code, Discord, Node.js … bringen eigene node_modules mit).
        let tooling = system
            || self.k.system_dirs.iter().any(|d| under(&p, d))
            || p.contains(r"\appdata\")
            || p.split('\\').skip(1).any(|c| c.starts_with('.'));
        if let Some(reason) = (!tooling).then(|| self.dev_dir(id, &name)).flatten() {
            self.dir(Category::DevBuild, id, reason, false, MIB);
            return;
        }
        if p.contains(r"\appdata\")
            && matches!(
                name.as_str(),
                "cache" | "cache2" | "code cache" | "gpucache" | "shadercache" | "dawncache" | "dawngraphitecache"
                    | "grshadercache" | "inetcache" | "npm-cache" | "_cacache"
            )
        {
            self.dir(Category::Cache, id, "Zwischenspeicher", false, MIB);
            return;
        }

        let system = system || self.k.system_dirs.iter().any(|d| under(&p, d));
        let comps: Vec<&str> = p.split('\\').collect();
        let in_downloads = in_downloads
            || (comps.len() >= 3 && comps[comps.len() - 1] == "downloads" && comps[comps.len() - 3] == "users");

        // --- Datei-Regeln ---------------------------------------------------
        for (i, f) in node.files.iter().enumerate() {
            if f.removed {
                continue;
            }
            let e = ext(&f.name);
            let age = self.k.age_days(f.mtime);
            let fname = f.name.to_lowercase();
            if matches!(fname.as_str(), "pagefile.sys" | "hiberfil.sys" | "swapfile.sys") {
                continue;
            }
            if matches!(e.as_str(), "dmp" | "mdmp" | "hdmp") && f.size >= MIB {
                let admin = system && admin_needed;
                self.file(Category::Dumps, id, i, "Speicherabbild nach einem Absturz", admin);
            } else if e == "log" && f.size >= MIB && age > 30 {
                let admin = system && admin_needed;
                self.file(Category::Dumps, id, i, format!("Protokoll, seit {age} Tagen unverändert"), admin);
            } else if in_downloads
                && age > 90
                && matches!(e.as_str(), "exe" | "msi" | "msix" | "appx" | "iso" | "img" | "zip" | "7z" | "rar" | "cab")
            {
                self.file(Category::OldDownloads, id, i, format!("Seit {age} Tagen unverändert"), false);
            } else if !system && f.size >= 500 * MIB && age > 365 {
                self.file(Category::LargeOld, id, i, format!("Seit {age} Tagen unverändert"), false);
            }
        }

        let children = node.children.clone();
        for c in children {
            self.visit(c, system, in_downloads);
        }
    }

    /// Build-/Abhängigkeitsordner von Entwicklungswerkzeugen.
    fn dev_dir(&self, id: usize, name: &str) -> Option<&'static str> {
        let node = &self.tree.nodes[id];
        let has_file = |n: usize, pred: &dyn Fn(&str) -> bool| self.tree.nodes[n].files.iter().any(|f| pred(&f.name.to_lowercase()));
        match name {
            "node_modules" => has_file(node.parent?, &|f| f == "package.json")
                .then_some("JavaScript-Abhängigkeiten – mit „npm install“ wiederherstellbar"),
            "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" => Some("Python-Cache – wird automatisch neu erzeugt"),
            // Cargo legt im target-Ordner immer CACHEDIR.TAG an.
            "target" if has_file(id, &|f| f == "cachedir.tag") => Some("Rust-Build-Ordner – mit „cargo build“ wiederherstellbar"),
            "library" => {
                // Unity-Projekt: Library liegt neben Assets und ProjectSettings.
                let parent = node.parent?;
                let names: Vec<String> =
                    self.tree.nodes[parent].children.iter().map(|c| self.tree.nodes[*c].name.to_lowercase()).collect();
                (names.iter().any(|n| n == "assets") && names.iter().any(|n| n == "projectsettings"))
                    .then_some("Unity-Cache – wird beim Öffnen des Projekts neu erzeugt")
            }
            "bin" | "obj" => {
                let parent = node.parent?;
                has_file(parent, &|f| f.ends_with(".csproj") || f.ends_with(".vbproj") || f.ends_with(".fsproj"))
                    .then_some(".NET-Build-Ausgabe – mit „dotnet build“ wiederherstellbar")
            }
            _ => None,
        }
    }
}

/// Ordner, in denen die Duplikatsuche nicht sucht (Programme/Spiele brauchen ihre Kopien).
fn dup_excluded_dir(name: &str) -> bool {
    // Punkt-Ordner (.vscode, .cargo, .gradle …) gehören Werkzeugen.
    name.starts_with('.')
        || matches!(
        name,
        "appdata" | ".git" | "node_modules" | "steamapps" | "steamlibrary" | "steam" | "epic games" | "riot games"
            | "xboxgames" | "gog games" | "ea games" | "ubisoft" | "battle.net" | "windowsapps" | "$recycle.bin"
            | "program files" | "program files (x86)" | "programdata" | "windows" | "windows.old"
    )
}

/// Programmdateien: Kopien davon gehören meist zu verschiedenen Programmen.
fn dup_excluded_ext(e: &str) -> bool {
    matches!(e, "dll" | "exe" | "sys" | "ocx" | "pdb" | "lib" | "node" | "so" | "jar" | "pyd" | "drv" | "mui")
}

/// Kandidaten für die Duplikatsuche: Dateien ab 1 MB mit mindestens einer gleich großen Datei.
/// Ordner aus `covered` (bereits als Vorschlag gelistet) werden übersprungen.
pub fn dup_candidates(tree: &UsageTree, covered: &HashSet<usize>) -> Vec<(u64, PathBuf, RowKey)> {
    let k = Known::new();
    let mut by_size: HashMap<u64, Vec<(PathBuf, RowKey)>> = HashMap::new();
    let mut stack = vec![0usize];
    while let Some(id) = stack.pop() {
        let node = &tree.nodes[id];
        if node.removed || (id != 0 && covered.contains(&id)) {
            continue;
        }
        let lname = node.name.to_lowercase();
        if id != 0 && (dup_excluded_dir(&lname) || k.system_dirs.iter().any(|d| lower(&node.path) == *d)) {
            continue;
        }
        // Ordner mit einer .exe = installiertes Programm/Spiel: dessen Dateien gehören zusammen.
        if id != 0
            && !matches!(lname.as_str(), "downloads" | "desktop")
            && node.files.iter().any(|f| !f.removed && ext(&f.name) == "exe")
        {
            continue;
        }
        for (i, f) in node.files.iter().enumerate() {
            if !f.removed && f.size >= MIB && !dup_excluded_ext(&ext(&f.name)) {
                by_size.entry(f.size).or_default().push((node.path.join(&*f.name), RowKey::File(id, i)));
            }
        }
        stack.extend(node.children.iter().copied());
    }
    by_size
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .flat_map(|(size, v)| v.into_iter().map(move |(p, key)| (size, p, key)))
        .collect()
}

#[derive(Clone, Debug)]
pub struct DupGroup {
    pub size: u64,
    /// Erste Datei = bleibt erhalten (älteste Änderung).
    pub files: Vec<RowKey>,
}

pub struct DupProgress {
    pub phase: AtomicUsize, // 0 = Vorprüfung, 1 = Inhalte vergleichen
    pub files_total: AtomicUsize,
    pub files_done: AtomicUsize,
    pub bytes_total: AtomicU64,
    pub bytes_done: AtomicU64,
    pub done: AtomicBool,
    pub cancel: AtomicBool,
    pub result: Mutex<Option<Vec<DupGroup>>>,
}

/// Datei-Kennung (Volume + Index), um Hardlinks nicht als Duplikat zu melden.
fn file_id(f: &std::fs::File) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(windows::Win32::Foundation::HANDLE(f.as_raw_handle()), &mut info).ok()? };
    Some((info.dwVolumeSerialNumber, ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64))
}

const PARTIAL: usize = 64 * 1024;

/// Schneller Fingerabdruck: Anfang und Ende der Datei.
fn partial_hash(path: &Path, size: u64) -> Option<((u32, u64), u128)> {
    let mut f = std::fs::File::open(path).ok()?;
    let id = file_id(&f)?;
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    let mut buf = vec![0u8; PARTIAL];
    let n = read_full(&mut f, &mut buf)?;
    h.update(&buf[..n]);
    if size > (2 * PARTIAL) as u64 {
        f.seek(SeekFrom::End(-(PARTIAL as i64))).ok()?;
        let n = read_full(&mut f, &mut buf)?;
        h.update(&buf[..n]);
    }
    Some((id, h.digest128()))
}

fn read_full(f: &mut std::fs::File, buf: &mut [u8]) -> Option<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    Some(n)
}

fn full_hash(path: &Path, prog: &DupProgress) -> Option<u128> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        if prog.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        prog.bytes_done.fetch_add(n as u64, Ordering::Relaxed);
    }
    Some(h.digest128())
}

/// Parallel über `items` laufen; Ergebnisse in Eingabereihenfolge.
fn par_map<T: Sync, R: Send>(items: &[T], threads: usize, cancel: &AtomicBool, f: impl Fn(&T) -> R + Sync) -> Vec<Option<R>> {
    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= items.len() {
                        break;
                    }
                    *results[i].lock().unwrap() = Some(f(&items[i]));
                }
            });
        }
    });
    results.into_iter().map(|m| m.into_inner().unwrap()).collect()
}

/// Sucht inhaltlich gleiche Dateien. `mtimes` bestimmt, welche Kopie bleibt (älteste).
pub fn spawn_dups(
    candidates: Vec<(u64, PathBuf, RowKey)>,
    mtimes: HashMap<RowKey, i64>,
    threads: usize,
    ctx: eframe::egui::Context,
) -> Arc<DupProgress> {
    let prog = Arc::new(DupProgress {
        phase: AtomicUsize::new(0),
        files_total: AtomicUsize::new(candidates.len()),
        files_done: AtomicUsize::new(0),
        bytes_total: AtomicU64::new(0),
        bytes_done: AtomicU64::new(0),
        done: AtomicBool::new(false),
        cancel: AtomicBool::new(false),
        result: Mutex::new(None),
    });
    let p = Arc::clone(&prog);
    std::thread::spawn(move || {
        let groups = find_dups(&candidates, &mtimes, threads, &p, &ctx);
        *p.result.lock().unwrap() = Some(groups);
        p.done.store(true, Ordering::SeqCst);
        ctx.request_repaint();
    });
    prog
}

fn find_dups(
    candidates: &[(u64, PathBuf, RowKey)],
    mtimes: &HashMap<RowKey, i64>,
    threads: usize,
    p: &DupProgress,
    ctx: &eframe::egui::Context,
) -> Vec<DupGroup> {
    // 1) Anfang+Ende hashen, Hardlinks erkennen.
    let partial = par_map(candidates, threads, &p.cancel, |(size, path, _)| {
        let r = partial_hash(path, *size);
        if p.files_done.fetch_add(1, Ordering::Relaxed) % 200 == 0 {
            ctx.request_repaint();
        }
        r
    });
    let mut groups: HashMap<(u64, u128), Vec<usize>> = HashMap::new();
    let mut seen_ids: HashSet<(u32, u64)> = HashSet::new();
    for (i, r) in partial.iter().enumerate() {
        if let Some(Some((fid, h))) = r {
            if seen_ids.insert(*fid) {
                groups.entry((candidates[i].0, *h)).or_default().push(i);
            }
        }
    }
    // 2) Komplett hashen – nur wo der Fingerabdruck übereinstimmt (kleine Dateien sind schon vollständig erfasst).
    let mut need_full: Vec<usize> = Vec::new();
    let mut result_groups: Vec<Vec<usize>> = Vec::new();
    for ((size, _), idx) in groups {
        if idx.len() < 2 {
            continue;
        }
        if size <= (2 * PARTIAL) as u64 {
            result_groups.push(idx);
        } else {
            need_full.extend(idx);
        }
    }
    p.phase.store(1, Ordering::Relaxed);
    p.bytes_total.store(need_full.iter().map(|&i| candidates[i].0).sum(), Ordering::Relaxed);
    ctx.request_repaint();
    let full = par_map(&need_full, threads.min(4), &p.cancel, |&i| {
        let r = full_hash(&candidates[i].1, p);
        ctx.request_repaint();
        r
    });
    let mut full_groups: HashMap<(u64, u128), Vec<usize>> = HashMap::new();
    for (j, r) in full.into_iter().enumerate() {
        if let Some(Some(h)) = r {
            let i = need_full[j];
            full_groups.entry((candidates[i].0, h)).or_default().push(i);
        }
    }
    result_groups.extend(full_groups.into_values().filter(|v| v.len() > 1));

    let mut out: Vec<DupGroup> = result_groups
        .into_iter()
        .map(|mut idx| {
            // Älteste Kopie zuerst (bleibt), bei Gleichstand kürzester Pfad.
            idx.sort_by_key(|&i| {
                let (_, path, key) = &candidates[i];
                (mtimes.get(key).copied().unwrap_or(i64::MAX), path.as_os_str().len())
            });
            DupGroup { size: candidates[idx[0]].0, files: idx.into_iter().map(|i| candidates[i].2).collect() }
        })
        .collect();
    out.sort_by(|a, b| (b.size * (b.files.len() as u64 - 1)).cmp(&(a.size * (a.files.len() as u64 - 1))));
    out
}

/// Papierkorb eines Laufwerks leeren (Windows zeigt eigene Rückfrage und Fortschritt).
pub fn empty_recycle_bin(drive: &Path) -> bool {
    use windows::Win32::UI::Shell::SHEmptyRecycleBinW;
    use windows::core::HSTRING;
    unsafe { SHEmptyRecycleBinW(None, &HSTRING::from(drive.as_os_str()), 0).is_ok() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::spawn_scan;
    use std::time::{Duration, SystemTime};

    fn set_old(p: &Path, days: u64) {
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400)).unwrap();
    }

    #[test]
    fn suggestions_and_duplicates() {
        // Nicht unter %TEMP% (= AppData), sonst greifen die Ausschlussregeln für Programmordner.
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("ferrox_cleanup_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mk = |rel: &str, bytes: usize, fill: u8| {
            let p = base.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, vec![fill; bytes]).unwrap();
            p
        };
        // Entwickler-Ordner
        mk(r"proj\package.json", 10, 0);
        mk(r"proj\node_modules\lib\index.js", 2 * MIB as usize, 1);
        // Programm-interne node_modules (unter AppData) dürfen nicht vorgeschlagen werden.
        mk(r"Users\x\AppData\Local\Programs\Editor\resources\app\package.json", 10, 0);
        mk(r"Users\x\AppData\Local\Programs\Editor\resources\app\node_modules\m\i.js", 2 * MIB as usize, 10);
        mk(r"rust\target\CACHEDIR.TAG", 10, 0);
        mk(r"rust\target\debug\app.exe", 2 * MIB as usize, 2);
        // Cache unter AppData
        mk(r"Users\x\AppData\Local\Browser\Cache\data_1", 2 * MIB as usize, 3);
        // Absturzabbild + altes Log
        mk(r"crash.dmp", 2 * MIB as usize, 4);
        let log = mk(r"logs\alt.log", 2 * MIB as usize, 5);
        set_old(&log, 60);
        // Alte Downloads
        let inst = mk(r"Users\x\Downloads\setup.exe", 1000, 6);
        set_old(&inst, 200);
        // Temp-Ordner: alter und frischer Eintrag
        let old_tmp = mk(r"Users\x\AppData\Local\Temp\alt.tmp", 1000, 7);
        set_old(&old_tmp, 5);
        mk(r"Users\x\AppData\Local\Temp\neu.tmp", 1000, 8);
        // Duplikate: zwei gleiche (groß, Ende unterscheidet sich nicht), eine mit anderem Ende
        let a = mk(r"fotos\a.bin", 3 * MIB as usize, 9);
        set_old(&a, 10);
        mk(r"kopie\a.bin", 3 * MIB as usize, 9);
        // Gleiche Datei in einem Programmordner (enthält eine .exe) – keine Duplikat-Meldung.
        mk(r"Spiel\spiel.exe", 10, 0);
        mk(r"Spiel\daten\a.bin", 3 * MIB as usize, 9);
        let mut other = vec![9u8; 3 * MIB as usize];
        other[3 * MIB as usize / 2] = 1; // gleicher Anfang/Ende, anderer Inhalt
        std::fs::create_dir_all(base.join("anders")).unwrap();
        std::fs::write(base.join(r"anders\a.bin"), other).unwrap();

        let p = spawn_scan(base.clone(), 4, eframe::egui::Context::default());
        while !p.done.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let tree = p.result.lock().unwrap().take().unwrap();
        let s = analyze(&tree);
        let has = |cat: Category, end: &str| s.iter().any(|x| x.cat == cat && x.path.to_string_lossy().ends_with(end));
        assert!(has(Category::DevBuild, r"proj\node_modules"), "{s:#?}");
        assert!(!has(Category::DevBuild, r"app\node_modules"), "Programm-intern: {s:#?}");
        assert!(has(Category::DevBuild, r"rust\target"));
        assert!(has(Category::Cache, "Cache"));
        assert!(has(Category::Dumps, "crash.dmp"));
        assert!(has(Category::Dumps, "alt.log"));
        assert!(has(Category::OldDownloads, "setup.exe"));
        let temp = s.iter().find(|x| x.cat == Category::Temp).expect("Temp");
        assert_eq!(temp.keys.len(), 1, "nur die alte Temp-Datei");

        let covered: HashSet<usize> =
            s.iter().filter_map(|x| if let RowKey::Dir(d) = x.id { Some(d) } else { None }).collect();
        let cands = dup_candidates(&tree, &covered);
        let mut mtimes = HashMap::new();
        for (d, n) in tree.nodes.iter().enumerate() {
            for (i, f) in n.files.iter().enumerate() {
                mtimes.insert(RowKey::File(d, i), f.mtime);
            }
        }
        let dp = spawn_dups(cands, mtimes, 4, eframe::egui::Context::default());
        while !dp.done.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let groups = dp.result.lock().unwrap().take().unwrap();
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].files.len(), 2);
        // Die ältere Datei (fotos\a.bin) bleibt.
        let RowKey::File(d, i) = groups[0].files[0] else { panic!() };
        assert!(tree.nodes[d].path.join(&*tree.nodes[d].files[i].name).ends_with(r"fotos\a.bin"));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
