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
./scripts/verify-deb.sh "${DEB_FILE}"
```

*(In `.github/workflows/ci.yml` prüft der Job `packaging` zusätzlich die Release-Skripte via `./scripts/test-release-scripts.sh`, erzeugt das `.deb`-Paket automatisch bei jedem Push/PR, validiert es mit `./scripts/verify-deb.sh` und lädt es als Build-Artefakt `merge-tracks-deb-ubuntu` hoch.)*

### Release-Härtung (`trim-paths`)

In [`Cargo.toml`](../Cargo.toml) ist unter `[profile.release]` die seit Rust `1.101.0` stabilisierte Cargo-Option `trim-paths = "object"` aktiviert. Dadurch werden lokale und CI-Runner-Dateipfade (z. B. `/home/...`, `/home/runner/...`, `/.cargo/registry/...`, Sysroot- und Workspace-Pfade) aus den kompilierten Release-Binaries (`merge-tracks`, `merge-tracks-gui`) entfernt bzw. auf generische Präfixe (`/cargo/registry/...`, `/cargo/build-dir/...`, `/rustc/<hash>/...` und relative Workspace-Pfade) normalisiert.

- **Warum `"object"` statt `"all"`?** `"object"` bereinigt die ausgelieferten Executables und Bibliotheken (inkl. `file!()` und Debuginfo), lässt aber lokale Compiler-Diagnosen und IDE-Dateisprünge unverändert.
- **Keine `.trim-paths.json`-Dateien im Paket:** Beim Standard-Release-Profil (`debug = false`) erzeugt Cargo keine `.trim-paths.json`-Mapping-Dateien; zusätzlich nimmt `[package.metadata.deb].assets` in [`crates/merge-tracks-gui/Cargo.toml`](../crates/merge-tracks-gui/Cargo.toml) nur explizit benannte Dateien auf.
- **Automatische Absicherung:** `./scripts/verify-deb.sh` prüft beide Binaries im `.deb`-Paket per `strings -a` auf geleakte Build-Pfade sowie auf das Fehlen von `*.trim-paths.json`. `./scripts/test-release-scripts.sh` prüft zusätzlich die `trim-paths = "object"`-Konfiguration in `Cargo.toml`.

---

## 5. Installation & Deinstallation

### Systemweit über `.deb` (empfohlen)

```bash
sudo apt install ./target/debian/merge-tracks_0.3.0-1_amd64.deb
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

---

## 6. Automatisierter GitHub-Release-Prozess

Der Workflow [`.github/workflows/release.yml`](../.github/workflows/release.yml) erstellt bzw. ergänzt beim Push eines Versions-Tags automatisch ein GitHub Release inklusive `.deb`-Paket, `.sha256`-Prüfsumme und GitHub Build-Provenance-Attestation (SLSA). Dabei synchronisiert er `Cargo.toml`, `Cargo.lock` und `data/io.github.longliveenduro.mergetracks.metainfo.xml` automatisch auf die Tag-Version und committet die Aktualisierung zurück nach `main`.

- **Unterstützte Tags:** Sowohl `v*`-Tags (z. B. `v0.3.0`, `v0.4.0-rc.1`) als auch SemVer-Tags ohne führendes `v` (z. B. `0.3.0`, `0.4.0-rc.1`). Pre-Release-Tags (mit `-`, z. B. `-alpha.1`, `-rc.1`) werden automatisch als GitHub Pre-Release (`--prerelease`) bzw. in AppStream mit `type="development"` markiert.
- **Kein Draft-Umweg:** Nach bestandenen Prüfungen wird das Release direkt veröffentlicht; ein erneuter Workflow-Lauf auf demselben Tag aktualisiert Assets (`--clobber`) und Installationshinweise (`merge-release-notes.sh`) idempotent, ohne bestehende `## What's Changed`-Notes zu überschreiben.

### Standardweg: GitHub „Draft a new release“ (empfohlen)

1. Auf GitHub unter **Releases → Draft a new release** ein neues SemVer-Tag (z. B. `v0.3.0`) auf `main` anlegen, optional Release Notes generieren (**Generate release notes**) und auf **Publish release** klicken.
2. Der Release-Workflow aktualisiert `Cargo.toml`, `Cargo.lock` und `data/io.github.longliveenduro.mergetracks.metainfo.xml` automatisch per [`scripts/sync-release-version.sh`](../scripts/sync-release-version.sh), validiert alles, baut und attestiert das `.deb`-Paket mit der neuen Version, pusht den Versions-Commit nach `main` (und zieht das Tag nach, sofern es auf dem aktuellen `main`-Commit lag) und ergänzt im bestehenden Release die Assets sowie die Installations-, SHA256- und Attestation-Hinweise.

*(Alternativ löst auch `git tag -a v0.3.0 -m "Release v0.3.0" && git push origin v0.3.0` denselben Ablauf aus.)*

### Optionaler manueller Vorab-Weg (für handgeschriebene AppStream-Changelogs)

