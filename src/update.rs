//! Update-Dienst: fragt die neueste Version bei GitHub-Releases ab, lädt die
//! neue `Ferrox.exe`, prüft sie und tauscht sie gegen die laufende EXE aus.
//!
//! Windows erlaubt, eine laufende EXE umzubenennen (nicht aber, sie zu
//! überschreiben). Daher: neue Datei als `Ferrox.exe.new` herunterladen,
//! laufende EXE in `Ferrox.exe.old` umbenennen, neue an ihre Stelle setzen,
//! neu starten. Die `.old` wird beim nächsten Start entfernt.

use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Wurde Ferrox gerade durch ein Update neu gestartet?
pub static JUST_UPDATED: AtomicBool = AtomicBool::new(false);

/// GitHub-Repository, aus dessen Releases Updates kommen.
pub const REPO: &str = "chrxscode/ferrox";
const MAX_EXE: u64 = 200 * 1024 * 1024;

pub fn current_version() -> String {
    // Nur zum Testen in Debug-Builds: andere Version vortäuschen.
    if cfg!(debug_assertions) {
        if let Ok(v) = std::env::var("FERROX_FAKE_VERSION") {
            return v;
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

fn api_url() -> String {
    if cfg!(debug_assertions) {
        if let Ok(u) = std::env::var("FERROX_UPDATE_URL") {
            return u;
        }
    }
    format!("https://api.github.com/repos/{REPO}/releases/latest")
}

pub fn releases_page() -> String {
    format!("https://github.com/{REPO}/releases/latest")
}

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub page: String,
    pub asset_url: String,
    pub asset_size: u64,
    /// SHA-256 der EXE in Hex, falls GitHub ihn mitliefert.
    pub sha256: Option<String>,
}

#[derive(Clone, Debug)]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading(Release),
    /// Neue EXE liegt an ihrem Platz; Neustart steht aus.
    Installed(String),
    Failed(String),
}

pub struct Updater {
    state: Arc<Mutex<State>>,
    pub done: Arc<AtomicU64>,
    pub total: Arc<AtomicU64>,
    /// Ergebnis einer Prüfung, die der Nutzer selbst angestoßen hat?
    pub manual: Arc<AtomicBool>,
}

impl Default for Updater {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::Idle)),
            done: Arc::new(AtomicU64::new(0)),
            total: Arc::new(AtomicU64::new(0)),
            manual: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Updater {
    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn busy(&self) -> bool {
        matches!(self.state(), State::Checking | State::Downloading(_))
    }

    /// Prüft im Hintergrund auf eine neuere Version.
    pub fn check(&self, ctx: &egui::Context, manual: bool) {
        if self.busy() || matches!(self.state(), State::Installed(_)) {
            return;
        }
        self.manual.store(manual, Ordering::SeqCst);
        *self.state.lock().unwrap() = State::Checking;
        let state = Arc::clone(&self.state);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let next = match fetch_latest() {
                Ok(r) if is_newer(&r.version, &current_version()) => State::Available(r),
                Ok(_) => State::UpToDate,
                Err(e) => State::Failed(format!("Update-Prüfung fehlgeschlagen: {e}")),
            };
            crate::log(&format!("Update-Prüfung: {next:?}").chars().take(300).collect::<String>());
            *state.lock().unwrap() = next;
            ctx.request_repaint();
        });
    }

    /// Lädt die neue Version herunter und setzt sie an die Stelle der laufenden EXE.
    pub fn install(&self, ctx: &egui::Context, rel: Release) {
        if self.busy() {
            return;
        }
        self.done.store(0, Ordering::SeqCst);
        self.total.store(rel.asset_size, Ordering::SeqCst);
        *self.state.lock().unwrap() = State::Downloading(rel.clone());
        let (state, done, total) = (Arc::clone(&self.state), Arc::clone(&self.done), Arc::clone(&self.total));
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let next = match download_and_replace(&rel, &done, &total, &ctx) {
                Ok(()) => State::Installed(rel.version.clone()),
                Err(e) => State::Failed(e),
            };
            crate::log(&format!("Update-Installation: {next:?}"));
            *state.lock().unwrap() = next;
            ctx.request_repaint();
        });
    }

    pub fn reset(&self) {
        if !self.busy() {
            *self.state.lock().unwrap() = State::Idle;
        }
    }
}

