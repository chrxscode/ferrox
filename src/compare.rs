//! Ordnervergleich für die Zweispalten-Ansicht.
//!
//! Verglichen wird nach Dateiname (ohne Groß-/Kleinschreibung, wie Windows).
//! Dateien gelten als gleich, wenn Größe gleich ist und die Änderungszeit
//! höchstens 2 Sekunden abweicht (FAT/exFAT und manche NAS runden auf 2 s).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use eframe::egui::Color32;

use crate::fsutil::Entry;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CmpState {
    /// Nur auf dieser Seite vorhanden.
    OnlyHere,
    /// Auf beiden Seiten, hier neuer.
    Newer,
    /// Auf beiden Seiten, hier älter.
    Older,
    /// Gleiche Zeit, aber andere Größe.
    DiffSize,
    /// Identisch (Größe und Zeit).
    Same,
    /// Ordner auf beiden Seiten, Inhalt wird gerade verglichen.
    DirBoth,
    /// Ordner auf beiden Seiten, Inhalt (rekursiv) identisch.
    DirSame,
    /// Ordner auf beiden Seiten, Inhalt weicht ab.
    DirDiffers,
    /// Datei hier, Ordner gleichen Namens drüben (oder umgekehrt).
    TypeClash,
}

impl CmpState {
    pub fn color(self, dark: bool) -> Option<Color32> {
        let (d, l) = match self {
            CmpState::OnlyHere => ((0x4C, 0xC0, 0x6A), (0x1F, 0x8A, 0x3C)),
            CmpState::Newer => ((0xF0, 0xA0, 0x30), (0xC0, 0x6C, 0x00)),
            CmpState::Older => ((0xE0, 0x5A, 0x5A), (0xC0, 0x30, 0x30)),
            CmpState::DiffSize | CmpState::TypeClash | CmpState::DirDiffers => ((0xC0, 0x80, 0xF0), (0x80, 0x40, 0xB8)),
            CmpState::Same | CmpState::DirBoth | CmpState::DirSame => return None,
        };
        let (r, g, b) = if dark { d } else { l };
        Some(Color32::from_rgb(r, g, b))
    }

    pub fn label(self) -> &'static str {
        match self {
            CmpState::OnlyHere => "fehlt drüben",
            CmpState::Newer => "neuer",
            CmpState::Older => "älter",
            CmpState::DiffSize => "andere Größe",
            CmpState::Same => "gleich",
            CmpState::DirBoth => "Inhalt wird verglichen …",
            CmpState::DirSame => "gleich (inkl. Inhalt)",
            CmpState::DirDiffers => "Inhalt abweichend",
            CmpState::TypeClash => "Datei/Ordner-Konflikt",
        }
    }

    /// Gehört dieser Eintrag beim Angleichen auf die andere Seite kopiert?
    pub fn should_copy(self) -> bool {
        matches!(self, CmpState::OnlyHere | CmpState::Newer)
    }
}

#[derive(Default, Clone, Copy)]
pub struct Counts {
    pub only_here: usize,
    pub newer: usize,
    pub older: usize,
    pub diff: usize,
    pub same: usize,
    /// Ordner mit abweichendem Inhalt.
    pub dirs_differ: usize,
    /// Davon Ordner, in denen diese Seite etwas Fehlendes/Neueres hat.
    pub dirs_give: usize,
}

/// Ergebnis eines rekursiven Vergleichs zweier Ordner (links/rechts).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct DirDiff {
    pub only_left: usize,
    pub only_right: usize,
    pub left_newer: usize,
    pub right_newer: usize,
    pub diff_size: usize,
    pub errors: usize,
}

impl DirDiff {
    pub fn is_equal(&self) -> bool {
        self.only_left + self.only_right + self.left_newer + self.right_newer + self.diff_size == 0
    }

    fn add(&mut self, o: &DirDiff) {
        self.only_left += o.only_left;
        self.only_right += o.only_right;
        self.left_newer += o.left_newer;
        self.right_newer += o.right_newer;
        self.diff_size += o.diff_size;
        self.errors += o.errors;
    }

    /// (fehlt drüben, neuer, älter) aus Sicht einer Seite (0 = links).
    pub fn for_side(&self, side: usize) -> (usize, usize, usize) {
        if side == 0 {
            (self.only_left, self.left_newer, self.right_newer)
        } else {
            (self.only_right, self.right_newer, self.left_newer)
        }
    }

    pub fn describe(&self, side: usize) -> String {
        let (missing, newer, older) = self.for_side(side);
        let mut parts = Vec::new();
        if missing > 0 {
            parts.push(format!("{missing} fehlen drüben"));
        }
        if newer > 0 {
            parts.push(format!("{newer} neuer"));
        }
        let (other_missing, _, _) = self.for_side(1 - side);
        if other_missing > 0 {
            parts.push(format!("{other_missing} fehlen hier"));
        }
        if older > 0 {
            parts.push(format!("{older} älter"));
        }
        if self.diff_size > 0 {
            parts.push(format!("{} andere Größe", self.diff_size));
        }
        format!("Inhalt: {}", parts.join(" · "))
    }
}

