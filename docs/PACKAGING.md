# Paketierung & Desktop-Integration (Ubuntu 26.04 LTS, Wayland)

Dieses Dokument beschreibt das Paketierungs-Konzept von **merge-tracks** für **Ubuntu 26.04 LTS (64-bit, GNOME/Wayland)**.

---

## 1. Paketstruktur (`merge-tracks`)

Über `[package.metadata.deb]` in [`crates/merge-tracks-gui/Cargo.toml`](../crates/merge-tracks-gui/Cargo.toml) entsteht ein kombiniertes `.deb`-Paket **`merge-tracks`** (MIT-Lizenz), das CLI, Wayland-GUI und Desktop-Integration bündelt:

| Datei im Paket | Zweck |
|---|---|
| `/usr/bin/merge-tracks` | CLI (`merge-tracks-cli`) inkl. `api-key`-Subcommand |
| `/usr/bin/merge-tracks-gui` | Native GTK4/Libadwaita/Relm4-Wayland-GUI |
| `/usr/share/applications/io.github.longliveenduro.mergetracks.desktop` | GNOME-Starter, Dock-Zuordnung (`StartupWMClass`) & Benachrichtigungskennung |
| `/usr/share/metainfo/io.github.longliveenduro.mergetracks.metainfo.xml` | AppStream-Metadaten (inkl. `desktop-application`, Lizenz, Branding, Screenshots, `<replaces>` & Release) |
| `/usr/share/icons/hicolor/scalable/apps/io.github.longliveenduro.mergetracks.svg` | Skalierbares App-Icon (GNOME HIG) |
| `/usr/share/icons/hicolor/symbolic/apps/io.github.longliveenduro.mergetracks-symbolic.svg` | Monochromes Symbolic-Icon (Benachrichtigungen / Hochkontrast) |
| `/usr/share/doc/merge-tracks/Readme.md` | Nutzerdokumentation |
| `/usr/share/doc/merge-tracks/PACKAGING.md` | Paketierungs-Dokumentation |

*(Die Debian-/Ubuntu-Pakete `desktop-file-utils` und `hicolor-icon-theme` stellen `interest-noawait`-Trigger für `/usr/share/applications` und `/usr/share/icons/hicolor` bereit – daher sind keine eigenen `postinst`/`postrm`-Skripte nötig.)*

---

## 2. Abhängigkeiten

- **`Depends`:** `$auto` (automatisch via `ldd` durch `cargo-deb` ermittelt), `ffmpeg`, `libgtk-4-1`, `libadwaita-1-0`
- **`Recommends`:** `gnome-keyring`, `xdg-desktop-portal-gtk`, `gstreamer1.0-plugins-base`, `gstreamer1.0-plugins-good`, `gstreamer1.0-pipewire`

**Hinweis zum Keyring:** `merge-tracks-core` nutzt **`oo7`** (reines Rust) für den Freedesktop Secret Service (`org.freedesktop.secrets`, GNOME Keyring) sowie das XDG Secret Portal in Sandboxen. Es wird **keine** C-Abhängigkeit auf `libsecret-1-0` oder `libsecret-1-dev` benötigt; der Fallback auf `GEMINI_API_KEY` funktioniert auch ohne laufenden Keyring-Daemon.

---

## 3. Desktop-Benachrichtigungen

Bei abgeschlossenem Export sendet `merge-tracks-gui` eine Desktop-Benachrichtigung, sobald:
- das Hauptfenster nicht aktiv ist (`!window.is_active()`), **oder**
- der Export mindestens **10 Sekunden** gedauert hat.

Die Benachrichtigung enthält den Dateinamen, die Audiolänge, die Exportlaufzeit, das App-Icon sowie einen **„Zielordner öffnen“**-Button und fokussiert beim Anklicken das bestehende Fenster.

- **Installierte App / Sandbox:** `gio::Notification` (XDG Notification Portal bzw. `org.gtk.Notifications`).
- **Direkter Start via `cargo run` unter GNOME ohne `.desktop`-Datei:** automatischer asynchroner Fallback auf `notify-send` (`libnotify-bin`), da GNOME Shell `org.gtk.Notifications` ohne registrierten Starter still verwirft.

---

## 4. `.deb`-Paket bauen & validieren

Voraussetzungen zum Bauen auf Ubuntu 26.04:

```bash
sudo apt-get update
sudo apt-get install -y ffmpeg libgtk-4-dev libadwaita-1-dev pkg-config desktop-file-utils appstream
cargo install cargo-deb
```

Build und lokale Validierung über das bereitgestellte Skript:

```bash
./scripts/build-deb.sh
```

Das Skript prüft `.desktop` (`desktop-file-validate`) und AppStream (`appstreamcli validate --pedantic --strict --no-net`), baut beide Release-Binaries (`merge-tracks` und `merge-tracks-gui`), erzeugt `target/debian/merge-tracks_<version>-1_<arch>.deb` und gibt `dpkg-deb --info` aus.

### Baum-Validierung eines erzeugten Pakets

```bash
DEB_FILE="$(ls -1t target/debian/merge-tracks_*.deb | head -n 1)"
TMP_DIR="$(mktemp -d)"
dpkg-deb -x "${DEB_FILE}" "${TMP_DIR}"
appstreamcli validate-tree --no-net "${TMP_DIR}"
rm -rf "${TMP_DIR}"
```

*(In `.github/workflows/ci.yml` erzeugt der Job `packaging` dieses `.deb`-Paket automatisch bei jedem Push/PR und lädt es als Build-Artefakt `merge-tracks-deb-ubuntu` hoch.)*

---

## 5. Installation & Deinstallation

### Systemweit über `.deb` (empfohlen)

```bash
sudo apt install ./target/debian/merge-tracks_0.1.0-1_amd64.deb
```

Deinstallation:

```bash
sudo apt remove merge-tracks
```

### Benutzer-lokale Entwicklerinstallation (ohne `sudo` / ohne `cargo-deb`)

```bash
./scripts/install-desktop.sh
```

Installiert beide Binaries, `.desktop`-Datei (mit absolutem `Exec`-Pfad), SVG-Icons und AppStream-Metadaten nach `~/.local/` (oder über `PREFIX=/zielpfad`), ohne das System zu verändern. Deinstallation:

```bash
./scripts/uninstall-desktop.sh
```
