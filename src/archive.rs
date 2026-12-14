//! ZIP-Archive wie Ordner durchsuchen und parallel entpacken.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use crate::copy::{ConflictPolicy, Job, Phase};
use crate::fsutil::{Entry, type_label, unique_path};

pub struct ZipItem {
    /// Normalisierter Name mit `/`, ohne führenden Schrägstrich.
    pub name: String,
    pub index: usize,
    pub size: u64,
    pub is_dir: bool,
    pub modified: String,
}

pub struct ZipIndex {
    pub items: Vec<ZipItem>,
}

fn zip_time(dt: zip::DateTime) -> String {
    format!("{:02}.{:02}.{:04} {:02}:{:02}", dt.day(), dt.month(), dt.year(), dt.hour(), dt.minute())
}

pub fn read_index(archive: &Path) -> Result<ZipIndex, String> {
    let f = File::open(archive).map_err(|e| e.to_string())?;
    let zip = zip::ZipArchive::new(BufReader::new(f)).map_err(|e| e.to_string())?;
    let mut items = Vec::with_capacity(zip.len());
    for i in 0..zip.len() {
        let Ok(e) = zip.by_index_data(i) else { continue };
        let Ok(name) = e.name() else { continue };
        let name = name.replace('\\', "/").trim_start_matches('/').to_string();
        items.push(ZipItem {
            is_dir: e.is_dir() || name.ends_with('/'),
            name: name.trim_end_matches('/').to_string(),
            index: i,
            size: e.size(),
            modified: e.last_modified().map(zip_time).unwrap_or_default(),
        });
    }
    Ok(ZipIndex { items })
}

/// Liefert den Inhalt eines virtuellen Ordners (`inner` = "" für die Wurzel).
pub fn list(index: &ZipIndex, archive: &Path, inner: &str) -> Vec<Entry> {
    let prefix = if inner.is_empty() { String::new() } else { format!("{inner}/") };
    let mut dirs: BTreeMap<String, ()> = BTreeMap::new();
    let mut out = Vec::new();
    for it in &index.items {
        let Some(rest) = it.name.strip_prefix(&prefix) else { continue };
        if rest.is_empty() {
            continue;
        }
        if let Some(pos) = rest.find('/') {
            dirs.insert(rest[..pos].to_string(), ());
        } else if it.is_dir {
            dirs.insert(rest.to_string(), ());
        } else {
            out.push(Entry {
                name: rest.to_string(),
                path: archive.join(&it.name),
                is_dir: false,
                size: it.size,
                modified: None,
                modified_str: it.modified.clone(),
                type_str: type_label(rest, false),
                hidden: false,
                is_link: false,
                parent_str: String::new(),
                free: None,
            });
        }
    }
    for d in dirs.into_keys() {
        out.push(Entry {
            path: archive.join(format!("{prefix}{d}")),
            type_str: type_label(&d, true),
            name: d,
            is_dir: true,
            size: 0,
            modified: None,
            modified_str: String::new(),
            hidden: false,
            is_link: false,
            parent_str: String::new(),
            free: None,
        });
    }
    out
}

