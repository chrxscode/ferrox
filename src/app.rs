use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui::{self, Align, Color32, Key, Layout, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use notify::Watcher;

use crate::archive::{self, ZipIndex};
use crate::clipboard;
use crate::copy::{self, ConflictPolicy, CopyParams, Job, JobKind, Phase};
use crate::fsutil::{self, Entry, format_size, natural_cmp};
use crate::search::{self, SearchHandle, SearchMsg};
use crate::settings::{self, Settings, SortKey, ThemeMode};
use crate::theme;

// ---------------------------------------------------------------------------
// Datenmodell
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Debug)]
pub enum Location {
    Drives,
    Dir(PathBuf),
    Zip { archive: PathBuf, inner: String },
}

impl Location {
    fn title(&self) -> String {
        match self {
            Location::Drives => "Dieser PC".into(),
            Location::Dir(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string_lossy().into_owned()),
            Location::Zip { archive, inner } => {
                if inner.is_empty() {
                    archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
                } else {
                    inner.rsplit('/').next().unwrap_or(inner).to_string()
                }
            }
        }
    }

    fn display(&self) -> String {
        match self {
            Location::Drives => "Dieser PC".into(),
            Location::Dir(p) => p.to_string_lossy().into_owned(),
            Location::Zip { archive, inner } => {
                if inner.is_empty() {
                    archive.to_string_lossy().into_owned()
                } else {
                    format!("{}\\{}", archive.to_string_lossy(), inner.replace('/', "\\"))
                }
            }
        }
    }

    fn parent(&self) -> Option<Location> {
        match self {
            Location::Drives => None,
            Location::Dir(p) if fsutil::unc_server(p).is_some() => Some(Location::Drives),
            Location::Dir(p) if fsutil::unc_share_root(p).is_some() => {
                let server = fsutil::unc_share_root(p).unwrap_or_default();
                Some(Location::Dir(PathBuf::from(format!(r"\\{server}"))))
            }
            Location::Dir(p) => match p.parent() {
                Some(par) if !par.as_os_str().is_empty() => Some(Location::Dir(par.to_path_buf())),
                _ => Some(Location::Drives),
            },
            Location::Zip { archive, inner } => {
                if inner.is_empty() {
                    archive.parent().map(|p| Location::Dir(p.to_path_buf()))
                } else {
                    let up = inner.rsplit_once('/').map(|(a, _)| a.to_string()).unwrap_or_default();
                    Some(Location::Zip { archive: archive.clone(), inner: up })
                }
            }
        }
    }

    fn fs_dir(&self) -> Option<&Path> {
        match self {
            Location::Dir(p) => Some(p),
            _ => None,
        }
    }

    /// Wandelt eine Benutzereingabe (Adresszeile) in einen Ort um.
    fn parse(input: &str) -> Option<Location> {
        let s = input.trim().trim_matches('"');
        if s.is_empty() || s.eq_ignore_ascii_case("Dieser PC") {
            return Some(Location::Drives);
        }
        let expanded = expand_env(s);
        let mut p = PathBuf::from(&expanded);
        if expanded.len() == 2 && expanded.ends_with(':') {
            p = PathBuf::from(format!("{expanded}\\"));
        }
        // \\server allein: Freigaben des Servers auflisten.
        if let Some(server) = fsutil::unc_server(&p) {
            return Some(Location::Dir(PathBuf::from(format!(r"\\{server}"))));
        }
        if p.is_dir() {
            return Some(Location::Dir(p));
        }
        // Pfad innerhalb eines ZIP-Archivs?
        let mut cur = p.clone();
        while let Some(parent) = cur.parent() {
            if cur.is_file() && fsutil::is_zip(&cur.to_string_lossy()) {
                let inner = p.strip_prefix(&cur).ok()?.to_string_lossy().replace('\\', "/");
                return Some(Location::Zip { archive: cur, inner });
            }
            cur = parent.to_path_buf();
        }
        None
    }
}

fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            out.push_str(&std::env::var(var).unwrap_or_else(|_| format!("%{var}%")));
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

struct SearchState {
    query: String,
    rx: Receiver<SearchMsg>,
    handle: SearchHandle,
    done: bool,
    started: Instant,
}

struct Tab {
    id: u64,
    loc: Location,
    back: Vec<Location>,
    fwd: Vec<Location>,
    entries: Vec<Entry>,
    selected: Vec<bool>,
    view: Vec<usize>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    sort: SortKey,
    asc: bool,
    filter: String,
    loading: bool,
    generation: u64,
    error: Option<String>,
    address_edit: Option<String>,
    rename: Option<(usize, String, bool)>,
    search: Option<SearchState>,
    scroll_to_cursor: bool,
    keep_selection: Option<(HashSet<String>, Option<String>)>,
    dirty_at: Option<Instant>,
    load_started: Instant,
    last_load: Duration,
}

impl Tab {
    fn new(id: u64, loc: Location) -> Self {
        Tab {
            id,
            loc,
            back: Vec::new(),
            fwd: Vec::new(),
            entries: Vec::new(),
            selected: Vec::new(),
            view: Vec::new(),
            cursor: None,
            anchor: None,
            sort: SortKey::Name,
            asc: true,
            filter: String::new(),
            loading: false,
            generation: 0,
            error: None,
            address_edit: None,
            rename: None,
            search: None,
            scroll_to_cursor: false,
            keep_selection: None,
            dirty_at: None,
            load_started: Instant::now(),
            last_load: Duration::ZERO,
        }
    }

    fn selected_entries(&self) -> Vec<&Entry> {
        let mut v: Vec<&Entry> = self
            .view
            .iter()
            .filter(|&&i| self.selected.get(i).copied().unwrap_or(false))
            .map(|&i| &self.entries[i])
            .collect();
        if v.is_empty() {
            if let Some(c) = self.cursor.and_then(|c| self.view.get(c)) {
                v.push(&self.entries[*c]);
            }
        }
        v
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected_entries().iter().map(|e| e.path.clone()).collect()
    }

    fn cursor_entry(&self) -> Option<&Entry> {
        self.cursor.and_then(|c| self.view.get(c)).map(|&i| &self.entries[i])
    }

    fn sort_entries(&mut self) {
        let key = self.sort;
        let asc = self.asc;
        let is_search = self.search.is_some();
        let mut pairs: Vec<(Entry, bool)> =
            std::mem::take(&mut self.entries).into_iter().zip(std::mem::take(&mut self.selected)).collect();
        pairs.sort_by(|(a, _), (b, _)| {
            if !is_search || key != SortKey::Name {
                let d = b.is_dir.cmp(&a.is_dir);
                if d != std::cmp::Ordering::Equal {
                    return d;
                }
            }
            let o = match key {
                SortKey::Name => natural_cmp(&a.name, &b.name),
                SortKey::Size => a.size.cmp(&b.size).then_with(|| natural_cmp(&a.name, &b.name)),
                SortKey::Type => a.type_str.cmp(&b.type_str).then_with(|| natural_cmp(&a.name, &b.name)),
                SortKey::Modified => a.modified.cmp(&b.modified).then_with(|| natural_cmp(&a.name, &b.name)),
            };
            if asc { o } else { o.reverse() }
        });
        let (e, s) = pairs.into_iter().unzip();
        self.entries = e;
        self.selected = s;
    }

    fn rebuild_view(&mut self, show_hidden: bool) {
        let cursor_name = self.cursor_entry().map(|e| e.path.clone());
        let f = self.filter.to_lowercase();
        let wildcard = f.contains('*') || f.contains('?');
        let use_filter = self.search.is_none() && !f.is_empty();
        self.view = (0..self.entries.len())
            .filter(|&i| {
                let e = &self.entries[i];
                if e.hidden && !show_hidden {
                    return false;
                }
                if use_filter {
                    let n = e.name.to_lowercase();
                    return if wildcard { fsutil::wildcard_match(&f, &n) } else { n.contains(&f) };
                }
                true
            })
            .collect();
        self.cursor = cursor_name
            .and_then(|p| self.view.iter().position(|&i| self.entries[i].path == p))
            .or(if self.view.is_empty() { None } else { Some(0) });
    }

    fn set_cursor(&mut self, row: usize, extend: bool, toggle: bool) {
        if self.view.is_empty() {
            return;
        }
        let row = row.min(self.view.len() - 1);
        if extend {
            let anchor = self.anchor.unwrap_or(self.cursor.unwrap_or(row));
            self.selected.iter_mut().for_each(|s| *s = false);
            let (a, b) = if anchor <= row { (anchor, row) } else { (row, anchor) };
            for r in a..=b {
                self.selected[self.view[r]] = true;
            }
            self.anchor = Some(anchor);
        } else if toggle {
            let i = self.view[row];
            self.selected[i] = !self.selected[i];
            self.anchor = Some(row);
        } else {
            self.selected.iter_mut().for_each(|s| *s = false);
            self.selected[self.view[row]] = true;
            self.anchor = Some(row);
        }
        self.cursor = Some(row);
        self.scroll_to_cursor = true;
    }

    fn selection_count(&self) -> (usize, u64) {
        let mut n = 0;
        let mut size = 0;
        for &i in &self.view {
            if self.selected[i] {
                n += 1;
                size += self.entries[i].size;
            }
        }
        (n, size)
    }

    fn remember_selection(&mut self) {
        let names: HashSet<String> = self
            .entries
            .iter()
            .zip(&self.selected)
            .filter(|(_, s)| **s)
            .map(|(e, _)| e.name.clone())
            .collect();
        let cursor = self.cursor_entry().map(|e| e.name.clone());
        self.keep_selection = Some((names, cursor));
    }
}

struct Pane {
    tabs: Vec<Tab>,
    active: usize,
}

impl Pane {
    fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }
    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }
}

enum AppMsg {
    CompareDeep { signature: [(u64, u64, usize); 2], key: String, diff: crate::compare::DirDiff },
    Listed { tab_id: u64, generation: u64, result: Result<Vec<Entry>, String> },
    FsChanged(PathBuf),
    Toast(String),
}

#[derive(Clone)]
enum ClipSource {
    Files(Vec<PathBuf>),
    Zip { archive: PathBuf, base: String, items: Vec<String> },
}

struct Clip {
    source: ClipSource,
    cut: bool,
}

enum Dialog {
    ConfirmDelete { paths: Vec<PathBuf>, permanent: bool },
    NewFolder { pane: usize, name: String },
    About,
    Update,
    AskAdmin { dont_ask: bool },
}

#[derive(Clone)]
enum Action {
    OpenEntry(usize),
    Navigate(Location),
    OpenNewTab(Location),
    OpenOtherPane(Location),
    Copy,
    Cut,
    Paste,
    CopyToOther,
    MoveToOther,
    Delete(bool),
    StartRename,
    CommitRename,
    NewFolder,
    Refresh,
    SelectAll,
    CopyPath,
    Pin(PathBuf),
    Unpin(PathBuf),
    Properties(PathBuf),
    Terminal(PathBuf),
    ExtractHere,
    Back,
    Forward,
    Up,
    StartSearch,
    ClearSearch,
    OpenWith(PathBuf),
    AnalyzeUsage(PathBuf),
}

pub struct ExplorerApp {
    settings: Settings,
    panes: [Pane; 2],
    active: usize,
    next_id: u64,
    tx: Sender<AppMsg>,
    rx: Receiver<AppMsg>,
    zip_cache: Arc<Mutex<HashMap<PathBuf, Arc<ZipIndex>>>>,
    jobs: Vec<Arc<Job>>,
    job_speed: HashMap<u64, (Instant, u64, f64)>,
    jobs_finished_seen: HashSet<u64>,
    clip: Option<Clip>,
    dialog: Option<Dialog>,
    /// Wie viele Bilder der aktuelle Dialog schon offen ist.
    dialog_frames: u32,
    toast: Option<(String, Instant)>,
    watcher: Option<notify::RecommendedWatcher>,
    watched: HashSet<PathBuf>,
    drives: (Instant, Vec<fsutil::DriveInfo>),
    typeahead: (String, Instant),
    show_settings: bool,
    compare_on: bool,
    compare: Option<crate::compare::CompareResult>,
    next_copy_policy: Option<ConflictPolicy>,
    usage: [Option<crate::usage::UsageView>; 2],
    ctx: egui::Context,
    pane_rects: [egui::Rect; 2],
    icons: crate::icons::IconCache,
    logo: Option<egui::TextureHandle>,
    updater: crate::update::Updater,
    /// Update-Dialog für die gefundene Version schon gezeigt?
    update_prompted: bool,
    restarting: bool,
}

// ---------------------------------------------------------------------------
// Aufbau, Laden, Navigation
// ---------------------------------------------------------------------------