Wenn vor dem Taggen ein eigener DE/EN-`<release>`-Eintrag in der AppStream-Metainfo gepflegt werden soll:

1. `[workspace.package].version` in [`Cargo.toml`](../Cargo.toml) auf die neue SemVer-Version erhöhen (alle Workspace-Member erben `version.workspace = true`).
2. `Cargo.lock` aktualisieren (z. B. `cargo check --workspace`).
3. Neuen `<release version="0.3.0" date="YYYY-MM-DD">`-Eintrag als **obersten** (neuesten) Eintrag in [`data/io.github.longliveenduro.mergetracks.metainfo.xml`](../data/io.github.longliveenduro.mergetracks.metainfo.xml) ergänzen (ein bereits vorhandener oberster Eintrag mit derselben Version bleibt beim automatischen Lauf unverändert erhalten).
4. Änderungen per Pull Request nach `main` mergen, lokal mit `./scripts/verify-release-version.sh v0.3.0` prüfen und anschließend Tag setzen und pushen.

### Pipeline-Stufen (`release.yml`)

1. **`verify-version`:** Synchronisiert `Cargo.toml`, `Cargo.lock` und AppStream-Metainfo via `./scripts/sync-release-version.sh` auf die Tag-Version (schreibgeschützt, kein Git-Push), prüft Tag-Format und Konsistenz via `./scripts/verify-release-version.sh` sowie `desktop-file-validate` und `appstreamcli validate --pedantic --strict --no-net`.
2. **`ci`:** Ruft [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) via `workflow_call` auf und führt die vollständigen Qualitäts-Gates aus (`fmt`, `clippy`, `test`, `gui`, `msrv` / `Rust 1.101.0`, `complexity` / `lizard CCN <= 7`; `coverage` und doppeltes `packaging` werden übersprungen).
3. **`release`:** Arbeitet mit minimalen Job-Berechtigungen (`contents: write`, `id-token: write`, `attestations: write`; Top-Level bleibt `contents: read`). Synchronisiert und validiert die Versionsdateien nach dem Laden des `rust-cache`, baut die Release-Binaries mit `cargo build --release --locked` (inkl. `--version`-Smoke-Check für CLI und headless GUI), erzeugt das `.deb`-Paket via `cargo-deb`, prüft es inklusive Version und Dateibaum (`./scripts/verify-deb.sh --expected-version`), erzeugt die `.sha256`-Datei (mit Basisnamen für direktes `sha256sum -c`), signiert die `.deb`-Datei per SHA-gepinntem `actions/attest` (`v4.x`, `push-to-registry: false`) als SLSA Build-Provenance-Attestation, pusht den Versions-Commit per `./scripts/push-release-version.sh` zurück nach `main` (inkl. Nachziehen des Tags bzw. Worktree-Fallback mit `--if-newer`, falls `main` weitergelaufen ist) und veröffentlicht bzw. ergänzt das GitHub Release (inkl. idempotenter Zusammenführung der Release Notes via `./scripts/merge-release-notes.sh`).

> **Supply-Chain-Härtung der Workflows & Repository-Schutz:** Alle externen GitHub Actions in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) und [`.github/workflows/release.yml`](../.github/workflows/release.yml) sind auf unveränderliche 40-stellige Commit-SHAs mit Versionskommentar gepinnt (`dtolnay/rust-toolchain` mit explizit gepinntem `toolchain: "1.101.0"`, konsistent zu `rust-toolchain.toml` und `Cargo.toml`, `taiki-e/install-action` mit `fallback: none`). Dies wird sowohl automatisiert im CI durch `./scripts/test-release-scripts.sh` als auch serverseitig über die GitHub-Repository-Einstellung `sha_pinning_required` erzwungen (der lokale Reusable-Workflow-Aufruf `./.github/workflows/ci.yml` ist davon ausgenommen). [`.github/dependabot.yml`](../.github/dependabot.yml) erstellt wöchentlich gruppierte Update-PRs mit Cooldown für `github-actions` und `cargo`; zusätzlich sind auf GitHub **Dependabot Vulnerability Alerts** sowie **Dependabot Automated Security Updates** aktiviert.

### Installation aus einem GitHub Release

```bash
sha256sum -c merge-tracks_<version>-1_amd64.deb.sha256
# Optional (benötigt GitHub CLI "gh"): kryptografische Build-Herkunft prüfen (ab v0.2.1)
gh attestation verify merge-tracks_<version>-1_amd64.deb -R longliveenduro/merge-tracks
sudo apt install ./merge-tracks_<version>-1_amd64.deb
```

#### Strengere Workflow-Prüfung (optional)

Um neben der Sigstore-Signatur und dem Repository auch exakt den signierenden Workflow `.github/workflows/release.yml` zu pinnen (Standard-Prädikat: `https://slsa.dev/provenance/v1`):

```bash
gh attestation verify merge-tracks_<version>-1_amd64.deb \
  -R longliveenduro/merge-tracks \
  --signer-workflow longliveenduro/merge-tracks/.github/workflows/release.yml
```
