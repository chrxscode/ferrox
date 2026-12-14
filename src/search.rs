//! Parallele, rekursive Dateisuche.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use crossbeam_channel::{Sender, unbounded};

use crate::fsutil::{Entry, wildcard_match};

pub enum SearchMsg {
    Batch(Vec<Entry>),
    Done,
}

pub struct SearchHandle {
    pub cancel: Arc<AtomicBool>,
    pub scanned_dirs: Arc<AtomicUsize>,
}

pub fn spawn_search(
    root: PathBuf,
    query: &str,
    show_hidden: bool,
    tx: Sender<SearchMsg>,
    ctx: eframe::egui::Context,
) -> SearchHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let scanned = Arc::new(AtomicUsize::new(0));
    let q = query.to_lowercase();
    let wildcard = q.contains('*') || q.contains('?');
    let handle = SearchHandle { cancel: Arc::clone(&cancel), scanned_dirs: Arc::clone(&scanned) };

    std::thread::spawn(move || {
        let (dir_tx, dir_rx) = unbounded::<PathBuf>();
        let pending = Arc::new(AtomicUsize::new(1));
        dir_tx.send(root).ok();
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 12);
        std::thread::scope(|s| {
            for _ in 0..threads {
                let dir_tx = dir_tx.clone();
                let dir_rx = dir_rx.clone();
                let pending = Arc::clone(&pending);
                let cancel = Arc::clone(&cancel);
                let scanned = Arc::clone(&scanned);
                let tx = tx.clone();
                let ctx = ctx.clone();
                let q = q.clone();
                s.spawn(move || {
                    let mut batch = Vec::new();
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let dir = match dir_rx.recv_timeout(Duration::from_millis(20)) {
                            Ok(d) => d,
                            Err(_) => {
                                if pending.load(Ordering::SeqCst) == 0 {
                                    break;
                                }
                                if !batch.is_empty() {
                                    let _ = tx.send(SearchMsg::Batch(std::mem::take(&mut batch)));
                                    ctx.request_repaint();
                                }
                                continue;
                            }
                        };
                        if let Ok(rd) = std::fs::read_dir(&dir) {
                            let parent_str = dir.to_string_lossy().into_owned();
                            for de in rd.flatten() {
                                let Ok(meta) = de.metadata() else { continue };
                                let name = de.file_name().to_string_lossy().into_owned();
                                let lname = name.to_lowercase();
                                let hit = if wildcard { wildcard_match(&q, &lname) } else { lname.contains(&q) };
                                let entry = Entry::from_path_meta(de.path(), name, &meta);
                                if entry.hidden && !show_hidden {
                                    continue;
                                }
                                if entry.is_dir && !entry.is_link {
                                    pending.fetch_add(1, Ordering::SeqCst);
                                    let _ = dir_tx.send(entry.path.clone());
                                }
                                if hit {
                                    let mut e = entry;
                                    e.parent_str = parent_str.clone();
                                    batch.push(e);
                                    if batch.len() >= 256 {
                                        let _ = tx.send(SearchMsg::Batch(std::mem::take(&mut batch)));
                                        ctx.request_repaint();
                                    }
                                }
                            }
                        }
                        scanned.fetch_add(1, Ordering::Relaxed);
                        pending.fetch_sub(1, Ordering::SeqCst);
                    }
                    if !batch.is_empty() {
                        let _ = tx.send(SearchMsg::Batch(batch));
                    }
                });
            }
        });
        let _ = tx.send(SearchMsg::Done);
        ctx.request_repaint();
    });
    handle
}