impl ExplorerApp {
    pub fn new(cc: &eframe::CreationContext<'_>, start: Vec<PathBuf>) -> Self {
        let settings: Settings = cc
            .storage
            .and_then(|s| eframe::get_value(s, "settings"))
            .unwrap_or_default();
        theme::apply(&cc.egui_ctx);
        apply_theme_mode(&cc.egui_ctx, settings.theme);

        let (tx, rx) = unbounded();
        let ctx = cc.egui_ctx.clone();
        let wtx = tx.clone();
        let wctx = ctx.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                for p in ev.paths {
                    if let Some(parent) = p.parent() {
                        let _ = wtx.send(AppMsg::FsChanged(parent.to_path_buf()));
                    }
                }
                wctx.request_repaint_after(Duration::from_millis(300));
            }
        })
        .ok();

        let mut app = ExplorerApp {
            panes: [Pane { tabs: Vec::new(), active: 0 }, Pane { tabs: Vec::new(), active: 0 }],
            active: 0,
            next_id: 1,
            tx,
            rx,
            zip_cache: Arc::new(Mutex::new(HashMap::new())),
            jobs: Vec::new(),
            job_speed: HashMap::new(),
            jobs_finished_seen: HashSet::new(),
            clip: None,
            dialog: None,
            dialog_frames: 0,
            toast: None,
            watcher,
            watched: HashSet::new(),
            drives: (Instant::now() - Duration::from_secs(60), Vec::new()),
            typeahead: (String::new(), Instant::now()),
            show_settings: false,
            compare_on: false,
            compare: None,
            next_copy_policy: None,
            usage: [None, None],
            ctx,
            pane_rects: [egui::Rect::NOTHING; 2],
            icons: Default::default(),
            logo: load_logo(&cc.egui_ctx),
            updater: Default::default(),
            update_prompted: false,
            restarting: false,
            settings,
        };
        if app.settings.check_updates {
            app.updater.check(&cc.egui_ctx, false);
        }
        if app.settings.ask_admin && !crate::elevate::is_admin() {
            app.dialog = Some(Dialog::AskAdmin { dont_ask: false });
        }
        if crate::update::JUST_UPDATED.load(Ordering::SeqCst) {
            app.toast(format!("Ferrox wurde auf Version {} aktualisiert", env!("CARGO_PKG_VERSION")));
        }

        let left: Vec<PathBuf> = app.settings.left_tabs.iter().filter(|p| p.is_dir()).cloned().collect();
        let right: Vec<PathBuf> = app.settings.right_tabs.iter().filter(|p| p.is_dir()).cloned().collect();
        let mut starts = start.iter().filter_map(|p| Location::parse(&p.to_string_lossy()));
        let start_left = starts.next();
        let start_right = starts.next();
        if let Some(sp) = start_left {
            app.add_tab(0, sp);
        } else if left.is_empty() {
            app.add_tab(0, Location::Drives);
        } else {
            for p in left {
                app.add_tab(0, Location::Dir(p));
            }
        }
        if let Some(sp) = start_right {
            // Zwei Startordner: direkt zweispaltig.
            app.add_tab(1, sp);
            app.settings.dual_pane = true;
        } else if right.is_empty() {
            let home = dirs::home_dir().map(Location::Dir).unwrap_or(Location::Drives);
            app.add_tab(1, home);
        } else {
            for p in right {
                app.add_tab(1, Location::Dir(p));
            }
        }
        if std::env::args().any(|a| a == "--compare") {
            app.settings.dual_pane = true;
            app.compare_on = true;
        }
        app.panes[0].active = 0;
        app.panes[1].active = 0;
        app
    }

    fn add_tab(&mut self, pane: usize, loc: Location) {
        let id = self.next_id;
        self.next_id += 1;
        self.panes[pane].tabs.push(Tab::new(id, loc));
        self.panes[pane].active = self.panes[pane].tabs.len() - 1;
        let t = self.panes[pane].active;
        self.load(pane, t);
    }

    fn load(&mut self, pane: usize, tab_idx: usize) {
        let tab = &mut self.panes[pane].tabs[tab_idx];
        if let Some(s) = tab.search.take() {
            s.handle.cancel.store(true, Ordering::Relaxed);
        }
        tab.generation += 1;
        tab.loading = true;
        tab.error = None;
        tab.dirty_at = None;
        tab.load_started = Instant::now();
        let generation = tab.generation;
        let tab_id = tab.id;
        let loc = tab.loc.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let cache = Arc::clone(&self.zip_cache);
        std::thread::spawn(move || {
            let result = match &loc {
                Location::Drives => Ok(fsutil::drives()
                    .into_iter()
                    .map(|d| {
                        let letter = d.root.to_string_lossy().trim_end_matches('\\').to_string();
                        Entry {
                            name: format!("{} ({})", d.label, letter),
                            path: d.root.clone(),
                            is_dir: true,
                            size: d.total,
                            modified: None,
                            modified_str: String::new(),
                            type_str: d.kind.to_string(),
                            hidden: false,
                            is_link: false,
                            parent_str: String::new(),
                            free: Some(d.free),
                        }
                    })
                    .collect()),
                Location::Dir(p) => fsutil::list_dir(p),
                Location::Zip { archive, inner } => {
                    let cached = cache.lock().unwrap().get(archive).cloned();
                    let idx = match cached {
                        Some(i) => Ok(i),
                        None => archive::read_index(archive).map(|i| {
                            let i = Arc::new(i);
                            cache.lock().unwrap().insert(archive.clone(), Arc::clone(&i));
                            i
                        }),
                    };
                    idx.map(|i| archive::list(&i, archive, inner))
                }
            };
            let _ = tx.send(AppMsg::Listed { tab_id, generation, result });
            ctx.request_repaint();
        });
    }

    fn navigate(&mut self, pane: usize, loc: Location) {
        let tab = self.panes[pane].tab_mut();
        if tab.loc == loc && tab.search.is_none() {
            return;
        }
        let old = std::mem::replace(&mut tab.loc, loc);
        let from_child = old.clone();
        tab.back.push(old);
        tab.fwd.clear();
        tab.filter.clear();
        tab.address_edit = None;
        tab.rename = None;
        // Beim Hochnavigieren den Ordner markieren, aus dem man kam.
        let mut sel = HashSet::new();
        let cursor_name = match (&from_child, &tab.loc) {
            (Location::Dir(c), _) => c.file_name().map(|n| n.to_string_lossy().into_owned()),
            (Location::Zip { inner, .. }, Location::Zip { .. }) => inner.rsplit('/').next().map(String::from),
            (Location::Zip { archive, .. }, Location::Dir(_)) => archive.file_name().map(|n| n.to_string_lossy().into_owned()),
            _ => None,
        };
        if let Some(n) = &cursor_name {
            sel.insert(n.clone());
        }
        tab.keep_selection = Some((sel, cursor_name));
        let t = self.panes[pane].active;
        self.load(pane, t);
    }

    fn go_back(&mut self, pane: usize) {
        let tab = self.panes[pane].tab_mut();
        if let Some(prev) = tab.back.pop() {
            let cur = std::mem::replace(&mut tab.loc, prev);
            tab.fwd.push(cur);
            tab.keep_selection = None;
            let t = self.panes[pane].active;
            self.load(pane, t);
        }
    }

    fn go_forward(&mut self, pane: usize) {
        let tab = self.panes[pane].tab_mut();
        if let Some(next) = tab.fwd.pop() {
            let cur = std::mem::replace(&mut tab.loc, next);
            tab.back.push(cur);
            tab.keep_selection = None;
            let t = self.panes[pane].active;
            self.load(pane, t);
        }
    }

    fn refresh(&mut self, pane: usize, tab_idx: usize) {
        self.panes[pane].tabs[tab_idx].remember_selection();
        self.load(pane, tab_idx);
    }

    fn refresh_visible(&mut self) {
        for p in 0..2 {
            if p == 1 && !self.settings.dual_pane {
                continue;
            }
            let t = self.panes[p].active;
            if !self.panes[p].tabs[t].loading && self.panes[p].tabs[t].search.is_none() {
                self.refresh(p, t);
            }
        }
    }

    fn find_tab(&mut self, id: u64) -> Option<&mut Tab> {
        self.panes.iter_mut().flat_map(|p| p.tabs.iter_mut()).find(|t| t.id == id)
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn process_messages(&mut self) {
        let show_hidden = self.settings.show_hidden;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                AppMsg::Listed { tab_id, generation, result } => {
                    let Some(tab) = self.find_tab(tab_id) else { continue };
                    if tab.generation != generation {
                        continue;
                    }
                    tab.loading = false;
                    tab.last_load = tab.load_started.elapsed();
                    match result {
                        Ok(entries) => {
                            tab.selected = vec![false; entries.len()];
                            tab.entries = entries;
                            tab.sort_entries();
                            tab.cursor = None;
                            tab.rebuild_view(show_hidden);
                            if let Some((names, cursor)) = tab.keep_selection.take() {
                                for (i, e) in tab.entries.iter().enumerate() {
                                    if names.contains(&e.name) {
                                        tab.selected[i] = true;
                                    }
                                }
                                if let Some(c) = cursor {
                                    if let Some(r) = tab.view.iter().position(|&i| tab.entries[i].name == c) {
                                        tab.cursor = Some(r);
                                        tab.scroll_to_cursor = true;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tab.entries.clear();
                            tab.selected.clear();
                            tab.view.clear();
                            tab.error = Some(e);
                        }
                    }
                }
                AppMsg::FsChanged(dir) => {
                    for p in &mut self.panes {
                        for t in &mut p.tabs {
                            if t.loc.fs_dir() == Some(dir.as_path()) && t.dirty_at.is_none() {
                                t.dirty_at = Some(Instant::now());
                            }
                        }
                    }
                }
                AppMsg::Toast(m) => self.toast(m),
                AppMsg::CompareDeep { signature, key, diff } => {
                    if let Some(c) = &mut self.compare {
                        if c.signature == signature {
                            c.add_deep(key, diff);
                        }
                    }
                }
            }
        }
        // Verzögertes Neuladen nach Dateisystem-Änderungen (entprellt).
        for p in 0..2 {
            for t in 0..self.panes[p].tabs.len() {
                let tab = &self.panes[p].tabs[t];
                if let Some(at) = tab.dirty_at {
                    let wait = Duration::from_millis(350).max(tab.last_load * 3);
                    if at.elapsed() >= wait && !tab.loading && tab.search.is_none() && tab.rename.is_none() {
                        self.refresh(p, t);
                    } else {
                        self.ctx.request_repaint_after(wait);
                    }
                }
            }
        }
        // Suchergebnisse einsammeln.
        for p in &mut self.panes {
            for t in &mut p.tabs {
                let mut got = false;
                if let Some(s) = &mut t.search {
                    while let Ok(m) = s.rx.try_recv() {
                        match m {
                            SearchMsg::Batch(b) => {
                                t.selected.extend(std::iter::repeat_n(false, b.len()));
                                t.entries.extend(b);
                                got = true;
                            }
                            SearchMsg::Done => s.done = true,
                        }
                    }
                }
                if got {
                    t.rebuild_view(show_hidden);
                }
            }
        }
    }

    fn sync_watcher(&mut self) {
        let Some(w) = &mut self.watcher else { return };
        let mut want = HashSet::new();
        for (i, p) in self.panes.iter().enumerate() {
            if i == 1 && !self.settings.dual_pane {
                continue;
            }
            if let Some(d) = p.tab().loc.fs_dir() {
                want.insert(d.to_path_buf());
            }
        }
        for old in self.watched.difference(&want).cloned().collect::<Vec<_>>() {
            let _ = w.unwatch(&old);
            self.watched.remove(&old);
        }
        for new in want {
            if !self.watched.contains(&new) && w.watch(&new, notify::RecursiveMode::NonRecursive).is_ok() {
                self.watched.insert(new);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Aktionen
    // -----------------------------------------------------------------------

    fn other(&self, pane: usize) -> usize {
        1 - pane
    }

    fn next_job_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn start_copy(&mut self, sources: Vec<PathBuf>, dest: PathBuf, mv: bool) {
        if sources.is_empty() {
            return;
        }
        let id = self.next_job_id();
        let kind = if mv { JobKind::Move } else { JobKind::Copy };
        let title = if sources.len() == 1 {
            format!("{} „{}“ ➡ {}", kind.verb(), sources[0].file_name().unwrap_or_default().to_string_lossy(), dest.display())
        } else {
            format!("{} {} Elemente ➡ {}", kind.verb(), sources.len(), dest.display())
        };
        let job = Job::new(id, kind, title, Some(dest.clone()), self.ctx.clone());
        copy::spawn_copy(
            Arc::clone(&job),
            CopyParams {
                sources,
                dest_dir: dest,
                mv,
                threads: self.settings.copy_threads,
                large_file: self.settings.large_file_mib * 1024 * 1024,
                preset_policy: self.next_copy_policy,
            },
        );
        self.jobs.push(job);
    }

    fn start_extract(&mut self, archive: PathBuf, base: String, items: Vec<String>, dest: PathBuf) {
        let Some(index) = self.zip_cache.lock().unwrap().get(&archive).cloned() else {
            self.toast("Archiv-Index nicht geladen.");
            return;
        };
        let id = self.next_job_id();
        let title = format!(
            "Entpacken aus „{}“ ➡ {}",
            archive.file_name().unwrap_or_default().to_string_lossy(),
            dest.display()
        );
        let job = Job::new(id, JobKind::Extract, title, Some(dest.clone()), self.ctx.clone());
        archive::spawn_extract(Arc::clone(&job), archive, index, base, items, dest, self.settings.copy_threads);
        self.jobs.push(job);
    }

    fn usage_action(&mut self, pane: usize, a: crate::usage::UsageAction) {
        use crate::usage::UsageAction as U;
        match a {
            U::Close => self.usage[pane] = None,
            U::Delete(paths, permanent) => self.dialog = Some(Dialog::ConfirmDelete { paths, permanent }),
            U::OpenFolder(p) => {
                // Analyse bleibt stehen, Ordner öffnet sich in der anderen Spalte.
                let other = 1 - pane;
                self.settings.dual_pane = true;
                self.usage[other] = None;
                self.navigate(other, Location::Dir(p));
            }
            U::OpenFile(p) => {
                if let Err(e) = open::that_detached(&p) {
                    self.toast(format!("Öffnen fehlgeschlagen: {e}"));
                }
            }
            U::CopyPath(t) => clipboard::set_text(&self.ctx, t),
            U::Properties(p) => show_properties(&p),
        }
    }

    /// Ordner für die Speicheranalyse aus der aktiven Spalte bestimmen.
    fn usage_target(&self) -> Option<PathBuf> {
        let tab = self.panes[self.active].tab();
        match &tab.loc {
            Location::Dir(d) => Some(d.clone()),
            Location::Drives => tab.selected_entries().first().map(|e| e.path.clone()),
            _ => None,
        }
    }

    /// Nach Löschaufträgen die Analyse-Bäume nachführen.
    fn sync_usage_deletions(&mut self) {
        if self.dialog.is_some() || self.jobs.iter().any(|j| matches!(j.kind, JobKind::Delete | JobKind::Recycle) && !j.is_finished()) {
            return;
        }
        for v in self.usage.iter_mut().flatten() {
            if v.has_pending_delete() {
                v.apply_deletions();
            }
        }
    }

    fn start_delete(&mut self, paths: Vec<PathBuf>, permanent: bool) {
        let id = self.next_job_id();
        let kind = if permanent { JobKind::Delete } else { JobKind::Recycle };
        let title = format!("{}: {} Element(e)", kind.verb(), paths.len());
        let job = Job::new(id, kind, title, None, self.ctx.clone());
        copy::spawn_delete(Arc::clone(&job), paths, permanent);
        self.jobs.push(job);
    }

    /// Quelle für Kopieren aus dem aktiven Tab (Dateisystem oder ZIP).
    fn clip_source(&self, pane: usize) -> Option<ClipSource> {
        let tab = self.panes[pane].tab();
        let sel = tab.selected_entries();
        if sel.is_empty() {
            return None;
        }
        match &tab.loc {
            Location::Drives => None,
            Location::Dir(_) => Some(ClipSource::Files(sel.iter().map(|e| e.path.clone()).collect())),
            Location::Zip { archive, inner } => {
                let prefix = if inner.is_empty() { String::new() } else { format!("{inner}/") };
                Some(ClipSource::Zip {
                    archive: archive.clone(),
                    base: inner.clone(),
                    items: sel.iter().map(|e| format!("{prefix}{}", e.name)).collect(),
                })
            }
        }
    }

    fn paste_source(&mut self, src: ClipSource, cut: bool, dest: PathBuf) {
        match src {
            ClipSource::Files(paths) => self.start_copy(paths, dest, cut),
            ClipSource::Zip { archive, base, items } => self.start_extract(archive, base, items, dest),
        }
    }

    fn do_action(&mut self, pane: usize, action: Action) {
        let other = self.other(pane);
        match action {
            Action::OpenEntry(row) => {
                let tab = self.panes[pane].tab();
                let Some(&i) = tab.view.get(row) else { return };
                let e = tab.entries[i].clone();
                let loc = tab.loc.clone();
                match &loc {
                    Location::Zip { archive, inner } => {
                        let full = if inner.is_empty() { e.name.clone() } else { format!("{inner}/{}", e.name) };
                        if e.is_dir {
                            self.navigate(pane, Location::Zip { archive: archive.clone(), inner: full });
                        } else {
                            let idx = self.zip_cache.lock().unwrap().get(archive).cloned();
                            if let Some(idx) = idx {
                                let archive = archive.clone();
                                let tx = self.tx.clone();
                                std::thread::spawn(move || match archive::extract_to_temp(&archive, &idx, &full) {
                                    Ok(p) => {
                                        let _ = open::that_detached(p);
                                    }
                                    Err(err) => {
                                        let _ = tx.send(AppMsg::Toast(format!("Öffnen fehlgeschlagen: {err}")));
                                    }
                                });
                            }
                        }
                    }
                    _ => {
                        if e.is_dir {
                            self.navigate(pane, Location::Dir(e.path.clone()));
                        } else if fsutil::is_zip(&e.name) && !matches!(fsutil::extension_lower(&e.name).as_str(), "docx" | "xlsx" | "pptx") {
                            self.navigate(pane, Location::Zip { archive: e.path.clone(), inner: String::new() });
                        } else if let Err(err) = open::that_detached(&e.path) {
                            self.toast(format!("Öffnen fehlgeschlagen: {err}"));
                        }
                    }
                }
            }
            Action::Navigate(loc) => self.navigate(pane, loc),
            Action::OpenNewTab(loc) => self.add_tab(pane, loc),
            Action::AnalyzeUsage(p) => {
                self.usage[pane] = Some(crate::usage::UsageView::new(p, self.settings.copy_threads.clamp(2, 16), &self.ctx));
                self.active = pane;
            }
            Action::OpenOtherPane(loc) => {
                self.settings.dual_pane = true;
                self.navigate(other, loc);
                self.active = other;
            }
            Action::Copy | Action::Cut => {
                let cut = matches!(action, Action::Cut);
                if let Some(src) = self.clip_source(pane) {
                    if let ClipSource::Files(paths) = &src {
                        clipboard::set_files(paths, cut);
                    }
                    let n = match &src {
                        ClipSource::Files(p) => p.len(),
                        ClipSource::Zip { items, .. } => items.len(),
                    };
                    self.clip = Some(Clip { source: src, cut: cut && matches!(self.panes[pane].tab().loc, Location::Dir(_)) });
                    self.toast(format!("{n} Element(e) {}", if cut { "ausgeschnitten" } else { "kopiert" }));
                }
            }
            Action::Paste => {
                let Some(dest) = self.panes[pane].tab().loc.fs_dir().map(Path::to_path_buf) else {
                    self.toast("Hier kann nicht eingefügt werden.");
                    return;
                };
                // Windows-Zwischenablage hat Vorrang, wenn sie andere Dateien enthält
                // (z. B. aus dem Windows Explorer kopiert).
                let sys = clipboard::get_files();
                let internal = self.clip.as_ref().map(|c| (c.source.clone(), c.cut));
                let (src, cut) = match (sys, internal) {
                    (Some((sys_paths, sys_cut)), Some((ClipSource::Files(p), cut))) if p == sys_paths => (ClipSource::Files(p), cut || sys_cut),
                    (Some((sys_paths, sys_cut)), Some((ClipSource::Files(_), _))) | (Some((sys_paths, sys_cut)), None) => {
                        (ClipSource::Files(sys_paths), sys_cut)
                    }
                    (_, Some((src, cut))) => (src, cut),
                    (None, None) => {
                        self.toast("Zwischenablage ist leer.");
                        return;
                    }
                };
                if cut {
                    self.clip = None;
                }
                self.paste_source(src, cut, dest);
            }
            Action::CopyToOther | Action::MoveToOther => {
                let mv = matches!(action, Action::MoveToOther);
                let Some(dest) = self.panes[other].tab().loc.fs_dir().map(Path::to_path_buf) else {
                    self.toast("Ziel-Spalte ist kein Ordner.");
                    return;
                };
                if let Some(src) = self.clip_source(pane) {
                    let mv = mv && matches!(src, ClipSource::Files(_));
                    self.paste_source(src, mv, dest);
                }
            }
            Action::Delete(permanent) => {
                if self.panes[pane].tab().loc.fs_dir().is_none() {
                    return;
                }
                let paths = self.panes[pane].tab().selected_paths();
                if paths.is_empty() {
                    return;
                }
                if self.settings.confirm_delete || permanent {
                    self.dialog = Some(Dialog::ConfirmDelete { paths, permanent });
                } else {
                    self.start_delete(paths, false);
                }
            }
            Action::StartRename => {
                let tab = self.panes[pane].tab_mut();
                if tab.loc.fs_dir().is_none() {
                    return;
                }
                if let Some(&i) = tab.cursor.and_then(|c| tab.view.get(c)) {
                    tab.rename = Some((i, tab.entries[i].name.clone(), true));
                }
            }
            Action::CommitRename => {
                let tab = self.panes[pane].tab_mut();
                if let Some((i, new_name, _)) = tab.rename.take() {
                    let new_name = new_name.trim().to_string();
                    let e = &tab.entries[i];
                    if !new_name.is_empty() && new_name != e.name {
                        let to = e.path.with_file_name(&new_name);
                        match std::fs::rename(&e.path, &to) {
                            Ok(()) => {
                                tab.keep_selection = Some((HashSet::from([new_name.clone()]), Some(new_name)));
                                let t = self.panes[pane].active;
                                self.load(pane, t);
                            }
                            Err(err) => self.toast(format!("Umbenennen fehlgeschlagen: {err}")),
                        }
                    }
                }
            }
            Action::NewFolder => {
                if self.panes[pane].tab().loc.fs_dir().is_some() {
                    self.dialog = Some(Dialog::NewFolder { pane, name: "Neuer Ordner".into() });
                }
            }
            Action::Refresh => {
                let t = self.panes[pane].active;
                self.drives.0 = Instant::now() - Duration::from_secs(60);
                self.refresh(pane, t);
            }
            Action::SelectAll => {
                let tab = self.panes[pane].tab_mut();
                for &i in &tab.view {
                    tab.selected[i] = true;
                }
            }
            Action::CopyPath => {
                let tab = self.panes[pane].tab();
                let paths: Vec<String> = tab.selected_entries().iter().map(|e| e.path.to_string_lossy().into_owned()).collect();
                let text = if paths.is_empty() { tab.loc.display() } else { paths.join("\r\n") };
                clipboard::set_text(&self.ctx, text);
                self.toast("Pfad kopiert");
            }
            Action::Pin(p) => {
                if !self.settings.pinned.contains(&p) {
                    self.settings.pinned.push(p);
                }
            }
            Action::Unpin(p) => self.settings.pinned.retain(|x| *x != p),
            Action::Properties(p) => show_properties(&p),
            Action::OpenWith(p) => open_with(&p),
            Action::Terminal(p) => {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new("powershell.exe")
                    .arg("-NoExit")
                    .current_dir(&p)
                    .creation_flags(0x0000_0010) // CREATE_NEW_CONSOLE
                    .spawn();
            }
            Action::ExtractHere => {
                let tab = self.panes[pane].tab();
                let Some(dir) = tab.loc.fs_dir().map(Path::to_path_buf) else { return };
                let zips: Vec<PathBuf> =
                    tab.selected_entries().iter().filter(|e| fsutil::is_zip(&e.name)).map(|e| e.path.clone()).collect();
                for z in zips {
                    let stem = z.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                    let dest = fsutil::unique_path(&dir.join(stem));
                    let cached = self.zip_cache.lock().unwrap().contains_key(&z);
                    if !cached {
                        match archive::read_index(&z) {
                            Ok(i) => {
                                self.zip_cache.lock().unwrap().insert(z.clone(), Arc::new(i));
                            }
                            Err(e) => {
                                self.toast(format!("Archiv: {e}"));
                                continue;
                            }
                        }
                    }
                    let items: Vec<String> = {
                        let c = self.zip_cache.lock().unwrap();
                        let idx = &c[&z];
                        let mut tops: Vec<String> =
                            idx.items.iter().map(|i| i.name.split('/').next().unwrap_or("").to_string()).collect();
                        tops.sort();
                        tops.dedup();
                        tops
                    };
                    self.start_extract(z, String::new(), items, dest);
                }
            }
            Action::Back => self.go_back(pane),
            Action::Forward => self.go_forward(pane),
            Action::Up => {
                if let Some(p) = self.panes[pane].tab().loc.parent() {
                    self.navigate(pane, p);
                }
            }
            Action::StartSearch => {
                let show_hidden = self.settings.show_hidden;
                let tab = self.panes[pane].tab_mut();
                let q = tab.filter.trim().to_string();
                let Some(root) = tab.loc.fs_dir().map(Path::to_path_buf) else {
                    self.toast("Rekursive Suche nur in Ordnern möglich.");
                    return;
                };
                if q.is_empty() {
                    return;
                }
                if let Some(s) = tab.search.take() {
                    s.handle.cancel.store(true, Ordering::Relaxed);
                }
                let (stx, srx) = unbounded();
                let handle = search::spawn_search(root, &q, show_hidden, stx, self.ctx.clone());
                tab.entries.clear();
                tab.selected.clear();
                tab.view.clear();
                tab.cursor = None;
                tab.search = Some(SearchState { query: q, rx: srx, handle, done: false, started: Instant::now() });
            }
            Action::ClearSearch => {
                let tab = self.panes[pane].tab_mut();
                if tab.search.is_some() {
                    tab.filter.clear();
                    let t = self.panes[pane].active;
                    self.load(pane, t);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Tastatur
    // -----------------------------------------------------------------------

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() || self.jobs.iter().any(|j| matches!(j.phase(), Phase::AwaitConflict(_))) {
            return;
        }
        let text_focus = ctx.memory(|m| m.focused().is_some());
        let pane = self.active;
        if self.usage[pane].is_some() {
            return;
        }
        let mut actions: Vec<Action> = Vec::new();
        let mut focus_filter = false;

        ctx.input_mut(|i| {
            let m = i.modifiers;
            let cmd = m.command;
            // Immer aktiv, auch mit Fokus im Textfeld:
            if i.consume_key(egui::Modifiers::COMMAND, Key::T) {
                actions.push(Action::OpenNewTab(self.panes[pane].tab().loc.clone()));
            }
            if i.consume_key(egui::Modifiers::COMMAND, Key::W) {
                let p = &mut self.panes[pane];
                if p.tabs.len() > 1 {
                    p.tabs.remove(p.active);
                    p.active = p.active.min(p.tabs.len() - 1);
                }
            }
            if i.consume_key(egui::Modifiers::COMMAND, Key::L) {
                let tab = self.panes[pane].tab_mut();
                tab.address_edit = Some(tab.loc.display());
            }
            if i.consume_key(egui::Modifiers::COMMAND, Key::F) {
                focus_filter = true;
            }
            if i.consume_key(egui::Modifiers::ALT, Key::ArrowLeft) {
                actions.push(Action::Back);
            }
            if i.consume_key(egui::Modifiers::ALT, Key::ArrowRight) {
                actions.push(Action::Forward);
            }
            if i.consume_key(egui::Modifiers::ALT, Key::ArrowUp) {
                actions.push(Action::Up);
            }
            if i.consume_key(egui::Modifiers::COMMAND, Key::R) {
                actions.push(Action::Refresh);
            }
            if i.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, Key::N) || i.consume_key(egui::Modifiers::NONE, Key::F7) {
                actions.push(Action::NewFolder);
            }
            if i.key_pressed(Key::Tab) && cmd {
                let p = &mut self.panes[pane];
                p.active = if m.shift { (p.active + p.tabs.len() - 1) % p.tabs.len() } else { (p.active + 1) % p.tabs.len() };
            }
            if text_focus {
                return;
            }
            // Nur wenn kein Textfeld den Fokus hat:
            let tab = self.panes[pane].tab();
            let rows = tab.view.len();
            let cur = tab.cursor.unwrap_or(0);
            let mut moveto: Option<usize> = None;
            if i.key_pressed(Key::ArrowDown) {
                moveto = Some(if tab.cursor.is_none() { 0 } else { (cur + 1).min(rows.saturating_sub(1)) });
            }
            if i.key_pressed(Key::ArrowUp) && !m.alt {
                moveto = Some(cur.saturating_sub(1));
            }
            if i.key_pressed(Key::PageDown) {
                moveto = Some((cur + 20).min(rows.saturating_sub(1)));
            }
            if i.key_pressed(Key::PageUp) {
                moveto = Some(cur.saturating_sub(20));
            }
            if i.key_pressed(Key::Home) {
                moveto = Some(0);
            }
            if i.key_pressed(Key::End) {
                moveto = Some(rows.saturating_sub(1));
            }
            if let Some(r) = moveto {
                if rows > 0 {
                    let shift = m.shift;
                    self.panes[pane].tab_mut().set_cursor(r, shift, false);
                }
            }
            if i.key_pressed(Key::Space) && cmd {
                if let Some(c) = self.panes[pane].tab().cursor {
                    self.panes[pane].tab_mut().set_cursor(c, false, true);
                }
            }
            if i.key_pressed(Key::Enter) {
                if let Some(c) = self.panes[pane].tab().cursor {
                    actions.push(Action::OpenEntry(c));
                }
            }
            if i.key_pressed(Key::Backspace) {
                actions.push(Action::Up);
            }
            if i.key_pressed(Key::F2) {
                actions.push(Action::StartRename);
            }
            if i.key_pressed(Key::Delete) {
                actions.push(Action::Delete(m.shift));
            }
            if i.key_pressed(Key::F5) {
                actions.push(if self.settings.dual_pane { Action::CopyToOther } else { Action::Refresh });
            }
            if i.key_pressed(Key::F6) && self.settings.dual_pane {
                actions.push(Action::MoveToOther);
            }
            if i.key_pressed(Key::Tab) && !cmd && self.settings.dual_pane {
                self.active = 1 - self.active;
            }
            if i.key_pressed(Key::Escape) {
                let tab = self.panes[pane].tab_mut();
                if tab.search.is_some() {
                    actions.push(Action::ClearSearch);
                } else {
                    tab.selected.iter_mut().for_each(|s| *s = false);
                }
            }
            for ev in &i.events {
                match ev {
                    egui::Event::Copy => actions.push(Action::Copy),
                    egui::Event::Cut => actions.push(Action::Cut),
                    egui::Event::Paste(_) => actions.push(Action::Paste),
                    egui::Event::Key { key: Key::V, pressed: true, modifiers, .. } if modifiers.command => {
                        // Einige Plattformen liefern bei leerer Text-Zwischenablage kein Paste-Event.
                        if !actions.iter().any(|a| matches!(a, Action::Paste)) {
                            actions.push(Action::Paste);
                        }
                    }
                    egui::Event::Key { key: Key::A, pressed: true, modifiers, .. } if modifiers.command => {
                        actions.push(Action::SelectAll)
                    }
                    egui::Event::Text(t) if !m.command => {
                        // Tippen springt zum passenden Eintrag.
                        let (buf, at) = &mut self.typeahead;
                        if at.elapsed() > Duration::from_millis(900) {
                            buf.clear();
                        }
                        *at = Instant::now();
                        buf.push_str(&t.to_lowercase());
                        let needle = buf.clone();
                        let tab = self.panes[pane].tab_mut();
                        if let Some(r) = tab.view.iter().position(|&ix| tab.entries[ix].name.to_lowercase().starts_with(&needle)) {
                            tab.set_cursor(r, false, false);
                        }
                    }
                    _ => {}
                }
            }
        });
        // Erst nach input_mut: sonst Deadlock auf dem egui-Kontext.
        if focus_filter {
            ctx.memory_mut(|mem| mem.request_focus(egui::Id::unique(("filter", pane))));
        }
        // Doppelte Paste-Aktionen entfernen.
        let mut seen_paste = false;
        actions.retain(|a| {
            if matches!(a, Action::Paste) {
                if seen_paste {
                    return false;
                }
                seen_paste = true;
            }
            true
        });
        for a in actions {
            self.do_action(pane, a);
        }
    }
}

fn apply_theme_mode(ctx: &egui::Context, mode: ThemeMode) {
    ctx.set_theme(match mode {
        ThemeMode::System => egui::ThemePreference::System,
        ThemeMode::Dark => egui::ThemePreference::Dark,
        ThemeMode::Light => egui::ThemePreference::Light,
    });
}

/// App-Logo als Textur (mit Mipmaps, damit es auch klein scharf bleibt).
fn load_logo(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/ferrox.png")).ok()?;
    let img = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
    let opts = egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
    Some(ctx.load_texture("ferrox_logo", img, opts))
}

fn show_properties(path: &Path) {
    use windows::Win32::UI::Shell::{SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::core::{HSTRING, PCWSTR, w};
    let file = HSTRING::from(path.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        lpVerb: w!("properties"),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: 5,
        ..Default::default()
    };
    unsafe {
        let _ = ShellExecuteExW(&mut info);
    }
}

fn open_with(path: &Path) {
    let _ = std::process::Command::new("rundll32.exe")
        .arg("shell32.dll,OpenAs_RunDLL")
        .arg(path)
        .spawn();
}

fn quick_access() -> Vec<(&'static str, &'static str, Option<PathBuf>)> {
    vec![
        ("🖥", "Desktop", dirs::desktop_dir()),
        ("🗐", "Dokumente", dirs::document_dir()),
        ("⬇", "Downloads", dirs::download_dir()),
        ("🖼", "Bilder", dirs::picture_dir()),
        ("🎵", "Musik", dirs::audio_dir()),
        ("🎞", "Videos", dirs::video_dir()),
        ("🏠", "Benutzer", dirs::home_dir()),
    ]
}

const ICON_SIZE: f32 = 18.0;

fn icon_image(tex: &egui::TextureHandle) -> egui::Image<'static> {
    egui::Image::new(egui::load::SizedTexture::new(tex.id(), egui::vec2(ICON_SIZE, ICON_SIZE)))
        .fit_to_exact_size(egui::vec2(ICON_SIZE, ICON_SIZE))
}

/// Knopf mit Windows-Symbol (oder Emoji als Ersatz) und Text.
fn icon_button(selected: bool, tex: Option<&egui::TextureHandle>, fallback: &str, label: &str) -> egui::Button<'static> {
    match tex {
        Some(t) => egui::Button::selectable(selected, (icon_image(t), RichText::new(format!(" {label}")))),
        None => egui::Button::selectable(selected, RichText::new(format!("{fallback}  {label}"))),
    }
}

fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

// ---------------------------------------------------------------------------
// Oberfläche
// ---------------------------------------------------------------------------

impl eframe::App for ExplorerApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let tabs_of = |p: &Pane| -> Vec<PathBuf> {
            p.tabs.iter().filter_map(|t| t.loc.fs_dir().map(Path::to_path_buf)).collect()
        };
        self.settings.left_tabs = tabs_of(&self.panes[0]);
        self.settings.right_tabs = tabs_of(&self.panes[1]);
        eframe::set_value(storage, "settings", &self.settings);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.process_messages();
        self.sync_watcher();
        self.handle_keys(&ctx);
        self.handle_dropped_files(&ctx);

        self.update_compare();
        self.toolbar_ui(ui);
        self.compare_bar_ui(ui);
        self.jobs_ui(ui);
        self.statusbar_ui(ui);
        if self.settings.sidebar_visible {
            self.sidebar_ui(ui);
        }

        egui::CentralPanel::default_margins()
            .frame(egui::Frame::new().fill(ui.visuals().panel_fill).inner_margin(4.0))
            .show(ui, |ui| {
                if self.settings.dual_pane {
                    let half = (ui.available_width() / 2.0).max(200.0);
                    egui::Panel::left("left_pane")
                        .resizable(true)
                        .default_size(half)
                        .min_size(240.0)
                        .frame(egui::Frame::new().inner_margin(egui::Margin { left: 0, right: 4, top: 0, bottom: 0 }))
                        .show(ui, |ui| self.pane_ui(ui, 0));
                    egui::CentralPanel::no_frame().show(ui, |ui| self.pane_ui(ui, 1));
                } else {
                    self.active = 0;
                    self.pane_ui(ui, 0);
                }
            });

        self.dialogs_ui(&ctx);
        self.sync_usage_deletions();
        self.update_tick(&ctx);
        self.settings_window(&ctx);
        self.toast_ui(&ctx);

        if self.jobs.iter().any(|j| !j.is_finished()) {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        if self.panes.iter().any(|p| p.tab().loading) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

impl ExplorerApp {
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let (dropped, pos): (Vec<PathBuf>, Option<egui::Pos2>) = ctx.input(|i| {
            (
                i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect(),
                i.pointer.hover_pos(),
            )
        });
        if dropped.is_empty() {
            return;
        }
        let pane = match pos {
            Some(p) if self.settings.dual_pane && self.pane_rects[1].contains(p) => 1,
            Some(p) if self.pane_rects[0].contains(p) => 0,
            _ => self.active,
        };
        match self.panes[pane].tab().loc.fs_dir().map(Path::to_path_buf) {
            Some(dest) => {
                let mv = ctx.input(|i| i.modifiers.shift);
                self.start_copy(dropped, dest, mv);
            }
            None => self.toast("Hier kann nichts abgelegt werden."),
        }
    }

    /// Vergleicht die aktiven Tabs beider Spalten neu, wenn sich etwas geändert hat.
    fn update_compare(&mut self) {
        if !self.compare_on || !self.settings.dual_pane {
            if !self.settings.dual_pane {
                self.compare_on = false;
            }
            self.compare = None;
            return;
        }
        let sig = |t: &Tab| (t.id, t.generation, t.entries.len());
        let signature = [sig(self.panes[0].tab()), sig(self.panes[1].tab())];
        if self.compare.as_ref().is_some_and(|c| c.signature == signature) {
            return;
        }
        let (l, r) = (self.panes[0].tab(), self.panes[1].tab());
        if l.loading || r.loading || l.search.is_some() || r.search.is_some() {
            self.compare = None;
            return;
        }
        let result = crate::compare::compare(&l.entries, &r.entries, signature);
        // Gemeinsame Ordner im Hintergrund rekursiv vergleichen.
        if let (Some(ld), Some(rd)) = (l.loc.fs_dir(), r.loc.fs_dir()) {
            let right_names: HashMap<String, &str> =
                r.entries.iter().filter(|e| e.is_dir).map(|e| (crate::compare::key(&e.name), e.name.as_str())).collect();
            let jobs: Vec<(String, PathBuf, PathBuf)> = l
                .entries
                .iter()
                .filter(|e| e.is_dir)
                .filter_map(|e| {
                    let k = crate::compare::key(&e.name);
                    let rn = right_names.get(&k)?;
                    Some((k, ld.join(&e.name), rd.join(rn)))
                })
                .collect();
            if !jobs.is_empty() {
                let queue = Arc::new(Mutex::new(jobs.into_iter()));
                let threads = self.settings.copy_threads.clamp(2, 8);
                for _ in 0..threads {
                    let queue = Arc::clone(&queue);
                    let cancel = Arc::clone(&result.cancel);
                    let scanned = Arc::clone(&result.scanned);
                    let tx = self.tx.clone();
                    let ctx = self.ctx.clone();
                    std::thread::spawn(move || {
                        loop {
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            let next = queue.lock().unwrap().next();
                            let Some((key, a, b)) = next else { break };
                            let diff = crate::compare::diff_dirs(&a, &b, &cancel, &scanned);
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            let _ = tx.send(AppMsg::CompareDeep { signature, key, diff });
                            ctx.request_repaint();
                        }
                    });
                }
            }
        }
        self.compare = Some(result);
    }

    /// Markiert alle Einträge, die fehlen oder neuer sind, und kopiert sie in die andere Spalte.
    fn sync_to_other(&mut self, pane: usize) {
        let Some(cmp) = &self.compare else { return };
        let tab = &mut self.panes[pane].tabs[self.panes[pane].active];
        let mut n = 0;
        for (i, e) in tab.entries.iter().enumerate() {
            let pick = cmp.should_copy(pane, &crate::compare::key(&e.name));
            tab.selected[i] = pick;
            if pick {
                n += 1;
            }
        }
        // Wird ein Eintrag z. B. durch den Filter ausgeblendet, kopieren wir ihn trotzdem nicht.
        if n == 0 {
            self.toast("Nichts zu kopieren – diese Seite hat nichts Fehlendes oder Neueres.");
            return;
        }
        // Beim Angleichen nie Neueres überschreiben – und ohne Rückfrage.
        self.next_copy_policy = Some(ConflictPolicy::OverwriteOlder);
        self.do_action(pane, Action::CopyToOther);
        self.next_copy_policy = None;
    }

    fn compare_bar_ui(&mut self, ui: &mut egui::Ui) {
        if !self.compare_on {
            return;
        }
        let dark = ui.visuals().dark_mode;
        let mut sync: Option<usize> = None;
        let mut close = false;
        egui::Panel::top("comparebar")
            .frame(egui::Frame::new().fill(ui.visuals().faint_bg_color).inner_margin(egui::Margin::symmetric(10, 5)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    use crate::compare::CmpState as S;
                    ui.strong("Vergleich");
                    ui.separator();
                    let Some(c) = &self.compare else {
                        ui.spinner();
                        ui.label("Warte auf beide Ordner …");
                        return;
                    };
                    let chip = |ui: &mut egui::Ui, st: S, text: String| {
                        let col = st.color(dark).unwrap_or(ui.visuals().weak_text_color());
                        ui.label(RichText::new("■").color(col));
                        ui.label(text);
                    };
                    for (side, name) in [(0usize, "Links"), (1usize, "Rechts")] {
                        let k = c.counts[side];
                        ui.label(RichText::new(format!("{name}:")).strong());
                        chip(ui, S::OnlyHere, format!("{} fehlen drüben", k.only_here));
                        chip(ui, S::Newer, format!("{} neuer", k.newer));
                        chip(ui, S::Older, format!("{} älter", k.older));
                        if k.diff > 0 {
                            chip(ui, S::DiffSize, format!("{} abweichend", k.diff));
                        }
                        ui.separator();
                    }
                    let (l, r) = (c.counts[0], c.counts[1]);
                    if l.dirs_differ > 0 {
                        chip(ui, S::DirDiffers, format!("{} Ordner mit anderem Inhalt", l.dirs_differ));
                    }
                    if c.pending > 0 {
                        ui.spinner();
                        ui.label(format!("Unterordner: {} geprüft", c.scanned.load(Ordering::Relaxed)))
                            .on_hover_text(format!("{} gemeinsame Ordner werden noch verglichen", c.pending));
                    }
                    let l_give = l.only_here + l.newer + l.dirs_give;
                    let r_give = r.only_here + r.newer + r.dirs_give;
                    if c.pending == 0 && l.only_here + l.newer + l.diff + r.only_here + r.newer + r.older + r.diff + l.older + l.dirs_differ == 0 {
                        ui.label(RichText::new("✔ Beide Ordner sind gleich").color(crate::compare::CmpState::OnlyHere.color(dark).unwrap_or_default()));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("🗙").on_hover_text("Vergleich beenden").clicked() {
                            close = true;
                        }
                        if ui
                            .add_enabled(r_give > 0, egui::Button::new(format!("⬅ {r_give} nach links")))
                            .on_hover_text("Fehlende und neuere Einträge (auch in Unterordnern) von rechts nach links kopieren. Neuere Dateien im Ziel werden nie überschrieben.")
                            .clicked()
                        {
                            sync = Some(1);
                        }
                        if ui
                            .add_enabled(l_give > 0, egui::Button::new(format!("{l_give} nach rechts ➡")))
                            .on_hover_text("Fehlende und neuere Einträge (auch in Unterordnern) von links nach rechts kopieren. Neuere Dateien im Ziel werden nie überschrieben.")
                            .clicked()
                        {
                            sync = Some(0);
                        }
                    });
                });
            });
        if close {
            self.compare_on = false;
            self.compare = None;
        }
        if let Some(p) = sync {
            self.sync_to_other(p);
        }
    }

    fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("toolbar")
            .frame(egui::Frame::new().fill(ui.visuals().panel_fill).inner_margin(egui::Margin::symmetric(10, 6)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let accent = if ui.visuals().dark_mode { theme::ACCENT } else { theme::ACCENT_LIGHT };
                    if let Some(logo) = &self.logo {
                        ui.add(egui::Image::new(egui::load::SizedTexture::new(logo.id(), egui::vec2(22.0, 22.0))));
                    }
                    ui.label(RichText::new("Ferrox").strong().size(15.0).color(accent));
                    ui.separator();
                    if ui.button("➕ Tab").on_hover_text("Neuer Tab (Strg+T)").clicked() {
                        let loc = self.panes[self.active].tab().loc.clone();
                        self.add_tab(self.active, loc);
                    }
                    if ui
                        .selectable_label(self.settings.dual_pane, "↔ Zweispaltig")
                        .on_hover_text("Zwei Ordner nebeneinander. F5 kopiert, F6 verschiebt in die andere Spalte, Tab wechselt.")
                        .clicked()
                    {
                        self.settings.dual_pane = !self.settings.dual_pane;
                        if self.settings.dual_pane && self.panes[1].tab().entries.is_empty() {
                            let t = self.panes[1].active;
                            self.load(1, t);
                        }
                    }
                    if ui
                        .selectable_label(self.compare_on, "⚖ Vergleichen")
                        .on_hover_text("Beide Spalten vergleichen: grün = fehlt drüben, orange = neuer, rot = älter, lila = andere Größe")
                        .clicked()
                    {
                        self.compare_on = !self.compare_on;
                        self.compare = None;
                        if self.compare_on && !self.settings.dual_pane {
                            self.settings.dual_pane = true;
                            if self.panes[1].tab().entries.is_empty() {
                                let t = self.panes[1].active;
                                self.load(1, t);
                            }
                        }
                    }
                    let usage_open = self.usage[self.active].is_some();
                    if ui
                        .selectable_label(usage_open, "📊 Speicher")
                        .on_hover_text("Speicherbelegung des aktuellen Ordners/Laufwerks analysieren und aufräumen (wie TreeSize)")
                        .clicked()
                    {
                        if usage_open {
                            if let Some(v) = self.usage[self.active].take() {
                                v.cancel();
                            }
                        } else if let Some(p) = self.usage_target() {
                            self.do_action(self.active, Action::AnalyzeUsage(p));
                        } else {
                            self.toast("Bitte einen Ordner öffnen oder ein Laufwerk auswählen.");
                        }
                    }
                    if ui.selectable_label(self.settings.sidebar_visible, "☰ Seitenleiste").clicked() {
                        self.settings.sidebar_visible = !self.settings.sidebar_visible;
                    }
                    if ui
                        .selectable_label(self.settings.show_hidden, "👁 Versteckte")
                        .on_hover_text("Versteckte und Systemdateien anzeigen")
                        .clicked()
                    {
                        self.settings.show_hidden = !self.settings.show_hidden;
                        let sh = self.settings.show_hidden;
                        for p in &mut self.panes {
                            for t in &mut p.tabs {
                                t.rebuild_view(sh);
                            }
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("ℹ").on_hover_text("Über Ferrox").clicked() {
                            self.dialog = Some(Dialog::About);
                        }
                        if let crate::update::State::Available(r) | crate::update::State::Downloading(r) = self.updater.state() {
                            let b = egui::Button::new(RichText::new(format!("⬆ Update {}", r.version)).color(Color32::WHITE)).fill(accent);
                            if ui.add(b).on_hover_text("Neue Version verfügbar").clicked() {
                                self.dialog = Some(Dialog::Update);
                            }
                        }
                        if ui.button("⚙").on_hover_text("Einstellungen").clicked() {
                            self.show_settings = !self.show_settings;
                        }
                        let (icon, next, tip) = match self.settings.theme {
                            ThemeMode::System => ("🖥", ThemeMode::Dark, "Design: System (klicken für Dunkel)"),
                            ThemeMode::Dark => ("🌙", ThemeMode::Light, "Design: Dunkel (klicken für Hell)"),
                            ThemeMode::Light => ("☀", ThemeMode::System, "Design: Hell (klicken für System)"),
                        };
                        if ui.button(icon).on_hover_text(tip).clicked() {
                            self.settings.theme = next;
                            apply_theme_mode(ui.ctx(), next);
                        }
                        if settings::is_portable() {
                            ui.label(RichText::new("PORTABLE").small().color(accent));
                        }
                        if crate::elevate::is_admin() {
                            ui.label(RichText::new("🛡 ADMIN").small().color(theme::YELLOW))
                                .on_hover_text("Ferrox läuft mit Administratorrechten");
                        }
                    });
                });
            });
    }

    fn sidebar_ui(&mut self, ui: &mut egui::Ui) {
        if self.drives.0.elapsed() > Duration::from_secs(5) {
            self.drives = (Instant::now(), fsutil::drives());
        }
        let mut nav: Option<Location> = None;
        let mut unpin: Option<PathBuf> = None;
        let mut new_tab: Option<Location> = None;
        let mut analyze: Option<PathBuf> = None;
        egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(220.0)
            .min_size(150.0)
            .frame(egui::Frame::new().fill(ui.visuals().faint_bg_color).inner_margin(egui::Margin::symmetric(8, 8)))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    let dark = ui.visuals().dark_mode;
                    let current = self.panes[self.active].tab().loc.clone();
                    let ctx = ui.ctx().clone();
                    let mut item = |ui: &mut egui::Ui, tex: Option<egui::TextureHandle>, icon: &str, label: &str, loc: Location| -> egui::Response {
                        let sel = current == loc;
                        let r = ui.add(
                            icon_button(sel, tex.as_ref(), icon, label)
                                .frame_when_inactive(false)
                                .min_size(egui::vec2(ui.available_width(), 26.0)),
                        );
                        if r.clicked() {
                            nav = Some(loc.clone());
                        }
                        if r.middle_clicked() {
                            new_tab = Some(loc);
                        }
                        r
                    };
                    ui.label(RichText::new("SCHNELLZUGRIFF").small().weak());
                    for (icon, label, path) in quick_access() {
                        if let Some(p) = path {
                            let tex = self.icons.by_path(&ctx, &p);
                            item(ui, tex, icon, label, Location::Dir(p));
                        }
                    }
                    if !self.settings.pinned.is_empty() {
                        ui.add_space(8.0);
                        ui.label(RichText::new("ANGEHEFTET").small().weak());
                        for p in self.settings.pinned.clone() {
                            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string_lossy().into_owned());
                            let tex = self.icons.by_path(&ctx, &p).or_else(|| self.icons.folder(&ctx));
                            let r = item(ui, tex, "📌", &name, Location::Dir(p.clone())).on_hover_text(p.to_string_lossy());
                            r.context_menu(|ui| {
                                if ui.button("Lösen").clicked() {
                                    unpin = Some(p.clone());
                                    ui.close();
                                }
                            });
                        }
                    }
                    ui.add_space(8.0);
                    ui.label(RichText::new("DIESER PC").small().weak());
                    let pc = self.icons.by_path(&ctx, Path::new("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"));
                    item(ui, pc, "💻", "Dieser PC", Location::Drives);
                    for d in &self.drives.1 {
                        let letter = d.root.to_string_lossy().trim_end_matches('\\').to_string();
                        let icon = if d.kind == "Netzlaufwerk" { "🖧" } else { "🖴" };
                        let tex = self.icons.by_path(&ctx, &d.root);
                        let r = item(ui, tex, icon, &format!("{} ({letter})", d.label), Location::Dir(d.root.clone()));
                        r.context_menu(|ui| {
                            if ui.button("📊 Speicherbelegung analysieren").clicked() {
                                analyze = Some(d.root.clone());
                                ui.close();
                            }
                        });
                        if d.total > 0 {
                            let used = 1.0 - d.free as f32 / d.total as f32;
                            let fill = if used > 0.9 { Color32::from_rgb(0xD9, 0x48, 0x48) } else if dark { theme::ACCENT } else { theme::ACCENT_LIGHT };
                            ui.horizontal(|ui| {
                                ui.add_space(30.0);
                                ui.add(egui::ProgressBar::new(used).desired_height(4.0).desired_width(ui.available_width() - 4.0).fill(fill));
                            });
                            ui.horizontal(|ui| {
                                ui.add_space(26.0);
                                ui.label(RichText::new(format!("{} frei von {}", format_size(d.free), format_size(d.total))).small().weak());
                            });
                        }
                    }
                });
            });
        if let Some(l) = nav {
            self.navigate(self.active, l);
        }
        if let Some(l) = new_tab {
            self.add_tab(self.active, l);
        }
        if let Some(p) = unpin {
            self.settings.pinned.retain(|x| *x != p);
        }
        if let Some(p) = analyze {
            self.do_action(self.active, Action::AnalyzeUsage(p));
        }
    }

    fn statusbar_ui(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status")
            .frame(egui::Frame::new().fill(ui.visuals().faint_bg_color).inner_margin(egui::Margin::symmetric(10, 3)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let tab = self.panes[self.active].tab();
                    let (n, size) = tab.selection_count();
                    ui.label(format!("{} Elemente", tab.view.len()));
                    if n > 0 {
                        ui.separator();
                        ui.label(format!("{n} ausgewählt ({})", format_size(size)));
                    }
                    if let Some(s) = &tab.search {
                        ui.separator();
                        let dirs = s.handle.scanned_dirs.load(Ordering::Relaxed);
                        if s.done {
                            ui.label(format!("Suche „{}“ fertig: {dirs} Ordner in {:.1} s", s.query, s.started.elapsed().as_secs_f32()));
                        } else {
                            ui.spinner();
                            ui.label(format!("Suche „{}“ … {dirs} Ordner", s.query));
                        }
                    } else if tab.last_load > Duration::ZERO && !tab.loading {
                        ui.separator();
                        ui.label(RichText::new(format!("geladen in {} ms", tab.last_load.as_millis())).weak());
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(d) = tab.loc.fs_dir() {
                            if let Some((free, total)) = fsutil::disk_space(d) {
                                ui.label(format!("{} frei von {}", format_size(free), format_size(total)));
                            }
                        }
                    });
                });
            });
    }

    fn pane_ui(&mut self, ui: &mut egui::Ui, pane: usize) {
        let rect = ui.max_rect();
        self.pane_rects[pane] = rect;
        if ui.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| rect.contains(p))) {
            self.active = pane;
        }
        if let Some(mut view) = self.usage[pane].take() {
            let ua = view.ui(ui, &mut self.icons, pane, self.active == pane && self.dialog.is_none());
            self.usage[pane] = Some(view);
            for a in ua {
                self.usage_action(pane, a);
            }
            return;
        }
        let is_active = self.active == pane;
        let dual = self.settings.dual_pane;
        let mut actions: Vec<Action> = Vec::new();

        // --- Tab-Leiste ---
        ui.horizontal(|ui| {
            let mut close: Option<usize> = None;
            let mut activate: Option<usize> = None;
            egui::ScrollArea::horizontal().id_salt(("tabs", pane)).max_width(ui.available_width() - 30.0).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let n = self.panes[pane].tabs.len();
                    for (i, t) in self.panes[pane].tabs.iter().enumerate() {
                        let sel = i == self.panes[pane].active;
                        let title = t.loc.title();
                        let title = if title.chars().count() > 24 { format!("{}…", title.chars().take(23).collect::<String>()) } else { title };
                        let tex = match &t.loc {
                            Location::Zip { archive, .. } => self.icons.by_ext(ui.ctx(), &archive.to_string_lossy()),
                            Location::Drives => self.icons.by_path(ui.ctx(), Path::new("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}")),
                            Location::Dir(_) => self.icons.folder(ui.ctx()),
                        };
                        let r = ui.add(icon_button(sel, tex.as_ref(), "🗀", &title).min_size(egui::vec2(60.0, 26.0)));
                        if r.clicked() {
                            activate = Some(i);
                        }
                        if r.middle_clicked() && n > 1 {
                            close = Some(i);
                        }
                        r.on_hover_text(t.loc.display());
                        if sel && n > 1 && ui.small_button("🗙").on_hover_text("Tab schließen (Strg+W)").clicked() {
                            close = Some(i);
                        }
                    }
                });
            });
            if ui.small_button("➕").on_hover_text("Neuer Tab").clicked() {
                actions.push(Action::OpenNewTab(self.panes[pane].tab().loc.clone()));
            }
            if let Some(i) = activate {
                self.panes[pane].active = i;
                self.active = pane;
            }
            if let Some(i) = close {
                let p = &mut self.panes[pane];
                p.tabs.remove(i);
                p.active = p.active.min(p.tabs.len() - 1);
            }
        });

        // --- Navigationszeile ---
        ui.horizontal(|ui| {
            let tab = self.panes[pane].tab();
            if ui.add_enabled(!tab.back.is_empty(), egui::Button::new("⬅")).on_hover_text("Zurück (Alt+Pfeil links)").clicked() {
                actions.push(Action::Back);
            }
            if ui.add_enabled(!tab.fwd.is_empty(), egui::Button::new("➡")).on_hover_text("Vor (Alt+Pfeil rechts)").clicked() {
                actions.push(Action::Forward);
            }
            if ui.add_enabled(tab.loc.parent().is_some(), egui::Button::new("⬆")).on_hover_text("Übergeordneter Ordner (Alt+Pfeil hoch)").clicked() {
                actions.push(Action::Up);
            }
            if ui.button("⟳").on_hover_text("Aktualisieren (Strg+R)").clicked() {
                actions.push(Action::Refresh);
            }

            let filter_w = 220.0f32.min(ui.available_width() * 0.35);
            let addr_w = ui.available_width() - filter_w - 12.0;
            let tab = self.panes[pane].tab_mut();
            // Adresszeile: Breadcrumbs, Klick in den freien Bereich → Texteingabe.
            if let Some(edit) = &mut tab.address_edit {
                let id = egui::Id::unique(("addr", pane));
                let r = ui.add(egui::TextEdit::singleline(edit).id(id).desired_width(addr_w));
                if !r.has_focus() && !r.lost_focus() {
                    r.request_focus();
                }
                if r.lost_focus() {
                    let enter = ui.input(|i| i.key_pressed(Key::Enter));
                    let text = edit.clone();
                    tab.address_edit = None;
                    if enter {
                        match Location::parse(&text) {
                            Some(l) => actions.push(Action::Navigate(l)),
                            None => actions.push(Action::Navigate(tab.loc.clone())),
                        }
                    }
                }
            } else {
                let frame = egui::Frame::new()
                    .fill(ui.visuals().extreme_bg_color)
                    .corner_radius(6)
                    .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                    .inner_margin(egui::Margin::symmetric(4, 1));
                let resp = frame
                    .show(ui, |ui| {
                        ui.set_width(addr_w - 10.0);
                        ui.set_height(22.0);
                        egui::ScrollArea::horizontal().id_salt(("crumbs", pane)).stick_to_right(true).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                for (label, loc) in breadcrumbs(&tab.loc) {
                                    if ui.add(egui::Button::new(label).frame_when_inactive(false)).clicked() {
                                        actions.push(Action::Navigate(loc));
                                    }
                                    ui.label(RichText::new(" › ").weak());
                                }
                            });
                        });
                    })
                    .response;
                if resp.interact(Sense::click()).clicked() {
                    tab.address_edit = Some(tab.loc.display());
                }
            }

            // Filter / Suche
            let hint = if tab.search.is_some() { "Suche läuft – Esc beendet" } else { "🔍 Filtern, Enter = Unterordner durchsuchen" };
            let r = ui.add(
                egui::TextEdit::singleline(&mut tab.filter)
                    .id(egui::Id::unique(("filter", pane)))
                    .hint_text(hint)
                    .desired_width(filter_w),
            );
            if r.changed() && tab.search.is_none() {
                let sh = self.settings.show_hidden;
                self.panes[pane].tab_mut().rebuild_view(sh);
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                actions.push(Action::StartSearch);
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                actions.push(Action::ClearSearch);
            }
        });

        // --- Dateiliste ---
        let stroke = if dual && is_active {
            egui::Stroke::new(1.5, if ui.visuals().dark_mode { theme::ACCENT } else { theme::ACCENT_LIGHT })
        } else {
            ui.visuals().widgets.noninteractive.bg_stroke
        };
        egui::Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .stroke(stroke)
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(4, 2))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.table_ui(ui, pane, &mut actions);
            });

        for a in actions {
            self.active = pane;
            self.do_action(pane, a);
        }
    }

    fn table_ui(&mut self, ui: &mut egui::Ui, pane: usize, actions: &mut Vec<Action>) {
        let dark = ui.visuals().dark_mode;
        let in_zip = matches!(self.panes[pane].tab().loc, Location::Zip { .. });
        let is_drives = matches!(self.panes[pane].tab().loc, Location::Drives);
        let has_clip = self.clip.is_some();
        let dual = self.settings.dual_pane;
        let pinned = self.settings.pinned.clone();
        let cmp_res = if self.compare_on { self.compare.as_ref() } else { None };
        let icons = &mut self.icons;
        let tab = self.panes[pane].tab_mut();
        let is_search = tab.search.is_some();

        if tab.loading && tab.entries.is_empty() {
            ui.centered_and_justified(|ui| ui.spinner());
            return;
        }
        if let Some(err) = &tab.error {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(format!("⚠ {err}")).color(Color32::from_rgb(0xE0, 0x5A, 0x5A)));
            });
            return;
        }

        let row_h = 24.0;
        let scroll_to = if tab.scroll_to_cursor { tab.cursor } else { None };
        tab.scroll_to_cursor = false;

        let mut header_click: Option<SortKey> = None;
        let mut clicked: Option<(usize, egui::Modifiers)> = None;
        let mut double: Option<usize> = None;
        let mut ctx_row: Option<usize> = None;
        let mut rename_done: Option<bool> = None;

        // Hintergrund-Klickfläche VOR der Tabelle anlegen: in egui liegt das zuletzt
        // angelegte Element oben. Sonst würde sie alle Klicks auf Zeilen abfangen.
        let bg = ui.interact(ui.max_rect(), egui::Id::unique(("bg", pane)), Sense::click());

        let ui_ctx_owned = ui.ctx().clone();
        let ui_ctx = &ui_ctx_owned;
        let mut builder = TableBuilder::new(ui)
            .id_salt(("table", pane))
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .auto_shrink(false)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().at_least(180.0).clip(true));
        if is_search {
            builder = builder.column(Column::initial(260.0).at_least(80.0).clip(true));
        }
        builder = builder
            .column(Column::initial(if is_drives { 170.0 } else { 90.0 }).at_least(60.0))
            .column(Column::initial(130.0).at_least(60.0).clip(true))
            .column(Column::initial(130.0).at_least(80.0));
        if let Some(r) = scroll_to {
            builder = builder.scroll_to_row(r, None);
        }

        let arrow = |k: SortKey, tab_sort: SortKey, asc: bool| -> &'static str {
            if k == tab_sort { if asc { " ⏶" } else { " ⏷" } } else { "" }
        };
        let (cur_sort, cur_asc) = (tab.sort, tab.asc);

        builder
            .header(row_h, |mut h| {
                h.col(|ui| {
                    if ui.add(egui::Button::new(RichText::new(format!("Name{}", arrow(SortKey::Name, cur_sort, cur_asc))).strong()).frame_when_inactive(false)).clicked() {
                        header_click = Some(SortKey::Name);
                    }
                });
                if is_search {
                    h.col(|ui| {
                        ui.strong("Ordner");
                    });
                }
                h.col(|ui| {
                    let t = if is_drives { "Speicher" } else { "Größe" };
                    if ui.add(egui::Button::new(RichText::new(format!("{t}{}", arrow(SortKey::Size, cur_sort, cur_asc))).strong()).frame_when_inactive(false)).clicked() {
                        header_click = Some(SortKey::Size);
                    }
                });
                h.col(|ui| {
                    if ui.add(egui::Button::new(RichText::new(format!("Typ{}", arrow(SortKey::Type, cur_sort, cur_asc))).strong()).frame_when_inactive(false)).clicked() {
                        header_click = Some(SortKey::Type);
                    }
                });
                h.col(|ui| {
                    if ui.add(egui::Button::new(RichText::new(format!("Geändert{}", arrow(SortKey::Modified, cur_sort, cur_asc))).strong()).frame_when_inactive(false)).clicked() {
                        header_click = Some(SortKey::Modified);
                    }
                });
            })
            .body(|body| {
                body.rows(row_h, tab.view.len(), |mut row| {
                    let r = row.index();
                    let i = tab.view[r];
                    let selected = tab.selected[i];
                    row.set_selected(selected);
                    let e = &tab.entries[i];
                    let ext = e.extension_lower();
                    let color = if e.is_dir { theme::folder_color(dark) } else { theme::file_color(&ext, dark) };
                    let icon = if is_drives { "🖴" } else if !e.is_dir && fsutil::is_zip(&e.name) { "📦" } else { theme::icon_for(e.is_dir, &ext) };
                    let is_cursor = tab.cursor == Some(r);
                    let tex = icons.for_entry(ui_ctx, e, in_zip, is_drives);
                    let cmp_full = cmp_res.and_then(|c| c.state(pane, &crate::compare::key(&e.name)));
                    let cmp = cmp_full.map(|x| x.0);
                    let cmp_deep = cmp_full.and_then(|x| x.1);
                    let cmp_color = cmp.and_then(|c| c.color(dark));
                    // Hintergrund der Zelle leicht einfärben.
                    let tint = |ui: &egui::Ui| {
                        if let Some(c) = cmp_color {
                            ui.painter().rect_filled(ui.max_rect().expand2(egui::vec2(4.0, 1.0)), 0.0, c.gamma_multiply(if dark { 0.16 } else { 0.13 }));
                        }
                    };

                    row.col(|ui| {
                        tint(ui);
                        if let Some(c) = cmp_color {
                            // Farbiger Streifen am linken Rand.
                            let r = ui.max_rect();
                            ui.painter().rect_filled(egui::Rect::from_min_size(egui::pos2(r.left() - 4.0, r.top()), egui::vec2(3.0, r.height())), 1.0, c);
                        }
                        match &tex {
                            Some(t) => {
                                ui.add(icon_image(t));
                            }
                            None => {
                                ui.label(RichText::new(icon).color(color).size(15.0));
                            }
                        }
                        if let Some((ri, buf, first)) = &mut tab.rename {
                            if *ri == i {
                                let resp = ui.add(egui::TextEdit::singleline(buf).desired_width(f32::INFINITY));
                                if *first {
                                    resp.request_focus();
                                    // Name ohne Endung vorauswählen.
                                    let end = if e.is_dir { buf.chars().count() } else { buf.rfind('.').map(|p| buf[..p].chars().count()).unwrap_or(buf.chars().count()) };
                                    if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), resp.id) {
                                        state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                            egui::text::CCursor::new(0),
                                            egui::text::CCursor::new(end),
                                        )));
                                        state.store(ui.ctx(), resp.id);
                                    }
                                    *first = false;
                                }
                                if resp.lost_focus() {
                                    rename_done = Some(!ui.input(|i| i.key_pressed(Key::Escape)));
                                }
                                return;
                            }
                        }
                        let mut text = RichText::new(&e.name);
                        if e.hidden || matches!(cmp, Some(crate::compare::CmpState::Same)) {
                            text = text.weak();
                        }
                        if let Some(c) = cmp_color {
                            text = text.color(c);
                        }
                        if is_cursor {
                            text = text.underline();
                        }
                        ui.add(egui::Label::new(text).selectable(false).truncate());
                    });
                    if is_search {
                        row.col(|ui| {
                            ui.add(egui::Label::new(RichText::new(&e.parent_str).weak()).selectable(false).truncate());
                        });
                    }
                    row.col(|ui| {
                        tint(ui);
                        if is_drives {
                            if let Some(free) = e.free {
                                let used = if e.size > 0 { 1.0 - free as f32 / e.size as f32 } else { 0.0 };
                                ui.add(egui::ProgressBar::new(used).desired_width(60.0).desired_height(6.0));
                                ui.label(RichText::new(format!("{} / {}", format_size(free), format_size(e.size))).small());
                            }
                        } else if !e.is_dir {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add(egui::Label::new(format_size(e.size)).selectable(false));
                            });
                        }
                    });
                    row.col(|ui| {
                        tint(ui);
                        use crate::compare::CmpState as S;
                        match cmp {
                            Some(S::DirDiffers) => {
                                let text = cmp_deep.map(|d| d.describe(pane)).unwrap_or_else(|| S::DirDiffers.label().into());
                                ui.add(egui::Label::new(RichText::new(&text).color(cmp_color.unwrap_or_default())).selectable(false).truncate())
                                    .on_hover_text(text);
                            }
                            Some(c @ (S::DirBoth | S::DirSame)) => {
                                ui.add(egui::Label::new(RichText::new(c.label()).weak().italics()).selectable(false).truncate());
                            }
                            Some(c) if c.color(dark).is_some() => {
                                ui.add(egui::Label::new(RichText::new(c.label()).color(cmp_color.unwrap_or_default())).selectable(false).truncate());
                            }
                            _ => {
                                ui.add(egui::Label::new(RichText::new(&e.type_str).weak()).selectable(false).truncate());
                            }
                        }
                    });
                    row.col(|ui| {
                        tint(ui);
                        ui.add(egui::Label::new(RichText::new(&e.modified_str).weak()).selectable(false));
                    });

                    let resp = row.response();
                    if resp.clicked() {
                        clicked = Some((r, crate::usage::click_modifiers(&resp.ctx)));
                    }
                    if resp.double_clicked() {
                        double = Some(r);
                    }
                    if resp.secondary_clicked() {
                        ctx_row = Some(r);
                    }
                    let e_path = e.path.clone();
                    let e_is_dir = e.is_dir;
                    let e_is_zip = fsutil::is_zip(&e.name);
                    resp.context_menu(|ui| {
                        ui.set_min_width(220.0);
                        if ui.button("Öffnen").clicked() {
                            actions.push(Action::OpenEntry(r));
                            ui.close();
                        }
                        if e_is_dir && !in_zip {
                            if ui.button("In neuem Tab öffnen").clicked() {
                                actions.push(Action::OpenNewTab(Location::Dir(e_path.clone())));
                                ui.close();
                            }
                            if ui.button("In anderer Spalte öffnen").clicked() {
                                actions.push(Action::OpenOtherPane(Location::Dir(e_path.clone())));
                                ui.close();
                            }
                        }
                        if !e_is_dir && !in_zip && ui.button("Öffnen mit …").clicked() {
                            actions.push(Action::OpenWith(e_path.clone()));
                            ui.close();
                        }
                        if e_is_zip && !in_zip && ui.button("📦 Hier entpacken").clicked() {
                            actions.push(Action::ExtractHere);
                            ui.close();
                        }
                        ui.separator();
                        if !is_drives {
                            if !in_zip && ui.button("Ausschneiden\tStrg+X").clicked() {
                                actions.push(Action::Cut);
                                ui.close();
                            }
                            if ui.button("Kopieren\tStrg+C").clicked() {
                                actions.push(Action::Copy);
                                ui.close();
                            }
                        }
                        if !in_zip && !is_drives && has_clip && ui.button("Einfügen\tStrg+V").clicked() {
                            actions.push(Action::Paste);
                            ui.close();
                        }
                        if dual && !is_drives {
                            if ui.button("In andere Spalte kopieren\tF5").clicked() {
                                actions.push(Action::CopyToOther);
                                ui.close();
                            }
                            if !in_zip && ui.button("In andere Spalte verschieben\tF6").clicked() {
                                actions.push(Action::MoveToOther);
                                ui.close();
                            }
                        }
                        ui.separator();
                        if !in_zip && !is_drives {
                            if ui.button("Umbenennen\tF2").clicked() {
                                actions.push(Action::StartRename);
                                ui.close();
                            }
                            if ui.button("Löschen (Papierkorb)\tEntf").clicked() {
                                actions.push(Action::Delete(false));
                                ui.close();
                            }
                            if ui.button("Endgültig löschen\tUmschalt+Entf").clicked() {
                                actions.push(Action::Delete(true));
                                ui.close();
                            }
                            ui.separator();
                        }
                        if ui.button("Pfad kopieren").clicked() {
                            actions.push(Action::CopyPath);
                            ui.close();
                        }
                        if e_is_dir && !in_zip {
                            if pinned.contains(&e_path) {
                                if ui.button("📌 Von Seitenleiste lösen").clicked() {
                                    actions.push(Action::Unpin(e_path.clone()));
                                    ui.close();
                                }
                            } else if ui.button("📌 An Seitenleiste anheften").clicked() {
                                actions.push(Action::Pin(e_path.clone()));
                                ui.close();
                            }
                            if ui.button("Terminal hier öffnen").clicked() {
                                actions.push(Action::Terminal(e_path.clone()));
                                ui.close();
                            }
                        }
                        if e_is_dir && !in_zip && ui.button("📊 Speicherbelegung analysieren").clicked() {
                            actions.push(Action::AnalyzeUsage(e_path.clone()));
                            ui.close();
                        }
                        if !in_zip && ui.button("Eigenschaften").clicked() {
                            actions.push(Action::Properties(e_path.clone()));
                            ui.close();
                        }
                    });
                });
            });

        // Leerer Bereich: Kontextmenü für den Ordner selbst.
        if let Some(dir) = tab.loc.fs_dir().map(Path::to_path_buf) {
            bg.context_menu(|ui| {
                if ui.button("Einfügen\tStrg+V").clicked() {
                    actions.push(Action::Paste);
                    ui.close();
                }
                if ui.button("Neuer Ordner\tF7").clicked() {
                    actions.push(Action::NewFolder);
                    ui.close();
                }
                if ui.button("Aktualisieren\tStrg+R").clicked() {
                    actions.push(Action::Refresh);
                    ui.close();
                }
                if ui.button("Alles auswählen\tStrg+A").clicked() {
                    actions.push(Action::SelectAll);
                    ui.close();
                }
                ui.separator();
                if ui.button("Terminal hier öffnen").clicked() {
                    actions.push(Action::Terminal(dir.clone()));
                    ui.close();
                }
                if ui.button("📌 Ordner anheften").clicked() {
                    actions.push(Action::Pin(dir.clone()));
                    ui.close();
                }
                if ui.button("📊 Speicherbelegung analysieren").clicked() {
                    actions.push(Action::AnalyzeUsage(dir.clone()));
                    ui.close();
                }
                if ui.button("Eigenschaften").clicked() {
                    actions.push(Action::Properties(dir.clone()));
                    ui.close();
                }
            });
        }
        if bg.clicked() && clicked.is_none() {
            tab.selected.iter_mut().for_each(|s| *s = false);
        }

        if let Some(k) = header_click {
            if tab.sort == k {
                tab.asc = !tab.asc;
            } else {
                tab.sort = k;
                tab.asc = true;
            }
            tab.sort_entries();
            let sh = self.settings.show_hidden;
            tab.rebuild_view(sh);
        }
        if let Some((r, m)) = clicked {
            tab.set_cursor(r, m.shift, m.command);
        }
        if let Some(r) = ctx_row {
            let i = tab.view[r];
            if !tab.selected[i] {
                tab.set_cursor(r, false, false);
            } else {
                tab.cursor = Some(r);
            }
        }
        if let Some(r) = double {
            actions.push(Action::OpenEntry(r));
        }
        match rename_done {
            Some(true) => actions.push(Action::CommitRename),
            Some(false) => tab.rename = None,
            None => {}
        }
    }

    fn jobs_ui(&mut self, ui: &mut egui::Ui) {
        // Fertige Aufträge: sichtbare Ordner einmal aktualisieren.
        let newly_done: Vec<u64> = self
            .jobs
            .iter()
            .filter(|j| j.is_finished() && !self.jobs_finished_seen.contains(&j.id))
            .map(|j| j.id)
            .collect();
        if !newly_done.is_empty() {
            self.jobs_finished_seen.extend(newly_done);
            self.refresh_visible();
        }
        if self.jobs.is_empty() {
            return;
        }
        let mut remove: Vec<u64> = Vec::new();
        egui::Panel::bottom("jobs")
            .resizable(false)
            .frame(egui::Frame::new().fill(ui.visuals().window_fill).inner_margin(egui::Margin::symmetric(10, 6)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Vorgänge");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.jobs.iter().any(|j| j.is_finished()) && ui.small_button("Erledigte entfernen").clicked() {
                            remove.extend(self.jobs.iter().filter(|j| j.is_finished() && j.errors.lock().unwrap().is_empty()).map(|j| j.id));
                        }
                    });
                });
                egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                    for job in &self.jobs {
                        let total = job.total_bytes.load(Ordering::Relaxed);
                        let done = job.done_bytes.load(Ordering::Relaxed);
                        let files_total = job.total_files.load(Ordering::Relaxed);
                        let files_done = job.done_files.load(Ordering::Relaxed);
                        let phase = job.phase();
                        let elapsed = job.elapsed();

                        // Geglättete Geschwindigkeit.
                        let entry = self.job_speed.entry(job.id).or_insert((Instant::now(), done, 0.0));
                        let dt = entry.0.elapsed().as_secs_f64();
                        if dt >= 0.5 {
                            let inst = (done.saturating_sub(entry.1)) as f64 / dt;
                            entry.2 = if entry.2 == 0.0 { inst } else { entry.2 * 0.6 + inst * 0.4 };
                            *entry = (Instant::now(), done, entry.2);
                        }
                        let speed = if phase == Phase::Done { done as f64 / elapsed.as_secs_f64().max(0.001) } else { entry.2 };

                        let frac = if total > 0 {
                            done as f32 / total as f32
                        } else if files_total > 0 {
                            files_done as f32 / files_total as f32
                        } else if phase == Phase::Done {
                            1.0
                        } else {
                            0.0
                        };
                        ui.horizontal(|ui| {
                            let (icon, col) = match &phase {
                                Phase::Done if job.errors.lock().unwrap().is_empty() => ("✔", Color32::from_rgb(0x4C, 0xB0, 0x6A)),
                                Phase::Done => ("⚠", Color32::from_rgb(0xE0, 0xA0, 0x30)),
                                Phase::Cancelled => ("✖", Color32::GRAY),
                                _ => ("⏵", if ui.visuals().dark_mode { theme::ACCENT } else { theme::ACCENT_LIGHT }),
                            };
                            ui.label(RichText::new(icon).color(col));
                            ui.add(egui::Label::new(&job.title).truncate());
                        });
                        ui.horizontal(|ui| {
                            let paused = job.pause.load(Ordering::Relaxed);
                            let text = match &phase {
                                Phase::Scanning => format!("Ermittle Dateien … {files_total}"),
                                Phase::AwaitConflict(n) => format!("{n} Konflikt(e) – Entscheidung nötig"),
                                Phase::Cancelled => "Abgebrochen".into(),
                                Phase::Done => {
                                    let skipped = job.skipped.load(Ordering::Relaxed);
                                    let mut s = if matches!(job.kind, JobKind::Delete | JobKind::Recycle) {
                                        // Beim Löschen gibt es keine übertragenen Bytes.
                                        format!("Fertig: {files_done} Element(e) in {}", fmt_duration(elapsed))
                                    } else {
                                        format!("Fertig: {files_done} Dateien, {} in {}", format_size(done), fmt_duration(elapsed))
                                    };
                                    if total > 0 {
                                        s.push_str(&format!(" – Ø {}/s", format_size(speed as u64)));
                                    }
                                    if skipped > 0 {
                                        s.push_str(&format!(" – {skipped} übersprungen"));
                                    }
                                    s
                                }
                                Phase::Running => {
                                    let eta = if speed > 1.0 && total > done { fmt_duration(Duration::from_secs_f64((total - done) as f64 / speed)) } else { "–".into() };
                                    format!(
                                        "{:.0} % – {} von {} – {files_done}/{files_total} Dateien – {}/s – noch {eta}{}",
                                        frac * 100.0,
                                        format_size(done),
                                        format_size(total),
                                        format_size(speed as u64),
                                        if paused { " – PAUSIERT" } else { "" }
                                    )
                                }
                            };
                            let w = (ui.available_width() - 170.0).max(100.0);
                            ui.add(egui::ProgressBar::new(frac).desired_width(w).text(text).animate(phase == Phase::Running && !paused));
                            if job.is_finished() {
                                if ui.small_button("🗙").on_hover_text("Entfernen").clicked() {
                                    remove.push(job.id);
                                }
                                if let Some(d) = &job.dest {
                                    if ui.small_button("Ziel öffnen").clicked() {
                                        let _ = open::that_detached(d);
                                    }
                                }
                            } else {
                                if ui.small_button(if paused { "⏵ Weiter" } else { "⏸ Pause" }).clicked() {
                                    job.pause.store(!paused, Ordering::Relaxed);
                                }
                                if ui.small_button("⏹ Abbrechen").clicked() {
                                    job.request_cancel();
                                }
                            }
                        });
                        if !matches!(phase, Phase::Done | Phase::Cancelled) {
                            let cur = job.current.lock().unwrap().clone();
                            if !cur.is_empty() {
                                ui.add(egui::Label::new(RichText::new(cur).small().weak()).truncate());
                            }
                        }
                        let errors = job.errors.lock().unwrap();
                        if !errors.is_empty() {
                            egui::CollapsingHeader::new(RichText::new(format!("{} Fehler", errors.len())).color(Color32::from_rgb(0xE0, 0x5A, 0x5A)))
                                .id_salt(("err", job.id))
                                .show(ui, |ui| {
                                    for e in errors.iter().take(200) {
                                        ui.label(RichText::new(e).small());
                                    }
                                });
                        }
                        ui.add_space(4.0);
                    }
                });
            });
        self.jobs.retain(|j| !remove.contains(&j.id));
    }

    fn dialogs_ui(&mut self, ctx: &egui::Context) {
        // Konflikt-Dialog eines laufenden Auftrags.
        if let Some(job) = self.jobs.iter().find(|j| matches!(j.phase(), Phase::AwaitConflict(_))).cloned() {
            let Phase::AwaitConflict(n) = job.phase() else { return };
            egui::Modal::new(egui::Id::unique(("conflict", job.id))).show(ctx, |ui| {
                ui.set_width(440.0);
                ui.heading("Dateien existieren bereits");
                ui.add_space(4.0);
                ui.label(format!("{n} Datei(en) sind im Ziel bereits vorhanden.\n{}", job.title));
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Alle ersetzen").clicked() {
                        job.decide(Some(ConflictPolicy::Overwrite));
                    }
                    if ui.button("Nur ältere ersetzen").clicked() {
                        job.decide(Some(ConflictPolicy::OverwriteOlder));
                    }
                    if ui.button("Überspringen").clicked() {
                        job.decide(Some(ConflictPolicy::Skip));
                    }
                    if ui.button("Beide behalten").clicked() {
                        job.decide(Some(ConflictPolicy::KeepBoth));
                    }
                    if ui.button("Abbrechen").clicked() {
                        job.decide(None);
                    }
                });
            });
            return;
        }

        let mut close = false;
        let mut run: Option<Box<dyn FnOnce(&mut ExplorerApp)>> = None;
        // Der Klick, der einen Dialog öffnet, darf ihn nicht gleich als
        // „Klick daneben“ wieder schließen.
        self.dialog_frames = if self.dialog.is_some() { self.dialog_frames.saturating_add(1) } else { 0 };
        let can_close = self.dialog_frames > 1;
        match &mut self.dialog {
            Some(Dialog::ConfirmDelete { paths, permanent }) => {
                let permanent = *permanent;
                let paths_c = paths.clone();
                let r = egui::Modal::new(egui::Id::unique("confirm_delete")).show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.heading(if permanent { "Endgültig löschen?" } else { "In den Papierkorb verschieben?" });
                    ui.add_space(4.0);
                    if paths_c.len() == 1 {
                        ui.label(paths_c[0].to_string_lossy());
                    } else {
                        ui.label(format!("{} Elemente", paths_c.len()));
                    }
                    if permanent {
                        ui.label(RichText::new("Dieser Vorgang kann nicht rückgängig gemacht werden.").color(Color32::from_rgb(0xE0, 0x5A, 0x5A)));
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let yes = ui.button(if permanent { "Endgültig löschen" } else { "Löschen" });
                        if yes.clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                            let p = paths_c.clone();
                            run = Some(Box::new(move |app: &mut ExplorerApp| app.start_delete(p, permanent)));
                            close = true;
                        }
                        if ui.button("Abbrechen").clicked() {
                            close = true;
                        }
                    });
                });
                if r.should_close() && can_close {
                    close = true;
                }
            }
            Some(Dialog::NewFolder { pane, name }) => {
                let pane = *pane;
                let r = egui::Modal::new(egui::Id::unique("new_folder")).show(ctx, |ui| {
                    ui.set_width(360.0);
                    ui.heading("Neuer Ordner");
                    let te = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
                    te.request_focus();
                    let enter = ui.input(|i| i.key_pressed(Key::Enter));
                    ui.horizontal(|ui| {
                        if ui.button("Anlegen").clicked() || enter {
                            let n = name.trim().to_string();
                            run = Some(Box::new(move |app: &mut ExplorerApp| {
                                if let Some(dir) = app.panes[pane].tab().loc.fs_dir().map(Path::to_path_buf) {
                                    let p = dir.join(&n);
                                    match std::fs::create_dir(&p) {
                                        Ok(()) => {
                                            let t = app.panes[pane].active;
                                            app.panes[pane].tabs[t].keep_selection = Some((HashSet::from([n.clone()]), Some(n)));
                                            app.load(pane, t);
                                        }
                                        Err(e) => app.toast(format!("Ordner anlegen fehlgeschlagen: {e}")),
                                    }
                                }
                            }));
                            close = true;
                        }
                        if ui.button("Abbrechen").clicked() {
                            close = true;
                        }
                    });
                });
                if r.should_close() && can_close {
                    close = true;
                }
            }
            Some(Dialog::About) => {
                let r = egui::Modal::new(egui::Id::unique("about")).show(ctx, |ui| {
                    ui.set_width(400.0);
                    ui.horizontal(|ui| {
                        if let Some(logo) = &self.logo {
                            ui.add(egui::Image::new(egui::load::SizedTexture::new(logo.id(), egui::vec2(48.0, 48.0))));
                        }
                        ui.heading(RichText::new("Ferrox").size(26.0).strong());
                    });
                    ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
                    ui.horizontal_wrapped(|ui| {
                        use crate::update::State as U;
                        let st = self.updater.state();
                        if ui.add_enabled(!self.updater.busy(), egui::Button::new("🔄 Nach Updates suchen")).clicked() {
                            self.updater.check(ctx, true);
                            self.update_prompted = false;
                        }
                        match st {
                            U::Checking => {
                                ui.spinner();
                                ui.label("Suche …");
                            }
                            U::UpToDate => {
                                ui.label(RichText::new("✔ Ferrox ist aktuell").color(theme::GREEN));
                            }
                            U::Available(r) | U::Downloading(r) => {
                                if ui.link(format!("Version {} verfügbar", r.version)).clicked() {
                                    run = Some(Box::new(|a: &mut ExplorerApp| a.dialog = Some(Dialog::Update)));
                                }
                            }
                            U::Failed(e) => {
                                ui.label(RichText::new(e).small().color(theme::RED));
                            }
                            U::Installed(_) | U::Idle => {}
                        }
                    });
                    if ui.checkbox(&mut self.settings.check_updates, "Beim Start nach Updates suchen").changed() && self.settings.check_updates {
                        self.settings.skipped_version.clear();
                    }
                    ui.hyperlink_to("Projektseite auf GitHub", format!("https://github.com/{}", crate::update::REPO));
                    ui.add_space(6.0);
                    ui.label("Schneller Dateimanager in Rust für Windows 10/11 und Windows Server 2016 bis 2025.");
                    ui.label(if settings::is_portable() { "Modus: Portable (Einstellungen im Ordner „data“ neben der EXE)" } else { "Modus: Installiert (Einstellungen unter %APPDATA%)" });
                    ui.horizontal_wrapped(|ui| {
                        if crate::elevate::is_admin() {
                            ui.label("Rechte: Administrator");
                        } else {
                            ui.label("Rechte: Standardbenutzer");
                            if ui.small_button("🛡 Als Administrator neu starten").clicked() {
                                run = Some(Box::new(|a: &mut ExplorerApp| a.restart_elevated()));
                            }
                        }
                    });
                    ui.checkbox(&mut self.settings.ask_admin, "Beim Start ohne Adminrechte nachfragen");
                    ui.add_space(6.0);
                    ui.label(RichText::new("Tastenkürzel").strong());
                    ui.label("Strg+T/W Tab öffnen/schließen · Strg+L Adresse · Strg+F Filter\nF2 Umbenennen · F7 Neuer Ordner · Entf Papierkorb\nF5/F6 Kopieren/Verschieben in andere Spalte · Tab Spalte wechseln\nAlt+Pfeiltasten Navigieren · Rücktaste Übergeordneter Ordner");
                    ui.add_space(8.0);
                    if ui.button("Schließen").clicked() {
                        close = true;
                    }
                });
                if r.should_close() && can_close {
                    close = true;
                }
            }
            Some(Dialog::AskAdmin { dont_ask }) => {
                let mut restart = false;
                let r = egui::Modal::new(egui::Id::unique("ask_admin")).show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.heading("🛡 Als Administrator starten?");
                    ui.add_space(4.0);
                    ui.label("Ferrox läuft ohne Administratorrechte. Dann sind manche Vorgänge nicht möglich, z. B.:");
                    ui.label("• Kopieren, Löschen und Umbenennen in Systemordnern (Windows, Programme, andere Benutzer)\n• Ordner ohne Zugriff in der Speicheranalyse und Windows-Update-Reste bereinigen\n• Updates einspielen, wenn Ferrox unter „Programme“ liegt");
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Hinweis: Als Administrator lassen sich keine Dateien aus dem normalen Explorer in Ferrox ziehen – das verhindert Windows.")
                            .small()
                            .weak(),
                    );
                    ui.add_space(6.0);
                    ui.checkbox(dont_ask, "Nicht mehr fragen (in ℹ wieder einschaltbar)");
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button(RichText::new("🛡 Als Administrator neu starten").strong()).clicked() {
                            restart = true;
                            close = true;
                        }
                        if ui.button("Ohne Adminrechte fortfahren").clicked() {
                            close = true;
                        }
                    });
                });
                if r.should_close() && can_close {
                    close = true;
                }
                if close && *dont_ask {
                    self.settings.ask_admin = false;
                }
                if restart {
                    run = Some(Box::new(|a: &mut ExplorerApp| a.restart_elevated()));
                }
            }
            Some(Dialog::Update) => {
                use crate::update::State as U;
                let st = self.updater.state();
                let jobs_running = self.jobs.iter().any(|j| !j.is_finished());
                let r = egui::Modal::new(egui::Id::unique("update")).show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.horizontal(|ui| {
                        if let Some(logo) = &self.logo {
                            ui.add(egui::Image::new(egui::load::SizedTexture::new(logo.id(), egui::vec2(32.0, 32.0))));
                        }
                        ui.heading("Update verfügbar");
                    });
                    match &st {
                        U::Available(rel) | U::Downloading(rel) => {
                            ui.label(format!(
                                "Ferrox {} ist erschienen – installiert ist {}.",
                                rel.version,
                                crate::update::current_version()
                            ));
                            ui.hyperlink_to("Details auf GitHub", &rel.page);
                            if !rel.notes.is_empty() {
                                ui.add_space(6.0);
                                ui.label(RichText::new("Neu in dieser Version").strong());
                                egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                                    ui.label(rel.notes.replace("\r\n", "\n"));
                                });
                            }
                            ui.add_space(8.0);
                            if let U::Downloading(_) = st {
                                let done = self.updater.done.load(Ordering::Relaxed);
                                let total = self.updater.total.load(Ordering::Relaxed).max(1);
                                ui.add(
                                    egui::ProgressBar::new(done as f32 / total as f32)
                                        .text(format!("Lade herunter … {} von {}", format_size(done), format_size(total))),
                                );
                            } else {
                                if jobs_running {
                                    ui.label(RichText::new("Bitte warten, bis die laufenden Kopier- und Löschvorgänge fertig sind.").color(theme::YELLOW));
                                }
                                ui.horizontal_wrapped(|ui| {
                                    let b = egui::Button::new(RichText::new("⬆ Installieren und neu starten").strong());
                                    if ui.add_enabled(!jobs_running, b).on_hover_text(format!("Lädt Ferrox.exe ({}) und ersetzt diese Version", format_size(rel.asset_size))).clicked() {
                                        self.updater.install(ctx, rel.clone());
                                    }
                                    if ui.button("Später").clicked() {
                                        close = true;
                                    }
                                    if ui.button("Diese Version überspringen").clicked() {
                                        self.settings.skipped_version = rel.version.clone();
                                        close = true;
                                    }
                                });
                            }
                        }
                        U::Failed(e) => {
                            ui.label(RichText::new(e).color(theme::RED));
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui.button("Download-Seite öffnen").clicked() {
                                    let _ = open::that(crate::update::releases_page());
                                }
                                if ui.button("Schließen").clicked() {
                                    self.updater.reset();
                                    close = true;
                                }
                            });
                        }
                        U::Installed(v) => {
                            ui.label(format!("Version {v} ist installiert. Ferrox startet neu …"));
                        }
                        _ => {
                            close = true;
                        }
                    }
                });
                // Während des Downloads nicht wegklicken.
                if r.should_close() && can_close && !matches!(st, U::Downloading(_) | U::Installed(_)) {
                    close = true;
                }
            }
            None => {}
        }
        if close {
            self.dialog = None;
        }
        if let Some(f) = run {
            f(self);
        }
    }

    /// Ferrox per UAC als Administrator neu starten und dieses Fenster schließen.
    fn restart_elevated(&mut self) {
        if self.jobs.iter().any(|j| !j.is_finished()) {
            self.toast("Bitte warten, bis die laufenden Vorgänge fertig sind");
            return;
        }
        match crate::elevate::restart_as_admin() {
            Ok(()) => self.ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Err(e) => self.toast(e),
        }
    }

    /// Ergebnis der Update-Prüfung auswerten: Dialog anbieten bzw. neu starten.
    fn update_tick(&mut self, ctx: &egui::Context) {
        use crate::update::State as U;
        match self.updater.state() {
            U::Available(r) if !self.update_prompted => {
                let manual = self.updater.manual.load(Ordering::SeqCst);
                // Nur für automatische Tests in Debug-Builds: ohne Klick installieren.
                if cfg!(debug_assertions) && std::env::var("FERROX_UPDATE_AUTOINSTALL").is_ok() {
                    self.update_prompted = true;
                    self.updater.install(ctx, r);
                    return;
                }
                if manual || r.version != self.settings.skipped_version {
                    if matches!(self.dialog, None | Some(Dialog::About)) {
                        self.update_prompted = true;
                        self.dialog = Some(Dialog::Update);
                        self.dialog_frames = 0;
                    }
                } else {
                    self.update_prompted = true;
                }
            }
            U::Installed(v) if !self.restarting => {
                // Neu starten: Der neue Prozess wartet, bis dieser beendet ist
                // und seine Einstellungen gespeichert hat.
                self.restarting = true;
                self.dialog = None;
                if crate::update::restart() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    self.toast(format!("Version {v} installiert – bitte Ferrox neu starten"));
                }
            }
            _ => {}
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        egui::Window::new("Einstellungen")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                egui::Grid::new("settings_grid").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                    ui.label("Design");
                    ui.horizontal(|ui| {
                        for (m, l) in [(ThemeMode::System, "System"), (ThemeMode::Dark, "Dunkel"), (ThemeMode::Light, "Hell")] {
                            if ui.selectable_label(self.settings.theme == m, l).clicked() {
                                self.settings.theme = m;
                                apply_theme_mode(ctx, m);
                            }
                        }
                    });
                    ui.end_row();
                    ui.label("Parallele Kopier-Threads");
                    ui.add(egui::Slider::new(&mut self.settings.copy_threads, 1..=32))
                        .on_hover_text("Für viele kleine Dateien. SSD/Netzwerk: 8–16, einzelne HDD: 1–2.");
                    ui.end_row();
                    ui.label("Große Dateien ab (MiB)");
                    ui.add(egui::Slider::new(&mut self.settings.large_file_mib, 4..=1024).logarithmic(true))
                        .on_hover_text("Ab dieser Größe wird ungepuffert und nacheinander kopiert.");
                    ui.end_row();
                    ui.label("Löschen bestätigen");
                    ui.checkbox(&mut self.settings.confirm_delete, "");
                    ui.end_row();
                    ui.label("Versteckte Dateien");
                    ui.checkbox(&mut self.settings.show_hidden, "");
                    ui.end_row();
                    ui.label("Updates");
                    ui.checkbox(&mut self.settings.check_updates, "Beim Start suchen");
                    ui.end_row();
                    ui.label("Datenablage");
                    ui.label(match settings::portable_data_dir() {
                        Some(d) => format!("Portable: {}", d.display()),
                        None => "%APPDATA%\\Ferrox".into(),
                    });
                    ui.end_row();
                });
            });
        self.show_settings = open;
    }

    fn toast_ui(&mut self, ctx: &egui::Context) {
        if let Some((msg, at)) = &self.toast {
            if at.elapsed() > Duration::from_secs(3) {
                self.toast = None;
                return;
            }
            egui::Area::new(egui::Id::unique("toast"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -48.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).inner_margin(egui::Margin::symmetric(14, 8)).show(ui, |ui| {
                        ui.label(msg.as_str());
                    });
                });
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

fn breadcrumbs(loc: &Location) -> Vec<(String, Location)> {
    let mut out = vec![("💻".to_string(), Location::Drives)];
    let dir_crumbs = |p: &Path, out: &mut Vec<(String, Location)>| {
        if let Some(server) = fsutil::unc_server(p) {
            out.push((format!(r"\\{server}"), Location::Dir(PathBuf::from(format!(r"\\{server}")))));
            return;
        }
        let mut acc = PathBuf::new();
        for comp in p.components() {
            acc.push(comp);
            // UNC: Server und Freigabe als getrennte Stationen anzeigen.
            if let std::path::Component::Prefix(pr) = comp {
                if let std::path::Prefix::UNC(server, share) | std::path::Prefix::VerbatimUNC(server, share) = pr.kind() {
                    let server = server.to_string_lossy();
                    out.push((format!(r"\\{server}"), Location::Dir(PathBuf::from(format!(r"\\{server}")))));
                    let mut root = acc.clone();
                    root.push("\\");
                    out.push((share.to_string_lossy().into_owned(), Location::Dir(root)));
                    continue;
                }
            }
            let label = match comp {
                std::path::Component::Prefix(pr) => pr.as_os_str().to_string_lossy().into_owned(),
                std::path::Component::RootDir => continue,
                other => other.as_os_str().to_string_lossy().into_owned(),
            };
            let mut target = acc.clone();
            if matches!(comp, std::path::Component::Prefix(_)) {
                target.push("\\");
            }
            out.push((label, Location::Dir(target)));
        }
    };
    match loc {
        Location::Drives => {}
        Location::Dir(p) => dir_crumbs(p, &mut out),
        Location::Zip { archive, inner } => {
            dir_crumbs(archive, &mut out);
            if let Some(last) = out.last_mut() {
                last.0 = format!("📦 {}", last.0);
                last.1 = Location::Zip { archive: archive.clone(), inner: String::new() };
            }
            let mut acc = String::new();
            for part in inner.split('/').filter(|s| !s.is_empty()) {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(part);
                out.push((part.to_string(), Location::Zip { archive: archive.clone(), inner: acc.clone() }));
            }
        }
    }
    out
}