/// Entpackt die gewählten Einträge (Dateien oder Ordner relativ zu `base`)
/// nach `dest_dir`. Jeder Worker öffnet das Archiv selbst, dadurch wird
/// parallel dekomprimiert.
pub fn spawn_extract(
    job: Arc<Job>,
    archive: PathBuf,
    index: Arc<ZipIndex>,
    base: String,
    selected: Vec<String>,
    dest_dir: PathBuf,
    threads: usize,
) {
    std::thread::spawn(move || {
        let prefix = if base.is_empty() { String::new() } else { format!("{base}/") };
        // (Index im Archiv, Zielpfad, Größe, Ordner?)
        let mut tasks: Vec<(usize, PathBuf, u64, bool)> = Vec::new();
        for it in &index.items {
            let hit = selected.iter().any(|s| it.name == *s || it.name.starts_with(&format!("{s}/")));
            if !hit {
                continue;
            }
            let Some(rel) = it.name.strip_prefix(&prefix) else { continue };
            // Pfad absichern: keine absoluten Pfade oder "..".
            let mut dst = dest_dir.clone();
            let mut ok = true;
            for comp in rel.split('/') {
                if comp.is_empty() || comp == "." || comp == ".." || comp.contains(':') {
                    ok = false;
                    break;
                }
                dst.push(comp);
            }
            if ok {
                tasks.push((it.index, dst, it.size, it.is_dir));
            }
        }
        job.total_files.store(tasks.iter().filter(|t| !t.3).count(), Ordering::Relaxed);
        job.total_bytes.store(tasks.iter().map(|t| t.2).sum(), Ordering::Relaxed);

        let conflicts = tasks.iter().filter(|t| !t.3 && t.1.exists()).count();
        let policy = if conflicts > 0 {
            match job.wait_for_decision(conflicts) {
                Some(p) => p,
                None => {
                    job.finish();
                    return;
                }
            }
        } else {
            job.set_phase(Phase::Running);
            ConflictPolicy::Overwrite
        };

        for t in tasks.iter().filter(|t| t.3) {
            let _ = std::fs::create_dir_all(&t.1);
        }
        let files: Vec<(usize, PathBuf, u64)> =
            tasks.into_iter().filter(|t| !t.3).map(|t| (t.0, t.1, t.2)).collect();
        let queue = Arc::new(Mutex::new(files.into_iter()));
        std::thread::scope(|s| {
            for _ in 0..threads.max(1) {
                let job = Arc::clone(&job);
                let queue = Arc::clone(&queue);
                let archive = archive.clone();
                s.spawn(move || {
                    let mut zip = match File::open(&archive)
                        .map_err(|e| e.to_string())
                        .and_then(|f| zip::ZipArchive::new(BufReader::new(f)).map_err(|e| e.to_string()))
                    {
                        Ok(z) => z,
                        Err(e) => {
                            job.error(e);
                            return;
                        }
                    };
                    loop {
                        if !job.wait_if_paused() {
                            break;
                        }
                        let next = queue.lock().unwrap().next();
                        let Some((idx, mut dst, size)) = next else { break };
                        if dst.exists() {
                            match policy {
                                ConflictPolicy::Skip => {
                                    job.skipped.fetch_add(1, Ordering::Relaxed);
                                    job.done_bytes.fetch_add(size, Ordering::Relaxed);
                                    job.done_files.fetch_add(1, Ordering::Relaxed);
                                    continue;
                                }
                                ConflictPolicy::KeepBoth => dst = unique_path(&dst),
                                _ => {}
                            }
                        }
                        if let Some(parent) = dst.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let res = (|| -> Result<(), String> {
                            let mut zf = zip.by_index(idx).map_err(|e| e.to_string())?;
                            let mut out = File::create(&dst).map_err(|e| e.to_string())?;
                            std::io::copy(&mut zf, &mut out).map_err(|e| e.to_string())?;
                            Ok(())
                        })();
                        if let Err(e) = res {
                            job.error(format!("{}: {e}", dst.display()));
                        }
                        job.done_bytes.fetch_add(size, Ordering::Relaxed);
                        let n = job.done_files.fetch_add(1, Ordering::Relaxed);
                        if n % 16 == 0 {
                            *job.current.lock().unwrap() = dst.to_string_lossy().into_owned();
                        }
                    }
                });
            }
        });
        job.finish();
    });
}

/// Entpackt eine einzelne Datei in einen Temp-Ordner und gibt den Pfad zurück.
pub fn extract_to_temp(archive: &Path, index: &ZipIndex, inner: &str) -> Result<PathBuf, String> {
    let it = index.items.iter().find(|i| i.name == inner).ok_or("Eintrag nicht gefunden")?;
    let f = File::open(archive).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(BufReader::new(f)).map_err(|e| e.to_string())?;
    let mut zf = zip.by_index(it.index).map_err(|e| e.to_string())?;
    let name = inner.rsplit('/').next().unwrap_or(inner);
    let dir = std::env::temp_dir().join("CBSexplorer").join(format!(
        "{:x}",
        archive.to_string_lossy().bytes().fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64))
    ));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dst = dir.join(name);
    let mut out = File::create(&dst).map_err(|e| e.to_string())?;
    std::io::copy(&mut zf, &mut out).map_err(|e| e.to_string())?;
    Ok(dst)
}
