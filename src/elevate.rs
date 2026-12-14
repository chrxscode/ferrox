//! Administratorrechte: prüfen und Ferrox mit erhöhten Rechten neu starten.

use windows::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, w};

/// Läuft Ferrox mit erhöhten Rechten (bzw. als Administrator ohne UAC)?
pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin().as_bool() }
}

/// Startet Ferrox über die UAC-Abfrage als Administrator. Der neue Prozess
/// wartet, bis dieser beendet ist und seine Einstellungen gespeichert hat.
/// `Err` auch dann, wenn der Nutzer die UAC-Abfrage abbricht.
pub fn restart_as_admin() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let params = HSTRING::from(format!("--wait-pid={}", std::process::id()));
    let file = HSTRING::from(exe.as_os_str());
    let r = unsafe { ShellExecuteW(None, w!("runas"), &file, &params, None, SW_SHOWNORMAL) };
    // Werte > 32 bedeuten Erfolg.
    if r.0 as isize > 32 { Ok(()) } else { Err("Start als Administrator abgebrochen".into()) }
}
