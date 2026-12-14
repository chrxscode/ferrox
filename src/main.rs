#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod archive;
mod cleanup;
mod clipboard;
mod compare;
mod copy;
mod elevate;
mod fsutil;
mod icons;
mod search;
mod settings;
mod theme;
mod update;
mod usage;

use eframe::egui;
use eframe::egui_wgpu::{self, WgpuSetup, WgpuSetupCreateNew};
use eframe::wgpu;
use std::sync::Arc;

fn main() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("Programmfehler: {info}");
        log(&msg);
        message_box(&format!("{msg}\n\nLog: {}", log_path().display()));
    }));

    let args: Vec<String> = std::env::args().collect();
    // `--software` erzwingt den CPU-Renderer (WARP), z. B. für RDP-Sitzungen
    // oder VMs ohne brauchbaren Grafiktreiber.
    // Nach einem Update: auf den alten Prozess warten, alte EXE entfernen.
    if update::on_startup(&args) {
        update::JUST_UPDATED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    let force_software = args.iter().any(|a| a == "--software")
        || std::env::var("FERROX_SOFTWARE_RENDER").is_ok();
    let start_path: Vec<std::path::PathBuf> = args
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with("--"))
        .map(std::path::PathBuf::from)
        .collect();

    log(&format!(
        "Start {} – Windows {} – software={force_software}",
        env!("CARGO_PKG_VERSION"),
        windows_version()
    ));

    // 1. Versuch: DX12 (mit GPU oder WARP). Nur DX12, weil Vulkan/GL-Treiber zu
    // laden viel Speicher kostet. Scheitert das, startet sich das Programm neu
    // mit allen Grafik-Schnittstellen und CPU-Renderer (winit erlaubt nur eine
    // Event-Schleife pro Prozess, daher ein neuer Prozess).
    let fallback = args.iter().any(|a| a == "--fallback-renderer");
    let (backends, software) = if fallback {
        (wgpu::Backends::all(), true)
    } else {
        (wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12), force_software)
    };
    let last_err = match run(backends, software, start_path) {
        Ok(()) => return,
        Err(e) => e.to_string(),
    };
    log(&format!("Start ({backends:?}, software={software}) fehlgeschlagen: {last_err}"));
    if !fallback {
        if let Ok(exe) = std::env::current_exe() {
            let mut rest: Vec<String> = args.iter().skip(1).cloned().collect();
            rest.push("--fallback-renderer".into());
            if std::process::Command::new(exe).args(rest).spawn().is_ok() {
                return;
            }
        }
    }
    message_box(&format!(
        "Ferrox konnte die Oberfläche nicht starten.\n\n{last_err}\n\n\
         Unterstützt werden Windows 10/11 und Windows Server 2016 oder neuer mit Desktopdarstellung.\n\
         Log: {}",
        log_path().display()
    ));
}

fn run(backends: wgpu::Backends, force_software: bool, start_path: Vec<std::path::PathBuf>) -> eframe::Result {
    let mut setup = WgpuSetupCreateNew::without_display_handle();
    // DX12 bringt unter Windows immer den Software-Rasterizer WARP mit,
    // dadurch läuft die Oberfläche auch auf Servern ohne GPU.
    setup.instance_descriptor.backends = backends;
    setup.native_adapter_selector = Some(Arc::new(move |adapters, surface| {
        let a = pick_adapter(adapters, surface, force_software);
        match &a {
            Ok(ad) => log(&format!("Grafik: {:?}", ad.get_info())),
            Err(e) => log(&format!("Grafik: {e} – gefunden: {}", adapters.len())),
        }
        a
    }));

    let wgpu_options = egui_wgpu::WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(setup),
        ..Default::default()
    };

    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Ferrox")
            .with_icon(std::sync::Arc::new(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/ferrox.png")).unwrap_or_default(),
            ))
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 400.0])
            .with_drag_and_drop(true),
        renderer: eframe::Renderer::Wgpu,
        wgpu_options,
        persist_window: true,
        ..Default::default()
    };
    if let Some(dir) = settings::portable_data_dir() {
        let _ = std::fs::create_dir_all(&dir);
        options.persistence_path = Some(dir.join("state.ron"));
    } else {
        migrate_old_settings();
    }

    eframe::run_native(
        APP_ID,
        options,
        Box::new(move |cc| Ok(Box::new(app::ExplorerApp::new(cc, start_path)))),
    )
}

