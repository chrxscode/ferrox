//! Speicheranalyse (ähnlich TreeSize): Ordner/Laufwerk parallel scannen,
//! Belegung als Baum, größte Dateien und Dateitypen anzeigen, bereinigen.

use std::collections::{HashMap, HashSet};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Color32, Layout, RichText, Sense};
use egui_extras::{Column, TableBuilder};

use crate::fsutil::{extension_lower, format_size};
use crate::icons::IconCache;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const MAX_FILES_SHOWN: usize = 300;
const TOP_FILES: usize = 500;

pub struct UFile {
    pub name: Box<str>,
    pub size: u64,
    pub removed: bool,
}

pub struct UNode {
    pub name: Box<str>,
    pub path: PathBuf,
    pub parent: Option<usize>,
    pub depth: u16,
    pub children: Vec<usize>,
    pub files: Vec<UFile>,
    /// Gesamtgröße inkl. Unterordner.
    pub size: u64,
    pub file_count: u64,
    pub dir_count: u64,
    pub removed: bool,
    pub error: bool,
}

pub struct UsageTree {
    pub nodes: Vec<UNode>,
    pub errors: usize,
}

pub struct ScanProgress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub dirs: AtomicU64,
    pub current: Mutex<String>,
    pub done: AtomicBool,
    pub cancel: AtomicBool,
    pub result: Mutex<Option<UsageTree>>,
}

