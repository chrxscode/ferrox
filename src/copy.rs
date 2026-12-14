//! Kopier-/Verschiebe-/Lösch-Engine.
//!
//! Strategie (der Grund, warum sie schneller als der Explorer ist):
//! * Kleine Dateien werden von mehreren Threads parallel kopiert. Gerade bei
//!   SSDs und Netzwerkfreigaben (SMB) versteckt das die Latenz je Datei.
//! * Große Dateien laufen sequenziell in einem eigenen Thread mit
//!   `CopyFileExW` + `COPY_FILE_NO_BUFFERING` (am Dateisystem-Cache vorbei),
//!   damit der Cache nicht vollläuft und der Durchsatz konstant bleibt.
//! * Verschieben auf demselben Laufwerk ist ein reines Umbenennen.
//! * Konflikte werden einmal vorab gezählt und mit einer einzigen Rückfrage
//!   geklärt, statt den Vorgang für jede Datei zu unterbrechen.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    COPY_FILE_NO_BUFFERING, COPYFILE_FLAGS, COPYPROGRESSROUTINE_PROGRESS, CopyFileExW,
    LPPROGRESS_ROUTINE_CALLBACK_REASON, PROGRESS_CANCEL, PROGRESS_CONTINUE,
};

use crate::fsutil::{long_path, unique_path};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobKind {
    Copy,
    Move,
    Delete,
    Recycle,
    Extract,
}

