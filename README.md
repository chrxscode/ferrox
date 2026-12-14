<img src="assets/ferrox.png" width="96" alt="Ferrox-Logo">

# Ferrox

Schneller Dateimanager für Windows, geschrieben in Rust (egui/wgpu).

## Systemvoraussetzungen

* Windows 10 / 11 (x64)
* Windows Server 2016, 2019, 2022, 2025 – auch ohne Grafikkarte (RDP, VMs)
* Keine Installation, kein Visual-C++-Redistributable nötig (statisch gelinkt)

## Portable-Version

`Ferrox-portable-<version>.zip` entpacken und `Ferrox.exe` starten.
Liegt `portable.txt` neben der EXE, landen alle Einstellungen im Ordner `data`
daneben (z. B. auf einem USB-Stick). Ohne diese Datei nutzt das Programm
`%APPDATA%\Ferrox`. Einstellungen der Vorgängerversion „CBS Explorer“ werden beim
ersten Start automatisch übernommen.

## Start-Optionen

| Option | Wirkung |
|---|---|
| `Ferrox.exe D:\Daten` | Startet direkt in einem Ordner |
| `Ferrox.exe D:\Quelle \\server\ziel --compare` | Zwei Ordner nebeneinander öffnen und sofort vergleichen |
| `--software` | Erzwingt den CPU-Renderer (WARP), z. B. bei Grafikfehlern per RDP |
| `WGPU_BACKEND=vulkan` | Anderes Grafik-Backend wählen (Standard: DX12) |

## Warum schneller als der Windows Explorer?

* **Paralleles Kopieren:** Kleine Dateien kopieren 8 Threads gleichzeitig (einstellbar 1–32).
  Gerade bei Netzwerkfreigaben (SMB) und SSDs bringt das ein Vielfaches an Tempo.
* **Große Dateien ungepuffert:** Ab 64 MiB (einstellbar) mit `COPY_FILE_NO_BUFFERING`
  am Dateisystem-Cache vorbei. Der Durchsatz bleibt konstant, der RAM wird nicht geflutet.
* **Eine Rückfrage statt vieler:** Konflikte werden vorab gezählt und einmal entschieden
  (Ersetzen, nur ältere ersetzen, Überspringen, Beide behalten).
* **Verschieben auf demselben Laufwerk** ist ein reines Umbenennen.
* **Nichts blockiert die Oberfläche:** Ordner laden, Suchen und Kopieren laufen in Hintergrund-Threads.
* **ZIP parallel entpacken:** jeder Thread dekomprimiert eigene Einträge.

## Funktionen

* Tabs je Spalte, Zweispalten-Ansicht (Dual Pane)
* Breadcrumb-Adresszeile (Klick daneben = Pfad eintippen, `%USERPROFILE%` usw. wird aufgelöst)
* Sortierbare Detailansicht mit natürlicher Sortierung, Sofort-Filter, rekursive Suche (`*`/`?`)
* ZIP-Archive wie Ordner öffnen, Dateien daraus öffnen, kopieren und entpacken
* Kopieren/Einfügen kompatibel mit dem Windows Explorer (Zwischenablage), Drag & Drop hinein
* Papierkorb oder endgültig löschen, Umbenennen, Neuer Ordner, Eigenschaften-Dialog, „Öffnen mit"
* Automatisches Aktualisieren bei Änderungen im Ordner
* Seitenleiste mit Schnellzugriff, angehefteten Ordnern und Laufwerken samt Füllstand
* Dark Mode, Light Mode oder Windows-Einstellung folgen
* **Ordnervergleich** (⚖ Vergleichen): beide Spalten farbig markiert, inkl. Unterordnern; Angleichen per Klick (ersetzt nur ältere Dateien)
* **Speicheranalyse** (📊 Speicher, oder Rechtsklick auf Ordner/Laufwerk): wie TreeSize – Ordnerbaum nach Größe,
  größte Dateien, Dateitypen; Auswahl (Strg+Klick) per Rechtsklick, Knopf oder Entf / Umschalt+Entf in den Papierkorb oder endgültig löschen.
  Verknüpfungspunkte (Junctions) werden nicht verfolgt. Für Systemordner ohne Zugriff als Administrator starten.