/// Scannt `root` parallel. Verknüpfungspunkte (Junctions/Symlinks) werden nicht
/// verfolgt, damit nichts doppelt gezählt wird und keine Schleifen entstehen.
pub fn spawn_scan(root: PathBuf, threads: usize, ctx: egui::Context) -> Arc<ScanProgress> {
    let prog = Arc::new(ScanProgress {
        files: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        dirs: AtomicU64::new(0),
        current: Mutex::new(String::new()),
        done: AtomicBool::new(false),
        cancel: AtomicBool::new(false),
        result: Mutex::new(None),
    });
    let p = Arc::clone(&prog);
    std::thread::spawn(move || {
        let root_name: Box<str> = root.to_string_lossy().into();
        let arena = Mutex::new(vec![UNode {
            name: root_name,
            path: root.clone(),
            parent: None,
            depth: 0,
            children: Vec::new(),
            files: Vec::new(),
            size: 0,
            file_count: 0,
            dir_count: 0,
            removed: false,
            error: false,
        }]);
        let (tx, rx) = crossbeam_channel::unbounded::<(usize, PathBuf, u16)>();
        let pending = AtomicUsize::new(1);
        let errors = AtomicUsize::new(0);
        tx.send((0, root, 0)).ok();
        std::thread::scope(|s| {
            for _ in 0..threads.max(1) {
                let (tx, rx) = (tx.clone(), rx.clone());
                let (arena, pending, errors, p, ctx) = (&arena, &pending, &errors, &p, ctx.clone());
                s.spawn(move || {
                    let mut last_paint = Instant::now();
                    loop {
                        if p.cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let (id, dir, depth) = match rx.recv_timeout(Duration::from_millis(20)) {
                            Ok(x) => x,
                            Err(_) => {
                                if pending.load(Ordering::SeqCst) == 0 {
                                    break;
                                }
                                continue;
                            }
                        };
                        let mut files = Vec::new();
                        let mut subdirs: Vec<(Box<str>, PathBuf)> = Vec::new();
                        let mut err = false;
                        match std::fs::read_dir(&dir) {
                            Ok(rd) => {
                                for de in rd.flatten() {
                                    let Ok(m) = de.metadata() else { continue };
                                    let name: Box<str> = de.file_name().to_string_lossy().into();
                                    if m.is_dir() {
                                        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                                            subdirs.push((name, de.path()));
                                        }
                                    } else {
                                        p.bytes.fetch_add(m.len(), Ordering::Relaxed);
                                        files.push(UFile { name, size: m.len(), removed: false });
                                    }
                                }
                            }
                            Err(_) => {
                                err = true;
                                errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        p.files.fetch_add(files.len() as u64, Ordering::Relaxed);
                        p.dirs.fetch_add(1, Ordering::Relaxed);
                        let mut new_ids = Vec::with_capacity(subdirs.len());
                        {
                            let mut a = arena.lock().unwrap();
                            a[id].files = files;
                            a[id].error = err;
                            for (name, path) in &subdirs {
                                let nid = a.len();
                                a.push(UNode {
                                    name: name.clone(),
                                    path: path.clone(),
                                    parent: Some(id),
                                    depth: depth + 1,
                                    children: Vec::new(),
                                    files: Vec::new(),
                                    size: 0,
                                    file_count: 0,
                                    dir_count: 0,
                                    removed: false,
                                    error: false,
                                });
                                a[id].children.push(nid);
                                new_ids.push(nid);
                            }
                        }
                        pending.fetch_add(new_ids.len(), Ordering::SeqCst);
                        for (nid, (_, path)) in new_ids.into_iter().zip(subdirs) {
                            let _ = tx.send((nid, path, depth + 1));
                        }
                        pending.fetch_sub(1, Ordering::SeqCst);
                        if last_paint.elapsed() > Duration::from_millis(150) {
                            *p.current.lock().unwrap() = dir.to_string_lossy().into_owned();
                            ctx.request_repaint();
                            last_paint = Instant::now();
                        }
                    }
                });
            }
        });
        let mut nodes = arena.into_inner().unwrap();
        finalize(&mut nodes);
        *p.result.lock().unwrap() = Some(UsageTree { nodes, errors: errors.into_inner() });
        p.done.store(true, Ordering::SeqCst);
        ctx.request_repaint();
    });
    prog
}

/// Summen von unten nach oben bilden und nach Größe sortieren.
/// Kinder haben immer eine größere ID als ihr Elternknoten.
fn finalize(nodes: &mut [UNode]) {
    for n in nodes.iter_mut() {
        n.size = n.files.iter().map(|f| f.size).sum();
        n.file_count = n.files.len() as u64;
        n.dir_count = 0;
    }
    for id in (1..nodes.len()).rev() {
        let (size, files, dirs) = (nodes[id].size, nodes[id].file_count, nodes[id].dir_count);
        if let Some(p) = nodes[id].parent {
            nodes[p].size += size;
            nodes[p].file_count += files;
            nodes[p].dir_count += dirs + 1;
        }
    }
    let sizes: Vec<u64> = nodes.iter().map(|n| n.size).collect();
    for n in nodes.iter_mut() {
        n.children.sort_by(|a, b| sizes[*b].cmp(&sizes[*a]));
        n.files.sort_by(|a, b| b.size.cmp(&a.size));
    }
}

impl UsageTree {
    fn path_of_file(&self, dir: usize, idx: usize) -> PathBuf {
        self.nodes[dir].path.join(&*self.nodes[dir].files[idx].name)
    }

    /// Entfernt einen Ordner aus dem Baum und zieht seine Größe von den Eltern ab.
    fn remove_dir(&mut self, id: usize) {
        if self.nodes[id].removed {
            return;
        }
        let (size, files, dirs) = (self.nodes[id].size, self.nodes[id].file_count, self.nodes[id].dir_count + 1);
        let mut stack = vec![id];
        while let Some(n) = stack.pop() {
            self.nodes[n].removed = true;
            stack.extend(self.nodes[n].children.iter().copied());
        }
        let mut cur = self.nodes[id].parent;
        if let Some(p) = cur {
            self.nodes[p].children.retain(|c| *c != id);
        }
        while let Some(p) = cur {
            let n = &mut self.nodes[p];
            n.size = n.size.saturating_sub(size);
            n.file_count = n.file_count.saturating_sub(files);
            n.dir_count = n.dir_count.saturating_sub(dirs);
            cur = n.parent;
        }
    }

    fn remove_file(&mut self, dir: usize, idx: usize) {
        let f = &mut self.nodes[dir].files[idx];
        if f.removed {
            return;
        }
        f.removed = true;
        let size = f.size;
        let mut cur = Some(dir);
        while let Some(p) = cur {
            let n = &mut self.nodes[p];
            n.size = n.size.saturating_sub(size);
            n.file_count = n.file_count.saturating_sub(1);
            cur = n.parent;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum RowKey {
    Dir(usize),
    File(usize, usize),
}

#[derive(Clone, Copy)]
enum Row {
    Dir(usize),
    File(usize, usize),
    More(usize, usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UsageTabKind {
    Tree,
    TopFiles,
    Types,
}

pub enum UsageAction {
    Delete(Vec<PathBuf>, bool),
    OpenFolder(PathBuf),
    OpenFile(PathBuf),
    CopyPath(String),
    Properties(PathBuf),
    Close,
}

pub struct UsageView {
    pub root: PathBuf,
    scan: Arc<ScanProgress>,
    tree: Option<UsageTree>,
    expanded: HashSet<usize>,
    rows: Vec<Row>,
    rows_dirty: bool,
    selected: HashSet<RowKey>,
    tab: UsageTabKind,
    top_files: Vec<(usize, usize)>,
    types: Vec<(String, u64, u64)>,
    started: Instant,
    elapsed: Duration,
    /// Zum Löschen geschickte Einträge – werden nach dem Löschen aus dem Baum entfernt.
    pending_delete: Vec<RowKey>,
    threads: usize,
}

impl UsageView {
    pub fn new(root: PathBuf, threads: usize, ctx: &egui::Context) -> Self {
        UsageView {
            scan: spawn_scan(root.clone(), threads, ctx.clone()),
            root,
            tree: None,
            expanded: HashSet::from([0]),
            rows: Vec::new(),
            rows_dirty: true,
            selected: HashSet::new(),
            tab: UsageTabKind::Tree,
            top_files: Vec::new(),
            types: Vec::new(),
            started: Instant::now(),
            elapsed: Duration::ZERO,
            pending_delete: Vec::new(),
            threads,
        }
    }

    pub fn cancel(&self) {
        self.scan.cancel.store(true, Ordering::Relaxed);
    }

    /// Nach einem Lösch-Auftrag: nicht mehr vorhandene Einträge aus dem Baum nehmen.
    pub fn apply_deletions(&mut self) {
        let Some(tree) = &mut self.tree else { return };
        let keys = std::mem::take(&mut self.pending_delete);
        for k in keys {
            match k {
                RowKey::Dir(id) => {
                    if !tree.nodes[id].path.exists() {
                        tree.remove_dir(id);
                    }
                }
                RowKey::File(d, i) => {
                    if !tree.path_of_file(d, i).exists() {
                        tree.remove_file(d, i);
                    }
                }
            }
            self.selected.remove(&k);
        }
        self.rows_dirty = true;
        self.recompute_stats();
    }

    pub fn has_pending_delete(&self) -> bool {
        !self.pending_delete.is_empty()
    }

    fn recompute_stats(&mut self) {
        let Some(tree) = &self.tree else { return };
        let mut all: Vec<(u64, usize, usize)> = Vec::new();
        let mut types: HashMap<String, (u64, u64)> = HashMap::new();
        for (d, n) in tree.nodes.iter().enumerate() {
            if n.removed {
                continue;
            }
            for (i, f) in n.files.iter().enumerate() {
                if f.removed {
                    continue;
                }
                all.push((f.size, d, i));
                let e = types.entry(extension_lower(&f.name)).or_default();
                e.0 += f.size;
                e.1 += 1;
            }
        }
        let k = TOP_FILES.min(all.len());
        if k > 0 {
            all.select_nth_unstable_by(k - 1, |a, b| b.0.cmp(&a.0));
            all.truncate(k);
            all.sort_by(|a, b| b.0.cmp(&a.0));
        }
        self.top_files = all.into_iter().map(|(_, d, i)| (d, i)).collect();
        let mut t: Vec<(String, u64, u64)> = types.into_iter().map(|(k, (s, c))| (k, s, c)).collect();
        t.sort_by(|a, b| b.1.cmp(&a.1));
        self.types = t;
    }

    fn rebuild_rows(&mut self) {
        let Some(tree) = &self.tree else { return };
        let mut rows = Vec::new();
        collect_rows(tree, &self.expanded, 0, &mut rows);
        self.rows = rows;
        self.rows_dirty = false;
    }

    fn label_for(&self, key: RowKey) -> Option<PathBuf> {
        let tree = self.tree.as_ref()?;
        Some(match key {
            RowKey::Dir(id) => tree.nodes[id].path.clone(),
            RowKey::File(d, i) => tree.path_of_file(d, i),
        })
    }

    fn selected_paths(&self) -> Vec<(RowKey, PathBuf)> {
        self.selected.iter().filter_map(|k| self.label_for(*k).map(|p| (*k, p))).collect()
    }

    /// Hauptoberfläche. Liefert Aktionen, die die App ausführen soll.
    pub fn ui(&mut self, ui: &mut egui::Ui, icons: &mut IconCache, pane: usize, active: bool) -> Vec<UsageAction> {
        let mut actions = Vec::new();
        let dark = ui.visuals().dark_mode;
        let accent = if dark { crate::theme::ACCENT } else { crate::theme::ACCENT_LIGHT };

        // Scan abgeschlossen? Ergebnis übernehmen.
        if self.tree.is_none() && self.scan.done.load(Ordering::SeqCst) {
            self.tree = self.scan.result.lock().unwrap().take();
            self.elapsed = self.started.elapsed();
            self.rows_dirty = true;
            self.recompute_stats();
        }

        // Kopfzeile
        ui.horizontal(|ui| {
            ui.label(RichText::new("📊 Speicheranalyse").strong().color(accent));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("🗙 Schließen").on_hover_text("Zurück zur Dateiansicht").clicked() {
                    self.cancel();
                    actions.push(UsageAction::Close);
                }
                if self.tree.is_some() && ui.button("⟳ Neu scannen").clicked() {
                    let ctx = ui.ctx().clone();
                    *self = UsageView::new(self.root.clone(), self.threads, &ctx);
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let root = self.root.to_string_lossy();
                    ui.add(egui::Label::new(RichText::new(&*root).strong()).truncate()).on_hover_text(&*root);
                });
            });
        });

        let Some(_) = &self.tree else {
            // Fortschritt während des Scans
            let files = self.scan.files.load(Ordering::Relaxed);
            let bytes = self.scan.bytes.load(Ordering::Relaxed);
            let dirs = self.scan.dirs.load(Ordering::Relaxed);
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                ui.spinner();
                ui.add_space(8.0);
                ui.heading(format!("{} in {} Dateien", format_size(bytes), files));
                ui.label(format!("{dirs} Ordner gelesen – {:.1} s", self.started.elapsed().as_secs_f32()));
                let cur = self.scan.current.lock().unwrap().clone();
                ui.add(egui::Label::new(RichText::new(cur).small().weak()).truncate());
                ui.add_space(8.0);
                if ui.button("Abbrechen").clicked() {
                    self.cancel();
                    actions.push(UsageAction::Close);
                }
            });
            ui.ctx().request_repaint_after(Duration::from_millis(150));
            return actions;
        };

        if self.rows_dirty {
            self.rebuild_rows();
        }
        let tree = self.tree.as_ref().unwrap();
        let root = &tree.nodes[0];

        // Zusammenfassung + Ansichtswahl + Aktionen (umbrechend, damit schmale Spalten nicht überlaufen)
        ui.horizontal_wrapped(|ui| {
            ui.label(format!(
                "{} · {} Dateien · {} Ordner · gescannt in {:.1} s",
                format_size(root.size),
                root.file_count,
                root.dir_count,
                self.elapsed.as_secs_f32()
            ));
            if tree.errors > 0 {
                ui.label(RichText::new(format!("⚠ {} Ordner ohne Zugriff", tree.errors)).color(Color32::from_rgb(0xE0, 0xA0, 0x30)))
                    .on_hover_text("Für diese Ordner fehlen Rechte. Als Administrator starten, um sie mitzuzählen.");
            }
            if let Some((free, total)) = crate::fsutil::disk_space(&self.root) {
                ui.separator();
                ui.label(format!("Laufwerk: {} frei von {}", format_size(free), format_size(total)));
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.tab, UsageTabKind::Tree, "🗀 Ordnerbaum");
            ui.selectable_value(&mut self.tab, UsageTabKind::TopFiles, format!("🗋 Größte Dateien ({})", self.top_files.len()));
            ui.selectable_value(&mut self.tab, UsageTabKind::Types, "📈 Dateitypen");
        });
        // Eigene, immer vorhandene Zeile für die Auswahl – so springt die Liste beim Auswählen nicht.
        ui.horizontal_wrapped(|ui| {
            let sel = self.selected_paths();
            let sel_size: u64 = {
                let tree = self.tree.as_ref().unwrap();
                sel.iter()
                    .map(|(k, _)| match k {
                        RowKey::Dir(id) => tree.nodes[*id].size,
                        RowKey::File(d, i) => tree.nodes[*d].files[*i].size,
                    })
                    .sum()
            };
            let any = !sel.is_empty() && !sel.iter().any(|(k, _)| *k == RowKey::Dir(0));
            let info = if sel.is_empty() {
                "Nichts ausgewählt".to_string()
            } else {
                format!("{} ausgewählt ({})", sel.len(), format_size(sel_size))
            };
            let (del_key, shift) = if active && any {
                ui.input(|i| (i.key_pressed(egui::Key::Delete), i.modifiers.shift))
            } else {
                (false, false)
            };
            if del_key && shift {
                self.request_delete(true, None, &mut actions);
            } else if ui.add_enabled(any, egui::Button::new("🗑 In Papierkorb")).on_hover_text("Entf").clicked() || del_key {
                self.request_delete(false, None, &mut actions);
            }
            if ui
                .add_enabled(any, egui::Button::new("Endgültig löschen"))
                .on_hover_text("Ohne Papierkorb – gibt den Platz sofort frei (Umschalt+Entf)")
                .clicked()
            {
                self.request_delete(true, None, &mut actions);
            }
            if ui.add_enabled(!sel.is_empty(), egui::Button::new("Auswahl aufheben")).clicked() {
                self.selected.clear();
            }
            ui.separator();
            ui.add(egui::Label::new(RichText::new(info).weak()).truncate());
        });
        ui.add_space(2.0);

        match self.tab {
            UsageTabKind::Tree => self.tree_ui(ui, icons, pane, &mut actions),
            UsageTabKind::TopFiles => self.top_ui(ui, icons, pane, &mut actions),
            UsageTabKind::Types => self.types_ui(ui, icons, pane),
        }
        actions
    }

    /// Löschen anfordern: die Auswahl – oder nur `row`, falls diese Zeile nicht ausgewählt ist.
    /// Die Wurzel des Scans wird nie mitgelöscht.
    fn request_delete(&mut self, permanent: bool, row: Option<RowKey>, actions: &mut Vec<UsageAction>) {
        let keys: Vec<RowKey> = match row {
            Some(k) if !self.selected.contains(&k) => vec![k],
            _ => self.selected.iter().copied().collect(),
        };
        let keys: Vec<RowKey> = keys.into_iter().filter(|k| *k != RowKey::Dir(0)).collect();
        let paths: Vec<PathBuf> = keys.iter().filter_map(|k| self.label_for(*k)).collect();
        if paths.is_empty() {
            return;
        }
        self.pending_delete = keys;
        actions.push(UsageAction::Delete(paths, permanent));
    }

    /// Rechtsklick-Menü einer Zeile. `del` erhält (endgültig?) wenn Löschen gewählt wurde.
    fn row_menu(
        ui: &mut egui::Ui,
        path: &Path,
        is_dir: bool,
        actions: &mut Vec<UsageAction>,
        can_delete: bool,
        sel_count: usize,
        del: &mut Option<bool>,
    ) {
        if is_dir {
            if ui.button("Ordner öffnen").clicked() {
                actions.push(UsageAction::OpenFolder(path.to_path_buf()));
                ui.close();
            }
        } else {
            if ui.button("Öffnen").clicked() {
                actions.push(UsageAction::OpenFile(path.to_path_buf()));
                ui.close();
            }
            if let Some(p) = path.parent() {
                if ui.button("Enthaltenden Ordner öffnen").clicked() {
                    actions.push(UsageAction::OpenFolder(p.to_path_buf()));
                    ui.close();
                }
            }
        }
        if ui.button("Pfad kopieren").clicked() {
            actions.push(UsageAction::CopyPath(path.to_string_lossy().into_owned()));
            ui.close();
        }
        if can_delete {
            ui.separator();
            let what = if sel_count > 1 { format!(" ({sel_count} Elemente)") } else { String::new() };
            if ui.button(format!("🗑 In Papierkorb{what}\tEntf")).clicked() {
                *del = Some(false);
                ui.close();
            }
            if ui
                .button(RichText::new(format!("Endgültig löschen{what}\tUmschalt+Entf")).color(Color32::from_rgb(0xE0, 0x5A, 0x5A)))
                .clicked()
            {
                *del = Some(true);
                ui.close();
            }
        }
        ui.separator();
        if ui.button("Eigenschaften").clicked() {
            actions.push(UsageAction::Properties(path.to_path_buf()));
            ui.close();
        }
    }

    fn click_select(&mut self, key: RowKey, mods: egui::Modifiers) {
        if mods.command {
            if !self.selected.remove(&key) {
                self.selected.insert(key);
            }
        } else {
            self.selected.clear();
            self.selected.insert(key);
        }
    }

    fn tree_ui(&mut self, ui: &mut egui::Ui, icons: &mut IconCache, pane: usize, actions: &mut Vec<UsageAction>) {
        let ctx = ui.ctx().clone();
        let dark = ui.visuals().dark_mode;
        let accent = if dark { crate::theme::ACCENT } else { crate::theme::ACCENT_LIGHT };
        let tree = self.tree.as_ref().unwrap();
        let mut toggle: Option<usize> = None;
        let mut click: Option<(RowKey, egui::Modifiers)> = None;
        let mut open: Option<UsageAction> = None;
        let mut menu_delete: Option<(bool, RowKey)> = None;
        let sel_count = self.selected.len();
        let folder = icons.folder(&ctx);
        TableBuilder::new(ui)
            .id_salt(("usage_tree", pane))
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .auto_shrink(false)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().at_least(220.0).clip(true))
            .column(Column::initial(95.0))
            .column(Column::initial(150.0))
            .column(Column::initial(80.0))
            .column(Column::initial(70.0))
            .header(24.0, |mut h| {
                h.col(|ui| {
                    ui.strong("Name");
                });
                h.col(|ui| {
                    ui.strong("Größe");
                });
                h.col(|ui| {
                    ui.strong("Anteil");
                });
                h.col(|ui| {
                    ui.strong("Dateien");
                });
                h.col(|ui| {
                    ui.strong("Ordner");
                });
            })
            .body(|body| {
                body.rows(24.0, self.rows.len(), |mut row| {
                    let r = self.rows[row.index()];
                    let (key, depth, name, size, files, dirs, parent_size, is_dir, has_children, err) = match r {
                        Row::Dir(id) => {
                            let n = &tree.nodes[id];
                            let ps = n.parent.map(|p| tree.nodes[p].size).unwrap_or(n.size);
                            let has = !n.children.is_empty() || n.files.iter().any(|f| !f.removed);
                            (Some(RowKey::Dir(id)), n.depth, n.name.to_string(), n.size, n.file_count, n.dir_count, ps, true, has, n.error)
                        }
                        Row::File(d, i) => {
                            let n = &tree.nodes[d];
                            let f = &n.files[i];
                            (Some(RowKey::File(d, i)), n.depth + 1, f.name.to_string(), f.size, 0, 0, n.size, false, false, false)
                        }
                        Row::More(d, more) => {
                            let n = &tree.nodes[d];
                            (None, n.depth + 1, format!("… {more} weitere, kleinere Dateien"), 0, 0, 0, n.size, false, false, false)
                        }
                    };
                    if let Some(k) = key {
                        row.set_selected(self.selected.contains(&k));
                    }
                    row.col(|ui| {
                        ui.add_space(depth as f32 * 16.0);
                        if is_dir {
                            let id = if let Row::Dir(id) = r { id } else { 0 };
                            let open_state = self.expanded.contains(&id);
                            let arrow = if !has_children { " " } else if open_state { "⏷" } else { "⏵" };
                            if ui.add(egui::Button::new(arrow).frame_when_inactive(false).small()).clicked() && has_children {
                                toggle = Some(id);
                            }
                            if let Some(t) = &folder {
                                ui.add(egui::Image::new(egui::load::SizedTexture::new(t.id(), egui::vec2(18.0, 18.0))));
                            }
                        } else if key.is_some() {
                            ui.add_space(18.0);
                            if let Some(t) = icons.by_ext(&ctx, &name) {
                                ui.add(egui::Image::new(egui::load::SizedTexture::new(t.id(), egui::vec2(18.0, 18.0))));
                            }
                        } else {
                            ui.add_space(18.0);
                        }
                        let mut t = RichText::new(&name);
                        if key.is_none() {
                            t = t.weak().italics();
                        }
                        if err {
                            t = t.color(Color32::from_rgb(0xE0, 0xA0, 0x30));
                        }
                        ui.add(egui::Label::new(t).selectable(false).truncate());
                    });
                    row.col(|ui| {
                        if key.is_some() {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add(egui::Label::new(RichText::new(format_size(size)).strong()).selectable(false));
                            });
                        }
                    });
                    row.col(|ui| {
                        if key.is_some() {
                            let frac = if parent_size > 0 { size as f32 / parent_size as f32 } else { 0.0 };
                            let fill = if frac > 0.5 { Color32::from_rgb(0xD9, 0x48, 0x48) } else if frac > 0.2 { accent } else { accent.gamma_multiply(0.6) };
                            ui.add(egui::ProgressBar::new(frac).desired_width(90.0).desired_height(10.0).fill(fill));
                            ui.label(RichText::new(format!("{:.1} %", frac * 100.0)).small());
                        }
                    });
                    row.col(|ui| {
                        if is_dir {
                            ui.label(RichText::new(files.to_string()).weak());
                        }
                    });
                    row.col(|ui| {
                        if is_dir {
                            ui.label(RichText::new(dirs.to_string()).weak());
                        }
                    });
                    let resp = row.response();
                    if let Some(k) = key {
                        if resp.clicked() || resp.secondary_clicked() {
                            let mods = click_modifiers(&resp.ctx);
                            if !(resp.secondary_clicked() && self.selected.contains(&k)) {
                                click = Some((k, if resp.secondary_clicked() { egui::Modifiers::NONE } else { mods }));
                            }
                        }
                        if resp.double_clicked() {
                            match r {
                                Row::Dir(id) => toggle = Some(id),
                                Row::File(d, i) => open = Some(UsageAction::OpenFile(tree.path_of_file(d, i))),
                                _ => {}
                            }
                        }
                        let path = match k {
                            RowKey::Dir(id) => tree.nodes[id].path.clone(),
                            RowKey::File(d, i) => tree.path_of_file(d, i),
                        };
                        let n = if self.selected.contains(&k) { sel_count } else { 1 };
                        resp.context_menu(|ui| {
                            ui.set_min_width(220.0);
                            let mut del = None;
                            Self::row_menu(ui, &path, is_dir, actions, k != RowKey::Dir(0), n, &mut del);
                            if let Some(p) = del {
                                menu_delete = Some((p, k));
                            }
                        });
                    }
                });
            });
        if let Some(a) = open {
            actions.push(a);
        }
        if let Some((permanent, k)) = menu_delete {
            self.request_delete(permanent, Some(k), actions);
        }
        if let Some((k, m)) = click {
            self.click_select(k, m);
        }
        if let Some(id) = toggle {
            if !self.expanded.remove(&id) {
                self.expanded.insert(id);
                // Einzelnes Kind direkt mit aufklappen (wie TreeSize).
                if let Some(t) = &self.tree {
                    let kids: Vec<usize> = t.nodes[id].children.iter().copied().filter(|c| !t.nodes[*c].removed).collect();
                    if kids.len() == 1 && t.nodes[id].files.iter().all(|f| f.removed) {
                        self.expanded.insert(kids[0]);
                    }
                }
            }
            self.rows_dirty = true;
        }
    }

    fn top_ui(&mut self, ui: &mut egui::Ui, icons: &mut IconCache, pane: usize, actions: &mut Vec<UsageAction>) {
        let ctx = ui.ctx().clone();
        let tree = self.tree.as_ref().unwrap();
        let total = tree.nodes[0].size.max(1);
        let mut click: Option<(RowKey, egui::Modifiers)> = None;
        let mut menu_delete: Option<(bool, RowKey)> = None;
        let sel_count = self.selected.len();
        TableBuilder::new(ui)
            .id_salt(("usage_top", pane))
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .auto_shrink(false)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::initial(260.0).at_least(120.0).clip(true))
            .column(Column::initial(95.0))
            .column(Column::initial(70.0))
            .column(Column::remainder().at_least(120.0).clip(true))
            .header(24.0, |mut h| {
                for t in ["Datei", "Größe", "Anteil", "Ordner"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(24.0, self.top_files.len(), |mut row| {
                    let (d, i) = self.top_files[row.index()];
                    let f = &tree.nodes[d].files[i];
                    let key = RowKey::File(d, i);
                    row.set_selected(self.selected.contains(&key));
                    row.col(|ui| {
                        if let Some(t) = icons.by_ext(&ctx, &f.name) {
                            ui.add(egui::Image::new(egui::load::SizedTexture::new(t.id(), egui::vec2(18.0, 18.0))));
                        }
                        ui.add(egui::Label::new(&*f.name).selectable(false).truncate());
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(format_size(f.size)).strong()).selectable(false));
                        });
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(format!("{:.2} %", f.size as f64 * 100.0 / total as f64)).weak());
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(RichText::new(tree.nodes[d].path.to_string_lossy()).weak()).selectable(false).truncate());
                    });
                    let resp = row.response();
                    if resp.clicked() {
                        click = Some((key, click_modifiers(&resp.ctx)));
                    }
                    if resp.secondary_clicked() && !self.selected.contains(&key) {
                        click = Some((key, egui::Modifiers::NONE));
                    }
                    let path = tree.path_of_file(d, i);
                    if resp.double_clicked() {
                        actions.push(UsageAction::OpenFile(path.clone()));
                    }
                    let n = if self.selected.contains(&key) { sel_count } else { 1 };
                    resp.context_menu(|ui| {
                        ui.set_min_width(220.0);
                        let mut del = None;
                        Self::row_menu(ui, &path, false, actions, true, n, &mut del);
                        if let Some(p) = del {
                            menu_delete = Some((p, key));
                        }
                    });
                });
            });
        if let Some((permanent, k)) = menu_delete {
            self.request_delete(permanent, Some(k), actions);
        }
        if let Some((k, m)) = click {
            self.click_select(k, m);
        }
    }

    fn types_ui(&mut self, ui: &mut egui::Ui, icons: &mut IconCache, pane: usize) {
        let ctx = ui.ctx().clone();
        let dark = ui.visuals().dark_mode;
        let accent = if dark { crate::theme::ACCENT } else { crate::theme::ACCENT_LIGHT };
        let total = self.tree.as_ref().map(|t| t.nodes[0].size).unwrap_or(0).max(1);
        TableBuilder::new(ui)
            .id_salt(("usage_types", pane))
            .striped(true)
            .resizable(true)
            .auto_shrink(false)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::initial(200.0).clip(true))
            .column(Column::initial(95.0))
            .column(Column::initial(90.0))
            .column(Column::remainder().at_least(150.0))
            .header(24.0, |mut h| {
                for t in ["Dateityp", "Größe", "Anzahl", "Anteil"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(24.0, self.types.len(), |mut row| {
                    let (ext, size, count) = &self.types[row.index()];
                    row.col(|ui| {
                        let fake = if ext.is_empty() { "datei".to_string() } else { format!("x.{ext}") };
                        if let Some(t) = icons.by_ext(&ctx, &fake) {
                            ui.add(egui::Image::new(egui::load::SizedTexture::new(t.id(), egui::vec2(18.0, 18.0))));
                        }
                        ui.label(if ext.is_empty() { "(ohne Endung)".to_string() } else { format!(".{ext}") });
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.strong(format_size(*size));
                        });
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(count.to_string()).weak());
                    });
                    row.col(|ui| {
                        let frac = *size as f32 / total as f32;
                        ui.add(egui::ProgressBar::new(frac).desired_width(160.0).desired_height(10.0).fill(accent));
                        ui.label(RichText::new(format!("{:.1} %", frac * 100.0)).small());
                    });
                });
            });
    }
}

