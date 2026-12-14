//! Bettet Icon und Versionsinfos in die Windows-EXE ein
//! (sichtbar im Explorer, in der Taskleiste und unter Eigenschaften → Details).

fn main() {
    println!("cargo:rerun-if-changed=assets/ferrox.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/ferrox.ico")
        .set("ProductName", "Ferrox")
        .set("FileDescription", "Ferrox – schneller Dateimanager")
        .set("InternalName", "Ferrox")
        .set("OriginalFilename", "Ferrox.exe")
        .set("LegalCopyright", "MIT-Lizenz");
    if let Err(e) = res.compile() {
        // Ohne Resource-Compiler trotzdem bauen – nur eben ohne EXE-Icon.
        println!("cargo:warning=Icon konnte nicht eingebettet werden: {e}");
    }
}