fn agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        // Zertifikate aus dem Windows-Speicher (funktioniert auch hinter Firmen-Proxys).
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_body(Some(Duration::from_secs(60)))
        .user_agent(format!("Ferrox/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn fetch_latest() -> Result<Release, String> {
    let mut resp = agent()
        .get(&api_url())
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| match e {
            ureq::Error::StatusCode(404) => "noch keine Version veröffentlicht".to_string(),
            ureq::Error::StatusCode(403) => "GitHub-Anfragelimit erreicht, später erneut versuchen".to_string(),
            e => e.to_string(),
        })?;
    let text = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    parse_release(&text)
}

fn parse_release(json: &str) -> Result<Release, String> {
    let v: serde_json::Value = serde_json::from_str(json.trim_start_matches('\u{feff}')).map_err(|e| format!("Antwort unlesbar: {e}"))?;
    let tag = v["tag_name"].as_str().ok_or("Antwort ohne Versionsnummer")?;
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    let assets = v["assets"].as_array().cloned().unwrap_or_default();
    let name_of = |a: &serde_json::Value| a["name"].as_str().unwrap_or("").to_lowercase();
    let asset = assets
        .iter()
        .find(|a| name_of(a) == "ferrox.exe")
        .or_else(|| assets.iter().find(|a| name_of(a).ends_with(".exe")))
        .ok_or_else(|| format!("Version {version} enthält keine Ferrox.exe"))?;
    Ok(Release {
        notes: v["body"].as_str().unwrap_or("").trim().to_string(),
        page: v["html_url"].as_str().map(str::to_string).unwrap_or_else(releases_page),
        asset_url: asset["browser_download_url"].as_str().ok_or("Download-Adresse fehlt")?.to_string(),
        asset_size: asset["size"].as_u64().unwrap_or(0),
        sha256: asset["digest"]
            .as_str()
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(|h| h.to_ascii_lowercase()),
        version,
    })
}

/// Vergleicht Versionsnummern wie „0.10.2“ numerisch.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.split(['-', '+']).next().unwrap_or("").split('.').map(|p| p.trim().parse().unwrap_or(0)).collect()
    };
    let (a, b) = (parse(candidate), parse(current));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

fn old_path(exe: &Path) -> PathBuf {
    exe.with_extension("exe.old")
}