impl JobKind {
    pub fn verb(self) -> &'static str {
        match self {
            JobKind::Copy => "Kopieren",
            JobKind::Move => "Verschieben",
            JobKind::Delete => "Löschen",
            JobKind::Recycle => "In Papierkorb",
            JobKind::Extract => "Entpacken",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConflictPolicy {
    Overwrite,
    Skip,
    KeepBoth,
    /// Nur überschreiben, wenn die Quelle neuer ist.
    OverwriteOlder,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Phase {
    Scanning,
    AwaitConflict(usize),
    Running,
    Done,
    Cancelled,
}

pub struct Job {
    pub id: u64,
    #[allow(dead_code)]
    pub kind: JobKind,
    pub title: String,
    pub dest: Option<PathBuf>,
    pub phase: Mutex<Phase>,
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    pub total_files: AtomicUsize,
    pub done_files: AtomicUsize,
    pub skipped: AtomicUsize,
    pub current: Mutex<String>,
    pub cancel: AtomicBool,
    pub pause: AtomicBool,
    pub errors: Mutex<Vec<String>>,
    pub decision: Mutex<Option<ConflictPolicy>>,
    pub decision_cv: Condvar,
    pub started: Instant,
    pub finished: Mutex<Option<Instant>>,
    pub ctx: eframe::egui::Context,
}

impl Job {
    pub fn new(id: u64, kind: JobKind, title: String, dest: Option<PathBuf>, ctx: eframe::egui::Context) -> Arc<Self> {
        Arc::new(Job {
            id,
            kind,
            title,
            dest,
            phase: Mutex::new(Phase::Scanning),
            total_bytes: AtomicU64::new(0),
            done_bytes: AtomicU64::new(0),
            total_files: AtomicUsize::new(0),
            done_files: AtomicUsize::new(0),
            skipped: AtomicUsize::new(0),
            current: Mutex::new(String::new()),
            cancel: AtomicBool::new(false),
            pause: AtomicBool::new(false),
            errors: Mutex::new(Vec::new()),
            decision: Mutex::new(None),
            decision_cv: Condvar::new(),
            started: Instant::now(),
            finished: Mutex::new(None),
            ctx,
        })
    }

    pub fn phase(&self) -> Phase {
        self.phase.lock().unwrap().clone()
    }

    pub fn set_phase(&self, p: Phase) {
        *self.phase.lock().unwrap() = p;
        self.ctx.request_repaint();
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.phase(), Phase::Done | Phase::Cancelled)
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.pause.store(false, Ordering::Relaxed);
        self.decision_cv.notify_all();
    }

    pub fn decide(&self, policy: Option<ConflictPolicy>) {
        match policy {
            Some(p) => *self.decision.lock().unwrap() = Some(p),
            None => self.request_cancel(),
        }
        self.decision_cv.notify_all();
    }

    pub fn error(&self, msg: String) {
        self.errors.lock().unwrap().push(msg);
    }

    fn set_current(&self, s: &str) {
        let mut c = self.current.lock().unwrap();
        c.clear();
        c.push_str(s);
    }

    /// Blockiert, solange pausiert. Liefert `false`, wenn abgebrochen wurde.
    pub fn wait_if_paused(&self) -> bool {
        while self.pause.load(Ordering::Relaxed) && !self.cancelled() {
            std::thread::sleep(Duration::from_millis(100));
        }
        !self.cancelled()
    }

    /// Wartet auf die Konfliktentscheidung des Benutzers.
    pub fn wait_for_decision(&self, conflicts: usize) -> Option<ConflictPolicy> {
        self.set_phase(Phase::AwaitConflict(conflicts));
        let mut d = self.decision.lock().unwrap();
        while d.is_none() && !self.cancelled() {
            d = self.decision_cv.wait(d).unwrap();
        }
        let res = *d;
        drop(d);
        if res.is_some() {
            self.set_phase(Phase::Running);
        }
        res
    }

    pub fn finish(&self) {
        *self.finished.lock().unwrap() = Some(Instant::now());
        self.set_phase(if self.cancelled() { Phase::Cancelled } else { Phase::Done });
    }

    pub fn elapsed(&self) -> Duration {
        match *self.finished.lock().unwrap() {
            Some(f) => f - self.started,
            None => self.started.elapsed(),
        }
    }
}

struct FileTask {
    src: PathBuf,
    dst: PathBuf,
    size: u64,
    conflict: bool,
}

pub struct CopyParams {
    pub sources: Vec<PathBuf>,
    pub dest_dir: PathBuf,
    pub mv: bool,
    pub threads: usize,
    pub large_file: u64,
    /// Vorab festgelegte Konfliktregel (keine Rückfrage), z. B. beim Angleichen.
    pub preset_policy: Option<ConflictPolicy>,
}

pub fn spawn_copy(job: Arc<Job>, params: CopyParams) {
    std::thread::Builder::new()
        .name("copy-job".into())
        .spawn(move || {
            run_copy(&job, params);
            job.finish();
        })
        .expect("Thread starten");
}

fn same_volume(a: &Path, b: &Path) -> bool {
    fn root(p: &Path) -> String {
        match p.components().next() {
            Some(std::path::Component::Prefix(pr)) => pr.as_os_str().to_string_lossy().to_lowercase(),
            _ => String::new(),
        }
    }
    let ra = root(a);
    !ra.is_empty() && ra == root(b)
}

fn run_copy(job: &Arc<Job>, p: CopyParams) {
    // Schutz: Ordner nicht in sich selbst kopieren.
    for s in &p.sources {
        if p.dest_dir.starts_with(s) {
            job.error(format!("„{}“ kann nicht in sich selbst kopiert werden.", s.display()));
            return;
        }
    }

    let mut sources = p.sources.clone();

    // 1) Verschieben auf demselben Laufwerk: nur umbenennen.
    if p.mv {
        let mut rest = Vec::new();
        for s in sources {
            let name = s.file_name().unwrap_or_default();
            let dst = p.dest_dir.join(name);
            if s.parent() == Some(p.dest_dir.as_path()) {
                continue; // gleicher Ordner – nichts zu tun
            }
            if same_volume(&s, &p.dest_dir) && !dst.exists() && std::fs::rename(&s, &dst).is_ok() {
                job.done_files.fetch_add(1, Ordering::Relaxed);
                job.total_files.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            rest.push(s);
        }
        sources = rest;
        if sources.is_empty() {
            return;
        }
    }

    // 2) Erfassen aller Dateien.
    let mut dirs: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut files: Vec<FileTask> = Vec::new();
    let mut conflicts = 0usize;
    for s in &sources {
        if job.cancelled() {
            return;
        }
        if !p.mv && s.parent() == Some(p.dest_dir.as_path()) {
            // Kopie im selben Ordner: automatisch "Name (2)".
            let dst = unique_path(&p.dest_dir.join(s.file_name().unwrap_or_default()));
            scan(job, s, &dst, false, &mut dirs, &mut files, &mut conflicts);
        } else {
            let dst = p.dest_dir.join(s.file_name().unwrap_or_default());
            let exists = dst.exists();
            scan(job, s, &dst, exists, &mut dirs, &mut files, &mut conflicts);
        }
    }
    let total: u64 = files.iter().map(|f| f.size).sum();
    job.total_bytes.store(total, Ordering::Relaxed);
    job.total_files.store(files.len(), Ordering::Relaxed);

    // 3) Konflikte klären.
    let policy = if let Some(p) = p.preset_policy {
        job.set_phase(Phase::Running);
        p
    } else if conflicts > 0 {
        match job.wait_for_decision(conflicts) {
            Some(pol) => pol,
            None => return,
        }
    } else {
        job.set_phase(Phase::Running);
        ConflictPolicy::Overwrite
    };

    // 4) Zielordner anlegen.
    for (_, d) in &dirs {
        if let Err(e) = std::fs::create_dir_all(d) {
            job.error(format!("Ordner {}: {e}", d.display()));
        }
    }

    // 5) Dateien kopieren: große sequenziell, kleine parallel.
    let (large, small): (Vec<FileTask>, Vec<FileTask>) =
        files.into_iter().partition(|f| f.size >= p.large_file);
    let small = Arc::new(Mutex::new(small.into_iter()));
    let mv = p.mv;
    std::thread::scope(|scope| {
        let big_job = Arc::clone(job);
        scope.spawn(move || {
            for t in large {
                if !big_job.wait_if_paused() {
                    break;
                }
                copy_one(&big_job, &t, policy, true, mv);
            }
        });
        for _ in 0..p.threads.max(1) {
            let job = Arc::clone(job);
            let small = Arc::clone(&small);
            scope.spawn(move || {
                loop {
                    if !job.wait_if_paused() {
                        break;
                    }
                    let next = small.lock().unwrap().next();
                    let Some(t) = next else { break };
                    copy_one(&job, &t, policy, false, mv);
                }
            });
        }
    });

    // 6) Beim Verschieben leere Quellordner entfernen (tiefste zuerst).
    if mv && !job.cancelled() {
        for (src, _) in dirs.iter().rev() {
            let _ = std::fs::remove_dir(src);
        }
    }
}

fn scan(
    job: &Job,
    src: &Path,
    dst: &Path,
    dst_may_exist: bool,
    dirs: &mut Vec<(PathBuf, PathBuf)>,
    files: &mut Vec<FileTask>,
    conflicts: &mut usize,
) {
    let meta = match std::fs::symlink_metadata(src) {
        Ok(m) => m,
        Err(e) => {
            job.error(format!("{}: {e}", src.display()));
            return;
        }
    };
    if meta.is_dir() {
        dirs.push((src.to_path_buf(), dst.to_path_buf()));
        job.set_current(&src.to_string_lossy());
        let rd = match std::fs::read_dir(src) {
            Ok(r) => r,
            Err(e) => {
                job.error(format!("{}: {e}", src.display()));
                return;
            }
        };
        // Existiert der Zielordner nicht, kann darin auch nichts kollidieren –
        // so sparen wir uns tausende Existenzprüfungen über das Netzwerk.
        let child_may_exist = dst_may_exist && dst.is_dir();
        for de in rd.flatten() {
            if job.cancelled() {
                return;
            }
            let name = de.file_name();
            scan(job, &de.path(), &dst.join(&name), child_may_exist, dirs, files, conflicts);
        }
    } else {
        let conflict = dst_may_exist && dst.exists();
        if conflict {
            *conflicts += 1;
        }
        files.push(FileTask { src: src.to_path_buf(), dst: dst.to_path_buf(), size: meta.len(), conflict });
        job.total_files.store(files.len(), Ordering::Relaxed);
    }
}

struct ProgressCtx<'a> {
    job: &'a Job,
    last: i64,
}

unsafe extern "system" fn progress_cb(
    _total: i64,
    transferred: i64,
    _stream_size: i64,
    _stream_transferred: i64,
    _stream_no: u32,
    _reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
    _src: HANDLE,
    _dst: HANDLE,
    data: *const c_void,
) -> COPYPROGRESSROUTINE_PROGRESS {
    let ctx = unsafe { &mut *(data as *mut ProgressCtx) };
    let delta = transferred - ctx.last;
    if delta > 0 {
        ctx.job.done_bytes.fetch_add(delta as u64, Ordering::Relaxed);
        ctx.last = transferred;
    }
    if !ctx.job.wait_if_paused() {
        return PROGRESS_CANCEL;
    }
    PROGRESS_CONTINUE
}

fn copy_one(job: &Job, t: &FileTask, policy: ConflictPolicy, large: bool, mv: bool) {
    let mut dst = t.dst.clone();
    if t.conflict {
        match policy {
            ConflictPolicy::Skip => {
                job.skipped.fetch_add(1, Ordering::Relaxed);
                job.done_bytes.fetch_add(t.size, Ordering::Relaxed);
                job.done_files.fetch_add(1, Ordering::Relaxed);
                return;
            }
            ConflictPolicy::KeepBoth => dst = unique_path(&dst),
            ConflictPolicy::OverwriteOlder => {
                let newer = match (std::fs::metadata(&t.src).and_then(|m| m.modified()), std::fs::metadata(&dst).and_then(|m| m.modified())) {
                    (Ok(a), Ok(b)) => a > b,
                    _ => true,
                };
                if !newer {
                    job.skipped.fetch_add(1, Ordering::Relaxed);
                    job.done_bytes.fetch_add(t.size, Ordering::Relaxed);
                    job.done_files.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                clear_readonly(&dst);
            }
            ConflictPolicy::Overwrite => clear_readonly(&dst),
        }
    }
    if large {
        job.set_current(&t.src.to_string_lossy());
    } else if job.done_files.load(Ordering::Relaxed) % 16 == 0 {
        job.set_current(&t.src.to_string_lossy());
    }

    let mut ctx = ProgressCtx { job, last: 0 };
    let flags = if large { COPY_FILE_NO_BUFFERING } else { COPYFILE_FLAGS(0) };
    let res = unsafe {
        CopyFileExW(
            &long_path(&t.src),
            &long_path(&dst),
            Some(progress_cb),
            Some(&mut ctx as *mut ProgressCtx as *const c_void),
            None,
            flags,
        )
    };
    // Restbytes verbuchen (leere Dateien, Fehler), damit der Fortschritt stimmt.
    let rest = t.size.saturating_sub(ctx.last.max(0) as u64);
    job.done_bytes.fetch_add(rest, Ordering::Relaxed);
    job.done_files.fetch_add(1, Ordering::Relaxed);
    match res {
        Ok(()) => {
            if mv {
                if let Err(e) = std::fs::remove_file(&t.src) {
                    job.error(format!("Quelle nicht entfernt {}: {e}", t.src.display()));
                }
            }
        }
        Err(e) => {
            if !job.cancelled() {
                job.error(format!("{}: {}", t.src.display(), e.message()));
            }
            // CopyFileExW räumt eine abgebrochene Zieldatei selbst auf.
        }
    }
}

fn clear_readonly(p: &Path) {
    if let Ok(m) = std::fs::metadata(p) {
        let mut perm = m.permissions();
        if perm.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = std::fs::set_permissions(p, perm);
        }
    }
}

/// Löschen: Papierkorb (rückgängig machbar) oder endgültig.
pub fn spawn_delete(job: Arc<Job>, paths: Vec<PathBuf>, permanent: bool) {
    std::thread::spawn(move || {
        job.total_files.store(paths.len(), Ordering::Relaxed);
        job.set_phase(Phase::Running);
        if permanent {
            for p in &paths {
                if job.cancelled() {
                    break;
                }
                job.set_current(&p.to_string_lossy());
                let r = if p.is_dir() && !p.is_symlink() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
                if let Err(e) = r {
                    job.error(format!("{}: {e}", p.display()));
                }
                job.done_files.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            job.set_current(&format!("{} Elemente", paths.len()));
            if let Err(e) = trash::delete_all(&paths) {
                job.error(format!("Papierkorb: {e}"));
            }
            job.done_files.store(paths.len(), Ordering::Relaxed);
        }
        job.finish();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tree(root: &Path, files: usize) -> u64 {
        let mut total = 0;
        for d in 0..10 {
            let dir = root.join(format!("ordner{d}")).join("unter");
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..files / 10 {
                let data = vec![b'x'; 1000 + f];
                total += data.len() as u64;
                std::fs::write(dir.join(format!("datei{f}.txt")), data).unwrap();
            }
        }
        let big = vec![7u8; 80 * 1024 * 1024];
        std::fs::write(root.join("gross.bin"), &big).unwrap();
        total + big.len() as u64
    }

    fn tree_size(root: &Path) -> (usize, u64) {
        let mut n = 0;
        let mut s = 0;
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let m = e.metadata().unwrap();
                if m.is_dir() {
                    stack.push(e.path());
                } else {
                    n += 1;
                    s += m.len();
                }
            }
        }
        (n, s)
    }

    #[test]
    fn copy_and_move_tree() {
        let base = std::env::temp_dir().join(format!("ferrox_copy_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("quelle");
        let dst = base.join("ziel");
        let dst2 = base.join("ziel2");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&dst2).unwrap();
        let total = make_tree(&src, 2000);
        let sources: Vec<PathBuf> = std::fs::read_dir(&src).unwrap().flatten().map(|e| e.path()).collect();

        // Kopieren
        let job = Job::new(1, JobKind::Copy, "t".into(), None, eframe::egui::Context::default());
        let t = Instant::now();
        run_copy(&job, CopyParams { sources: sources.clone(), dest_dir: dst.clone(), mv: false, threads: 8, large_file: 64 << 20, preset_policy: None });
        eprintln!("Kopie: {:?}", t.elapsed());
        assert!(job.errors.lock().unwrap().is_empty(), "{:?}", job.errors.lock().unwrap());
        assert_eq!(tree_size(&dst), (2001, total));
        assert_eq!(job.done_bytes.load(Ordering::Relaxed), total);

        // Erneut kopieren -> Konflikte, Entscheidung "Überspringen"
        let job2 = Job::new(2, JobKind::Copy, "t".into(), None, eframe::egui::Context::default());
        let j2 = Arc::clone(&job2);
        let decider = std::thread::spawn(move || {
            while !matches!(j2.phase(), Phase::AwaitConflict(_)) {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(j2.phase(), Phase::AwaitConflict(2001));
            j2.decide(Some(ConflictPolicy::Skip));
        });
        run_copy(&job2, CopyParams { sources: sources.clone(), dest_dir: dst.clone(), mv: false, threads: 8, large_file: 64 << 20, preset_policy: None });
        decider.join().unwrap();
        assert_eq!(job2.skipped.load(Ordering::Relaxed), 2001);

        // Verschieben auf demselben Laufwerk (Umbenennen)
        let moved: Vec<PathBuf> = std::fs::read_dir(&dst).unwrap().flatten().map(|e| e.path()).collect();
        let job3 = Job::new(3, JobKind::Move, "t".into(), None, eframe::egui::Context::default());
        run_copy(&job3, CopyParams { sources: moved, dest_dir: dst2.clone(), mv: true, threads: 8, large_file: 64 << 20, preset_policy: None });
        assert_eq!(tree_size(&dst2), (2001, total));
        assert_eq!(tree_size(&dst), (0, 0));

        // Ordner in sich selbst kopieren wird abgelehnt
        let job4 = Job::new(4, JobKind::Copy, "t".into(), None, eframe::egui::Context::default());
        run_copy(&job4, CopyParams { sources: vec![dst2.clone()], dest_dir: dst2.join("ordner1"), mv: false, threads: 2, large_file: 64 << 20, preset_policy: None });
        assert_eq!(job4.errors.lock().unwrap().len(), 1);

        std::fs::remove_dir_all(&base).unwrap();
    }
}