fn file_times_equal(a: Option<SystemTime>, b: Option<SystemTime>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.duration_since(y).or_else(|_| y.duration_since(x)).is_ok_and(|d| d <= Duration::from_secs(2)),
        _ => true,
    }
}

/// Vergleicht zwei Ordner rekursiv. Fehlende Ordner zählen als *ein* Eintrag
/// (ihr Inhalt wird nicht durchlaufen – das wäre beim Angleichen ohnehin komplett zu kopieren).
pub fn diff_dirs(a: &Path, b: &Path, cancel: &AtomicBool, scanned: &AtomicUsize) -> DirDiff {
    let mut d = DirDiff::default();
    if cancel.load(Ordering::Relaxed) {
        return d;
    }
    let read = |p: &Path| -> Option<HashMap<String, (String, std::fs::Metadata)>> {
        let rd = std::fs::read_dir(p).ok()?;
        Some(
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    e.metadata().ok().map(|m| (key(&name), (name, m)))
                })
                .collect(),
        )
    };
    let (Some(la), Some(lb)) = (read(a), read(b)) else {
        d.errors += 1;
        return d;
    };
    scanned.fetch_add(1, Ordering::Relaxed);
    for (k, (name, ma)) in &la {
        match lb.get(k) {
            None => d.only_left += 1,
            Some((_, mb)) => match (ma.is_dir(), mb.is_dir()) {
                (true, true) => {
                    let sub = diff_dirs(&a.join(name), &b.join(&lb[k].0), cancel, scanned);
                    d.add(&sub);
                }
                (false, false) => {
                    let (ta, tb) = (ma.modified().ok(), mb.modified().ok());
                    if file_times_equal(ta, tb) {
                        if ma.len() != mb.len() {
                            d.diff_size += 1;
                        }
                    } else if ta > tb {
                        d.left_newer += 1;
                    } else {
                        d.right_newer += 1;
                    }
                }
                _ => d.diff_size += 1,
            },
        }
    }
    d.only_right += lb.keys().filter(|k| !la.contains_key(*k)).count();
    d
}

pub struct CompareResult {
    pub maps: [Arc<HashMap<String, CmpState>>; 2],
    pub counts: [Counts; 2],
    /// Rekursive Ergebnisse je gemeinsamem Ordner (Schlüssel = Name klein).
    pub deep: HashMap<String, DirDiff>,
    /// Gemeinsame Ordner, deren Inhalt noch verglichen wird.
    pub pending: usize,
    pub cancel: Arc<AtomicBool>,
    pub scanned: Arc<AtomicUsize>,
    /// (Tab-ID, Lade-Generation, Anzahl Einträge) je Spalte – ändert sich etwas, wird neu verglichen.
    pub signature: [(u64, u64, usize); 2],
}

pub fn key(name: &str) -> String {
    name.to_lowercase()
}

fn state_for(a: &Entry, b: Option<&Entry>) -> CmpState {
    let Some(b) = b else { return CmpState::OnlyHere };
    match (a.is_dir, b.is_dir) {
        (true, true) => CmpState::DirBoth,
        (true, false) | (false, true) => CmpState::TypeClash,
        (false, false) => {
            let tol = Duration::from_secs(2);
            let (ta, tb) = (a.modified, b.modified);
            let same_time = match (ta, tb) {
                (Some(x), Some(y)) => x.duration_since(y).or_else(|_| y.duration_since(x)).is_ok_and(|d| d <= tol),
                _ => true,
            };
            if same_time {
                if a.size == b.size { CmpState::Same } else { CmpState::DiffSize }
            } else if ta > tb {
                CmpState::Newer
            } else {
                CmpState::Older
            }
        }
    }
}

pub fn compare(left: &[Entry], right: &[Entry], signature: [(u64, u64, usize); 2]) -> CompareResult {
    let index = |v: &[Entry]| -> HashMap<String, usize> { v.iter().enumerate().map(|(i, e)| (key(&e.name), i)).collect() };
    let li = index(left);
    let ri = index(right);
    let side = |mine: &[Entry], other: &[Entry], other_idx: &HashMap<String, usize>| {
        let mut counts = Counts::default();
        let map: HashMap<String, CmpState> = mine
            .iter()
            .map(|e| {
                let k = key(&e.name);
                let st = state_for(e, other_idx.get(&k).map(|&i| &other[i]));
                match st {
                    CmpState::OnlyHere => counts.only_here += 1,
                    CmpState::Newer => counts.newer += 1,
                    CmpState::Older => counts.older += 1,
                    CmpState::DiffSize | CmpState::TypeClash => counts.diff += 1,
                    CmpState::Same | CmpState::DirBoth | CmpState::DirSame | CmpState::DirDiffers => counts.same += 1,
                }
                (k, st)
            })
            .collect();
        (Arc::new(map), counts)
    };
    let (lm, lc) = side(left, right, &ri);
    let (rm, rc) = side(right, left, &li);
    let pending = lm.values().filter(|s| **s == CmpState::DirBoth).count();
    CompareResult {
        maps: [lm, rm],
        counts: [lc, rc],
        signature,
        deep: HashMap::new(),
        pending,
        cancel: Arc::new(AtomicBool::new(false)),
        scanned: Arc::new(AtomicUsize::new(0)),
    }
}

