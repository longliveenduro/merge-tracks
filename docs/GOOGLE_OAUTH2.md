# Google Docs OAuth2 einrichten (private Dokumente)

Mit der optionalen OAuth2-Integration kann **merge-tracks** auch private Google Docs als Transcript abrufen, ohne dass das Dokument per Link öffentlich freigegeben werden muss.

> **Grundprinzip („Öffentlich zuerst“):**
> - **Öffentlich geteilte Google Docs** und **lokale `.txt`- / `.md`-Dateien** funktionieren unverändert ohne OAuth2 und ohne Zugriff auf den System-Keyring.
> - Erst wenn ein öffentlicher Export auf `401`, `403` oder eine Google-Anmeldeseite weiterleitet, nutzt **merge-tracks** automatisch die im System-Keyring gespeicherte Google-OAuth2-Anmeldung – je nach gewähltem Scope über die **Google Drive Export-API** (`drive.readonly`, Standard) oder datensparsamer über die **Google Docs API v1** (`documents.readonly`, auch für Dokumente > 10 MB und Multi-Tab-Dokumente).

---

## 1. Voraussetzungen

- Ein laufender **System-Keyring** (`org.freedesktop.secrets`, z. B. GNOME Keyring auf Ubuntu 26.04 LTS, oder XDG Secret Portal in Sandboxen). OAuth2-Tokens werden **ausschließlich** im System-Keyring gespeichert (kein unverschlüsselter Datei-Fallback).
  Ohne verfügbaren Keyring brechen Anmeldung in GUI und CLI (`google-auth login`) sauber ab; nutze in diesem Fall die öffentliche Link-Freigabe oder eine lokal gespeicherte `.txt`-/.md-Datei (`--transcript-file` bzw. Dateiauswahl in der GUI).
- Ein eigenes **Google-Cloud-Projekt** (kostenlos) mit einem OAuth-Client vom Typ **Desktop-App**.

---

## 2. Google Cloud Console einrichten (einmalig)