/// Name für Fenster, Einstellungsordner (%APPDATA%\Ferrox) usw.
pub const APP_ID: &str = "Ferrox";

/// Einstellungen der Vorgängerversion („CBS Explorer“) einmalig übernehmen.
fn migrate_old_settings() {
    let (Some(old), Some(new)) = (eframe::storage_dir("CBS Explorer"), eframe::storage_dir(APP_ID)) else { return };
    if new.exists() || !old.is_dir() {
        return;
    }
    if std::fs::create_dir_all(&new).is_err() {
        return;
    }
    if let Ok(rd) = std::fs::read_dir(&old) {
        for e in rd.flatten() {
            if e.path().is_file() {
                let _ = std::fs::copy(e.path(), new.join(e.file_name()));
            }
        }
    }
    log(&format!("Einstellungen übernommen aus {}", old.display()));
}

/// Log-Datei: im Portable-Modus im Ordner `data`, sonst im Temp-Ordner.
fn log_path() -> std::path::PathBuf {
    settings::portable_data_dir()
        .filter(|d| std::fs::create_dir_all(d).is_ok())
        .unwrap_or_else(std::env::temp_dir)
        .join("Ferrox.log")
}

pub fn log(msg: &str) {
    use std::io::Write;
    let path = log_path();
    // Log klein halten.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 512 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let ts = jiff::Timestamp::now();
        let _ = writeln!(f, "{ts} {msg}");
    }
}

fn message_box(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::{HSTRING, w};
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("Ferrox"), MB_OK | MB_ICONERROR);
    }
}

fn windows_version() -> String {
    // Über "ver", da GetVersionEx ohne Manifest falsche Werte liefert.
    std::process::Command::new("cmd")
        .args(["/c", "ver"])
        .creation_flags_no_window()
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

trait NoWindow {
    fn creation_flags_no_window(&mut self) -> &mut Self;
}
impl NoWindow for std::process::Command {
    fn creation_flags_no_window(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.creation_flags(0x0800_0000) // CREATE_NO_WINDOW
    }
}

/// Wählt bevorzugt eine echte GPU; fällt sonst auf WARP (CPU) bzw. irgendeinen
/// kompatiblen Adapter zurück.
fn pick_adapter(
    adapters: &[wgpu::Adapter],
    surface: Option<&wgpu::Surface<'_>>,
    force_software: bool,
) -> Result<wgpu::Adapter, String> {
    let compatible: Vec<&wgpu::Adapter> = adapters
        .iter()
        .filter(|a| surface.is_none_or(|s| a.is_surface_supported(s)))
        .collect();
    let rank = |a: &wgpu::Adapter| -> i32 {
        let info = a.get_info();
        let ty = match info.device_type {
            wgpu::DeviceType::DiscreteGpu => 40,
            wgpu::DeviceType::IntegratedGpu => 30,
            wgpu::DeviceType::VirtualGpu => 20,
            wgpu::DeviceType::Cpu => 10,
            wgpu::DeviceType::Other => 5,
        };
        let backend = match info.backend {
            wgpu::Backend::Dx12 => 3,
            wgpu::Backend::Vulkan => 2,
            wgpu::Backend::Gl => 1,
            _ => 0,
        };
        let ty = if force_software && info.device_type == wgpu::DeviceType::Cpu { 100 } else { ty };
        ty * 10 + backend
    };
    compatible
        .into_iter()
        .max_by_key(|a| rank(a))
        .cloned()
        .ok_or_else(|| "Kein Grafikadapter gefunden (auch kein WARP).".to_string())
}