impl CompareResult {
    /// Zustand eines Eintrags einer Seite, inkl. Ergebnis des rekursiven Vergleichs.
    pub fn state(&self, side: usize, name_key: &str) -> Option<(CmpState, Option<DirDiff>)> {
        let st = *self.maps[side].get(name_key)?;
        if st != CmpState::DirBoth {
            return Some((st, None));
        }
        match self.deep.get(name_key) {
            None => Some((CmpState::DirBoth, None)),
            Some(d) if d.is_equal() => Some((CmpState::DirSame, Some(*d))),
            Some(d) => Some((CmpState::DirDiffers, Some(*d))),
        }
    }

    /// Soll dieser Eintrag beim Angleichen von `side` auf die andere Seite kopiert werden?
    pub fn should_copy(&self, side: usize, name_key: &str) -> bool {
        match self.state(side, name_key) {
            Some((CmpState::DirDiffers, Some(d))) => {
                let (missing, newer, _) = d.for_side(side);
                missing + newer > 0
            }
            Some((st, _)) => st.should_copy(),
            None => false,
        }
    }

    /// Trägt ein rekursives Ergebnis ein und aktualisiert die Zähler.
    pub fn add_deep(&mut self, name_key: String, d: DirDiff) {
        if self.deep.insert(name_key, d).is_none() {
            self.pending = self.pending.saturating_sub(1);
        }
        if !d.is_equal() {
            for side in 0..2 {
                self.counts[side].dirs_differ += 1;
                let (missing, newer, _) = d.for_side(side);
                if missing + newer > 0 {
                    self.counts[side].dirs_give += 1;
                }
            }
        }
    }
}

impl Drop for CompareResult {
    fn drop(&mut self) {
        // Laufenden Hintergrund-Vergleich abbrechen, wenn das Ergebnis verworfen wird.
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;

    fn file(name: &str, size: u64, secs: u64) -> Entry {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        Entry {
            name: name.into(),
            path: PathBuf::from(name),
            is_dir: false,
            size,
            modified: Some(t),
            modified_str: String::new(),
            type_str: String::new(),
            hidden: false,
            is_link: false,
            parent_str: String::new(),
            free: None,
        }
    }

    #[test]
    fn states() {
        let left = vec![file("a.txt", 1, 100), file("B.txt", 1, 200), file("c.txt", 1, 100), file("d.txt", 5, 100), file("nur_links", 1, 1)];
        let right = vec![file("a.txt", 1, 101), file("b.txt", 1, 100), file("c.txt", 1, 300), file("d.txt", 6, 100), file("nur_rechts", 1, 1)];
        let r = compare(&left, &right, [(0, 0, 0); 2]);
        let l = &r.maps[0];
        assert_eq!(l["a.txt"], CmpState::Same); // 1 s Abweichung = gleich
        assert_eq!(l["b.txt"], CmpState::Newer); // Groß-/Kleinschreibung egal
        assert_eq!(l["c.txt"], CmpState::Older);
        assert_eq!(l["d.txt"], CmpState::DiffSize);
        assert_eq!(l["nur_links"], CmpState::OnlyHere);
        assert_eq!(r.maps[1]["nur_rechts"], CmpState::OnlyHere);
        assert_eq!(r.maps[1]["c.txt"], CmpState::Newer);
        assert_eq!(r.counts[0].only_here, 1);
        assert_eq!(r.counts[1].newer, 1);
    }

    #[test]
    fn recursive() {
        let base = std::env::temp_dir().join(format!("ferrox_cmp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (a, b) = (base.join("a"), base.join("b"));
        for d in [&a, &b] {
            std::fs::create_dir_all(d.join("sub").join("tief")).unwrap();
            std::fs::write(d.join("sub").join("gleich.txt"), "x").unwrap();
        }
        std::fs::write(a.join("sub").join("tief").join("nur_a.txt"), "x").unwrap();
        std::fs::write(b.join("sub").join("tief").join("nur_b.txt"), "x").unwrap();
        std::fs::create_dir_all(a.join("sub").join("ordner_nur_a").join("innen")).unwrap();
        let (c, n) = (AtomicBool::new(false), AtomicUsize::new(0));
        let d = diff_dirs(&a, &b, &c, &n);
        assert_eq!(d.only_left, 2); // nur_a.txt + ordner_nur_a (als ein Eintrag)
        assert_eq!(d.only_right, 1);
        assert_eq!(d.diff_size, 0);
        assert!(!d.is_equal());
        assert_eq!(n.load(Ordering::Relaxed), 3); // a, sub, tief
        std::fs::remove_dir_all(&base).unwrap();
    }
}