fn download_and_replace(rel: &Release, done: &AtomicU64, total: &AtomicU64, ctx: &egui::Context) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("Eigener Pfad unbekannt: {e}"))?;
    let new = exe.with_extension("exe.new");
    let no_rights = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            format!(
                "Keine Schreibrechte in {}.\nFerrox einmal als Administrator starten und das Update dort ausführen.",
                exe.parent().map(|p| p.display().to_string()).unwrap_or_default()
            )
        } else {
            format!("Datei konnte nicht geschrieben werden: {e}")
        }
    };

    // 1. Herunterladen (zuerst als .new neben der EXE – gleiches Laufwerk, damit
    //    das Umbenennen sicher klappt und fehlende Rechte sofort auffallen).
    let mut file = std::fs::File::create(&new).map_err(no_rights)?;
    let result = (|| -> Result<(), String> {
        let resp = agent().get(&rel.asset_url).call().map_err(|e| format!("Download fehlgeschlagen: {e}"))?;
        if let Some(len) = resp.body().content_length() {
            total.store(len, Ordering::SeqCst);
        }
        let mut reader = resp.into_body().into_with_config().limit(MAX_EXE).reader();
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut head = Vec::new();
        loop {
            let n = reader.read(&mut buf).map_err(|e| format!("Download abgebrochen: {e}"))?;
            if n == 0 {
                break;
            }
            if head.len() < 2 {
                head.extend_from_slice(&buf[..n.min(2)]);
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n]).map_err(no_rights)?;
            done.fetch_add(n as u64, Ordering::SeqCst);
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        file.sync_all().map_err(|e| e.to_string())?;
        // 2. Prüfen: vollständig, Windows-Programm, Prüfsumme stimmt.
        let got = done.load(Ordering::SeqCst);
        if rel.asset_size > 0 && got != rel.asset_size {
            return Err(format!("Download unvollständig ({got} von {} Bytes)", rel.asset_size));
        }
        if !head.starts_with(b"MZ") {
            return Err("Heruntergeladene Datei ist kein Windows-Programm".into());
        }
        if let Some(want) = &rel.sha256 {
            let have: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
            if &have != want {
                return Err("Prüfsumme stimmt nicht – Download beschädigt".into());
            }
        }
        Ok(())
    })();
    drop(file);
    if let Err(e) = result {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }

    // 3. Austauschen.
    let old = old_path(&exe);
    let _ = std::fs::remove_file(&old);
    if let Err(e) = std::fs::rename(&exe, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(no_rights(e));
    }
    if let Err(e) = std::fs::rename(&new, &exe) {
        // Zurückrollen, damit die alte Version startfähig bleibt.
        let _ = std::fs::rename(&old, &exe);
        let _ = std::fs::remove_file(&new);
        return Err(format!("Neue Version konnte nicht eingesetzt werden: {e}"));
    }
    Ok(())
}

/// Startet die (neue) EXE. Sie wartet, bis dieser Prozess beendet ist und seine
/// Einstellungen gespeichert hat.
pub fn restart() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    std::process::Command::new(exe)
        .arg(format!("--after-update={}", std::process::id()))
        .spawn()
        .is_ok()
}

/// Beim Start: auf den alten Prozess warten und die alte EXE aufräumen.
/// Gibt `true` zurück, wenn gerade ein Update eingespielt wurde.
pub fn on_startup(args: &[String]) -> bool {
    let pid = args.iter().find_map(|a| a.strip_prefix("--after-update=")).and_then(|p| p.parse::<u32>().ok());
    if let Some(pid) = pid {
        wait_for_process(pid, Duration::from_secs(15));
    }
    // Neustart als Administrator: ebenfalls auf den alten Prozess warten.
    if let Some(p) = args.iter().find_map(|a| a.strip_prefix("--wait-pid=")).and_then(|p| p.parse::<u32>().ok()) {
        wait_for_process(p, Duration::from_secs(15));
    }
    if let Ok(exe) = std::env::current_exe() {
        let old = old_path(&exe);
        if old.exists() {
            // Der alte Prozess kann die Datei noch kurz sperren.
            for _ in 0..20 {
                if std::fs::remove_file(&old).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let _ = std::fs::remove_file(exe.with_extension("exe.new"));
    }
    pid.is_some()
}

fn wait_for_process(pid: u32, max: Duration) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(h, max.as_millis() as u32);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0", "0.99.1"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
        assert!(!is_newer("0.2.0-beta", "0.2.0"));
    }

    #[test]
    fn parses_github_release() {
        let json = r#"{"tag_name":"v0.3.1","html_url":"https://github.com/x/y/releases/tag/v0.3.1","body":"Neu: A\r\n",
            "assets":[{"name":"Ferrox-portable-0.3.1.zip","size":5,"browser_download_url":"https://e/zip"},
                      {"name":"Ferrox.exe","size":1234,"digest":"sha256:ABCDEF","browser_download_url":"https://e/Ferrox.exe"}]}"#;
        let r = parse_release(json).unwrap();
        assert_eq!(r.version, "0.3.1");
        assert_eq!(r.asset_url, "https://e/Ferrox.exe");
        assert_eq!(r.asset_size, 1234);
        assert_eq!(r.sha256.as_deref(), Some("abcdef"));
        assert_eq!(r.notes, "Neu: A");
        assert!(parse_release(r#"{"tag_name":"v1","assets":[]}"#).is_err());
    }
}