1. In der [Google Cloud Console](https://console.cloud.google.com/) ein neues Projekt anlegen (oder ein bestehendes auswählen).
2. Unter **APIs & Dienste → Bibliothek** die benötigte API suchen und **Aktivieren**:
   - Für den Standard-Scope `drive.readonly`: **Google Drive API** aktivieren (`files.export`).
   - Für den datensparsamen Scope `documents.readonly` (auch > 10 MB & Multi-Tab): **Google Docs API** aktivieren (`documents.get`).
   *(Beide APIs können im selben Cloud-Projekt gleichzeitig aktiviert sein.)*
3. Unter **Google Auth Platform / OAuth-Zustimmungsbildschirm**:
   - Zielgruppe **Extern** (oder **Intern** bei Google Workspace) wählen und Anwendungsname sowie Support-E-Mail eintragen.
   - Im Bereich **Datenzugriff / Scopes** den gewünschten **nur lesenden** Scope (oder beide) hinzufügen:
     - `https://www.googleapis.com/auth/drive.readonly` *(Standard: Drive Export-API, bis 10 MB)*
     - `https://www.googleapis.com/auth/documents.readonly` *(Optional/datensparsam: Google Docs API v1, > 10 MB)*
   - Unter **Testnutzer** die eigene Google-E-Mail-Adresse hinzufügen (solange der Status auf *Testing* steht).
   - **Wichtiger Hinweis (Testing-Modus):** Google lässt Refresh-Tokens von Apps im Status *Testing* automatisch nach **7 Tagen** ablaufen (`invalid_grant`). Danach genügt ein einfaches **„Erneut anmelden“** in der GUI bzw. `merge-tracks google-auth login` in der CLI (ohne erneute Dateiauswahl / `--credentials`).
4. Unter **Clients / Anmeldedaten → Anmeldedaten erstellen → OAuth-Client-ID**:
   - Anwendungstyp **Desktop-App** wählen (*nicht* „Webanwendung“).
   - Die erzeugte `client_secret_*.json` herunterladen.

---

## 3. Anmeldung über die Wayland-GUI (`merge-tracks-gui`)

Die komplette Verwaltung (Status, Anmeldung, Re-Login und Abmeldung) ist ohne Terminal direkt in der nativen Wayland-GUI im Tab **„Vorbereitung“ → „Google Docs OAuth2“** integriert:

- **Passiver Status beim Start:** Beim Öffnen prüft die GUI den System-Keyring passiv ohne Entsperr-Dialog. Angezeigt werden Status, maskierte Client-ID, der aktive Scope (`drive.readonly` oder `documents.readonly`) sowie der Zustand von Access- und Refresh-Token. Ist der Keyring gesperrt, erscheint ein Button **„Entsperren“**.
- **Scope wählen & wechseln:** Über das Dropdown **„Zugriffs-Scope“** lässt sich zwischen **`drive.readonly` (Standard, ≤ 10 MB)** und **`documents.readonly` (Docs API, > 10 MB)** wählen. Beim Wechsel nach bereits erfolgter Anmeldung weist die GUI auf **„Erneut anmelden“** hin, um den neuen Scope im System-Keyring zu übernehmen.
- **Anmelden über Portal-Dateidialog:** Über **„Anmelden…“** wird die heruntergeladene `client_secret_*.json` (Desktop-App) per nativem `xdg-desktop-portal`-Dialog (`gtk::FileDialog`) gewählt. Anschließend startet der Loopback-Flow (`PKCE S256`) asynchron im Hintergrund-Worker und öffnet die Login-URL über `xdg-desktop-portal` (`gtk::UriLauncher`) im Standardbrowser.
- **Abbruch & Fallback-URL:** Während auf die Rückmeldung im Browser gewartet wird, zeigt die GUI den Button **„Abbrechen“** sowie die temporäre Login-URL (inkl. **„Im Browser öffnen“** und **„URL kopieren“**), falls der Browser nicht automatisch gestartet werden kann.
- **Erneut anmelden ohne Dateiauswahl:** Nach Ablauf/Widerruf (z. B. nach 7 Tagen im Google-Testing-Modus) genügt ein Klick auf **„Erneut anmelden“** (nutzt die gespeicherte Client-Konfiguration im Keyring bzw. Umgebungsvariablen; über **„JSON wählen…“** lässt sich jederzeit eine andere Datei auswählen).
- **Abmelden:** Der Button **„Abmelden“** fragt zunächst per Bestätigungsdialog nach, widerruft das Token direkt bei Google und entfernt den Eintrag aus dem System-Keyring. Schlägt der Remote-Widerruf fehl (z. B. offline), wird der lokale Keyring-Eintrag dennoch entfernt und ein Hinweis angezeigt.
- **Keine Secrets in GUI-Dateien:** Client-Secrets, Tokens und die Login-URL erscheinen weder in `last-inputs.toml` noch in Logs oder `Debug`-Ausgaben.

---

## 4. Anmeldung über die CLI (`merge-tracks google-auth`)

```bash
# Einmalige Anmeldung mit heruntergeladener Desktop-App-JSON (PKCE S256 + Loopback 127.0.0.1)
# Standard-Scope: drive.readonly (Google Drive Export-API, bis 10 MB)
merge-tracks google-auth login --credentials ~/Downloads/client_secret_....json

# Datensparsamer Scope: documents.readonly (Google Docs API v1, Multi-Tab & > 10 MB)
merge-tracks google-auth login --credentials ~/Downloads/client_secret_....json --scope documents.readonly

# Alternative ohne JSON-Datei (Client-Secret per stdin; leer für PKCE ohne Secret)
merge-tracks google-auth login --client-id "<CLIENT_ID>" --client-secret-stdin

# Alternative ohne automatischen Browser-Start (URL wird nur ausgegeben)
merge-tracks google-auth login --credentials ~/Downloads/client_secret_....json --no-browser

# Erneute Anmeldung nach Ablauf/Widerruf (nutzt gespeicherte Client-ID/-Secret und Scope aus dem Keyring)
merge-tracks google-auth login

# Scope bei bestehender Anmeldung wechseln (ohne erneute Angabe von --credentials)
merge-tracks google-auth login --scope documents.readonly
merge-tracks google-auth login --scope drive.readonly

# Status prüfen (passiv, ohne Entsperr-Dialog; zeigt unterstützte Scopes und aktiven API-Modus)
merge-tracks google-auth status

# Token bei Google widerrufen und aus dem System-Keyring entfernen
merge-tracks google-auth logout

# Nur lokal aus dem Keyring entfernen (z. B. ohne Internetverbindung)
merge-tracks google-auth logout --local-only
```

Unterstützte Umgebungsvariablen (alternativ zu `--credentials` / `--client-id`):

- `MERGE_TRACKS_GOOGLE_CLIENT_ID`
- `MERGE_TRACKS_GOOGLE_CLIENT_SECRET` (optional)

### Nutzung in CLI und Wayland-GUI

Nach erfolgreicher Anmeldung (per GUI **oder** `merge-tracks google-auth login`) nutzen sowohl **`merge-tracks-gui`** (Wayland-GUI) als auch **`merge-tracks`** (CLI) denselben System-Keyring-Eintrag automatisch als Fallback für private Google Docs. Abgelaufene Access-Tokens werden im Hintergrund über das gespeicherte Refresh-Token erneuert und wieder im Keyring aktualisiert.

---

## 5. Verwendete APIs, Scope-Abgrenzung & Limits

| Eigenschaft | `drive.readonly` (Standard) | `documents.readonly` (Docs API) |
|---|---|---|
| **Scope-URL** | `https://www.googleapis.com/auth/drive.readonly` | `https://www.googleapis.com/auth/documents.readonly` |
| **API-Endpunkt** | `GET https://www.googleapis.com/drive/v3/files/{fileId}/export?mimeType=text/plain` | `GET https://docs.googleapis.com/v1/documents/{documentId}?includeTabsContent=true&suggestionsViewMode=PREVIEW_WITHOUT_SUGGESTIONS` |
| **Cloud-API** | Google Drive API | Google Docs API |
| **Zugriffsbreite** | Lesezugriff auf Dateien in Google Drive | Nur Lesezugriff auf Google Docs (datensparsamer) |
| **Dokumentgröße** | Begrenzt auf **10 MB** (`exportSizeLimitExceeded`) | Kein 10-MB-Exportlimit (Roh-JSON bis `8 × max_bytes`, extrahierter Text bis `max_bytes`, Standard 32 MiB) |
| **Formatierung / Tabs** | Identisch zum öffentlichen `text/plain`-Export | Strukturierter JSON-Extractor über Absätze, Tabellen, Smart Chips & verschachtelte `childTabs` (automatische `tableOfContents`-Blöcke werden übersprungen) |

- **Hinweis zu `drive.file`:** `drive.file` gewährt nur Zugriff auf Dateien, die die App selbst erstellt oder per Google Picker geöffnet hat, und wird daher nicht genutzt.
- **Hinweis zu gespeicherten Scopes:** Enthält ein Token sowohl einen Docs- als auch einen Drive-Scope, bevorzugt **merge-tracks** automatisch die Google Docs API v1 (`documents.readonly`).

### Migration von `drive.readonly` auf `documents.readonly`

1. In der Google Cloud Console die **Google Docs API** aktivieren.
2. Im OAuth-Zustimmungsbildschirm den Scope `https://www.googleapis.com/auth/documents.readonly` hinzufügen (und optional `drive.readonly` entfernen).
3. Bestehende Anmeldung ohne erneute JSON-Datei aktualisieren:
   - **CLI:** `merge-tracks google-auth login --scope documents.readonly`
   - **GUI:** Im Tab **„Vorbereitung“ → „Google Docs OAuth2“** unter **„Zugriffs-Scope“** auf **`documents.readonly (Docs API, > 10 MB)`** stellen und **„Erneut anmelden“** klicken.
4. Bei späteren Re-Logins (z. B. nach 7 Tagen im Google-Testing-Modus) bleibt `documents.readonly` automatisch erhalten.
5. **Rollback:** Mit `--scope drive.readonly` bzw. Auswahl von **`drive.readonly`** in der GUI und erneutem Login lässt sich jederzeit zurückwechseln.

---

## 6. Datenschutz- & Sicherheitshinweise

- **Loopback + PKCE S256 + CSRF-`state`:** Die Anmeldung bindet temporär einen freien Port auf `127.0.0.1` (`http://127.0.0.1:<port>/callback`), nutzt PKCE (`S256`) und prüft einen zufälligen `state`-Wert in konstanter Zeit.
- **Kein Drittanbieter-Server:** Sämtliche OAuth2-Anfragen gehen ausschließlich direkt an `accounts.google.com`, `oauth2.googleapis.com`, `www.googleapis.com` (Drive Export-API) und `docs.googleapis.com` (Google Docs API v1).
- **Speicherung im System-Keyring:** Client-ID, optionales Client-Secret, Access-Token und Refresh-Token liegen getrennt vom Gemini-API-Key unter dem Account-Attribut `google-oauth2` im Freedesktop Secret Service (`oo7`). Sie erscheinen niemals in Logs, `Debug`-Ausgaben, TOML-Konfigurationsdateien oder Fehlermeldungen.
- **Aufräumen nach dem Import:** Nach erfolgreicher Anmeldung per GUI oder `google-auth login --credentials ...` kann die heruntergeladene `client_secret_*.json`-Datei sicher gelöscht werden – für spätere Re-Logins genügt **„Erneut anmelden“** in der GUI bzw. `merge-tracks google-auth login`.
- **Widerruf:** **„Abmelden“** in der GUI bzw. `merge-tracks google-auth logout` widerruft das Token direkt bei Google und löscht den Keyring-Eintrag. Zusätzlich kann der Zugriff jederzeit in den [Google-Kontoeinstellungen](https://myaccount.google.com/permissions) entzogen werden.
- **Hinweis zur Analyse:** Wie bei öffentlichen Dokumenten oder lokalen Transcripts wird nur der extrahierte Kapiteltext zur Analyse an die konfigurierte Gemini API gesendet (niemals das gesamte Buch oder OAuth2-Tokens).
