use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Liegt neben der EXE eine Datei `portable.txt`, läuft Ferrox im
/// Portable-Modus: alle Einstellungen landen im Unterordner `data` neben der EXE
/// statt in %APPDATA%.
pub fn portable_data_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    if dir.join("portable.txt").exists() {
        Some(dir.join("data"))
    } else {
        None
    }
}

pub fn is_portable() -> bool {
    portable_data_dir().is_some()
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThemeMode {
    System,
    Dark,
    Light,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Size,
    Type,
    Modified,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeMode,
    pub show_hidden: bool,
    pub dual_pane: bool,
    pub pinned: Vec<PathBuf>,
    /// Anzahl paralleler Kopier-Threads für kleine Dateien.
    pub copy_threads: usize,
    /// Ab dieser Größe (MiB) wird ungepuffert und sequenziell kopiert.
    pub large_file_mib: u64,
    pub confirm_delete: bool,
    pub left_tabs: Vec<PathBuf>,
    pub right_tabs: Vec<PathBuf>,
    pub sidebar_visible: bool,
    /// Beim Start im Hintergrund nach einer neuen Version suchen.
    pub check_updates: bool,
    /// Diese Version nicht mehr von selbst anbieten.
    pub skipped_version: String,
    /// Beim Start ohne Adminrechte fragen, ob als Administrator neu gestartet werden soll.
    pub ask_admin: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::System,
            show_hidden: false,
            dual_pane: false,
            pinned: Vec::new(),
            copy_threads: 8,
            large_file_mib: 64,
            confirm_delete: true,
            left_tabs: Vec::new(),
            right_tabs: Vec::new(),
            sidebar_visible: true,
            check_updates: true,
            skipped_version: String::new(),
            ask_admin: true,
        }
    }
}