impl Drop for UsageView {
    fn drop(&mut self) {
        // Laufenden Scan beenden, wenn die Ansicht geschlossen wird.
        self.scan.cancel.store(true, Ordering::Relaxed);
    }
}

/// Modifikatortasten zum Zeitpunkt des letzten Klicks (nicht erst am Bildende –
/// sonst geht ein schnell losgelassenes Strg/Umschalt verloren).
pub fn click_modifiers(ctx: &egui::Context) -> egui::Modifiers {
    ctx.input(|i| {
        i.events
            .iter()
            .rev()
            .find_map(|e| match e {
                egui::Event::PointerButton { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or(i.modifiers)
    })
}

fn collect_rows(tree: &UsageTree, expanded: &HashSet<usize>, id: usize, out: &mut Vec<Row>) {
    let n = &tree.nodes[id];
    if n.removed {
        return;
    }
    out.push(Row::Dir(id));
    if !expanded.contains(&id) {
        return;
    }
    for &c in &n.children {
        collect_rows(tree, expanded, c, out);
    }
    let mut shown = 0;
    let mut more = 0;
    for (i, f) in n.files.iter().enumerate() {
        if f.removed {
            continue;
        }
        if shown < MAX_FILES_SHOWN {
            out.push(Row::File(id, i));
            shown += 1;
        } else {
            more += 1;
        }
    }
    if more > 0 {
        out.push(Row::More(id, more));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_and_remove() {
        let base = std::env::temp_dir().join(format!("ferrox_usage_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("gross").join("tief")).unwrap();
        std::fs::create_dir_all(base.join("klein")).unwrap();
        std::fs::write(base.join("gross").join("tief").join("a.bin"), vec![0u8; 5000]).unwrap();
        std::fs::write(base.join("gross").join("b.bin"), vec![0u8; 3000]).unwrap();
        std::fs::write(base.join("klein").join("c.txt"), vec![0u8; 100]).unwrap();
        std::fs::write(base.join("d.txt"), vec![0u8; 10]).unwrap();

        let p = spawn_scan(base.clone(), 4, egui::Context::default());
        while !p.done.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut t = p.result.lock().unwrap().take().unwrap();
        assert_eq!(t.nodes[0].size, 8110);
        assert_eq!(t.nodes[0].file_count, 4);
        assert_eq!(t.nodes[0].dir_count, 3);
        // größter Unterordner zuerst
        let first = t.nodes[0].children[0];
        assert_eq!(&*t.nodes[first].name, "gross");
        assert_eq!(t.nodes[first].size, 8000);

        // Ordner "gross" entfernen → Wurzel schrumpft
        t.remove_dir(first);
        assert_eq!(t.nodes[0].size, 110);
        assert_eq!(t.nodes[0].file_count, 2);
        assert_eq!(t.nodes[0].dir_count, 1);
        // Datei d.txt entfernen
        let di = t.nodes[0].files.iter().position(|f| &*f.name == "d.txt").unwrap();
        t.remove_file(0, di);
        assert_eq!(t.nodes[0].size, 100);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