* **Löschvorschläge** (Reiter 💡 Vorschläge in der Speicheranalyse): temporäre Dateien, Caches, Papierkorb,
  Absturzberichte und alte Protokolle, Windows-Update-Reste (grün = sicher, vorausgewählt), dazu
  Build-Ordner eigener Projekte (`node_modules`, Rust-`target`, Unity-`Library` …), alte Installer in Downloads,
  große alte Dateien und **doppelte Dateien** (gleicher Inhalt per Prüfsumme, die älteste Kopie bleibt;
  Programm- und Spieleordner werden ausgelassen). Gelb = bitte prüfen, nie vorausgewählt.
  Gelöscht wird nur nach Rückfrage.

## Updates

Ferrox sucht beim Start im Hintergrund nach einer neuen Version (GitHub-Releases von
[chrxscode/ferrox](https://github.com/chrxscode/ferrox/releases)); von Hand über **ℹ → Nach Updates suchen**.
Gibt es eine, zeigt Ferrox die Neuerungen und fragt nach. Erst nach Bestätigung wird die neue `Ferrox.exe`
geladen, auf Größe und SHA-256-Prüfsumme geprüft, gegen die laufende EXE getauscht und Ferrox neu gestartet –
Einstellungen und Tabs bleiben erhalten. Liegt Ferrox in einem Ordner ohne Schreibrechte (z. B. Programme),
das Update einmal mit „Als Administrator ausführen“ starten. Abschalten: ℹ oder ⚙ → „Beim Start suchen“.

## Administratorrechte

Startet Ferrox ohne Adminrechte, fragt es, ob es sich als Administrator neu starten soll (UAC-Abfrage) –
sonst klappen z. B. Änderungen in Systemordnern oder das Bereinigen von Windows-Update-Resten nicht.
„Nicht mehr fragen“ schaltet die Frage ab; über ℹ lässt sie sich wieder einschalten oder Ferrox jederzeit
als Administrator neu starten. Als Administrator funktioniert Ziehen & Ablegen aus dem normalen Explorer
nicht (Windows-Sicherheit).

## Tastenkürzel

| Taste | Aktion |
|---|---|
| Strg+T / Strg+W | Tab öffnen / schließen |
| Strg+Tab | Nächster Tab |
| Strg+L | Adresse eingeben |
| Strg+F | Filter; Enter darin = Unterordner durchsuchen, Esc beendet |
| Strg+C / X / V | Kopieren / Ausschneiden / Einfügen |
| F5 / F6 | In andere Spalte kopieren / verschieben (Zweispaltig), sonst F5 = Aktualisieren |
| Tab | Spalte wechseln |
| F2 | Umbenennen |
| F7, Strg+Umschalt+N | Neuer Ordner |
| Entf / Umschalt+Entf | Papierkorb / endgültig löschen |
| Alt+← / → / ↑, Rücktaste | Zurück / Vor / Übergeordneter Ordner |
| Buchstaben tippen | Zum passenden Eintrag springen |

## Bauen

```powershell
cargo build --release              # target\release\Ferrox.exe
.\build-portable.ps1                # dist\Ferrox-portable-<version>.zip
cargo test --release                # Tests inkl. Kopier-Engine
python scripts\make_icon.py         # Icon neu erzeugen (assets\ferrox.ico/.png, braucht Pillow)
```

### Neue Version veröffentlichen

1. Version in `Cargo.toml` erhöhen und committen.
2. `.\release.ps1 -Notes "Was ist neu"` – baut, pusht, setzt das Tag `v<version>` und lädt
   `Ferrox.exe` (für den Updater) und das Portable-ZIP als GitHub-Release hoch.
