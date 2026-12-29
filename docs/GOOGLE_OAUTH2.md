# Google Docs OAuth2 einrichten (private Dokumente)

Mit der optionalen OAuth2-Integration kann **merge-tracks** auch private Google Docs als Transcript abrufen, ohne dass das Dokument per Link öffentlich freigegeben werden muss.

> **Grundprinzip („Öffentlich zuerst“):**
> - **Öffentlich geteilte Google Docs** und **lokale `.txt`- / `.md`-Dateien** funktionieren unverändert ohne OAuth2 und ohne Zugriff auf den System-Keyring.
> - Erst wenn ein öffentlicher Export auf `401`, `403` oder eine Google-Anmeldeseite weiterleitet, nutzt **merge-tracks** automatisch die im System-Keyring gespeicherte Google-OAuth2-Anmeldung über die **Google Drive Export-API**.

---

## 1. Voraussetzungen

- Ein laufender **System-Keyring** (`org.freedesktop.secrets`, z. B. GNOME Keyring auf Ubuntu 26.04 LTS, oder XDG Secret Portal in Sandboxen). OAuth2-Tokens werden **ausschließlich** im System-Keyring gespeichert (kein unverschlüsselter Datei-Fallback).
  Ohne verfügbaren Keyring bricht `google-auth login` sauber ab; nutze in diesem Fall die öffentliche Link-Freigabe oder eine lokal gespeicherte `.txt`-/.md-Datei (`--transcript-file`).
- Ein eigenes **Google-Cloud-Projekt** (kostenlos) mit einem OAuth-Client vom Typ **Desktop-App**.

---

## 2. Google Cloud Console einrichten (einmalig)

1. In der [Google Cloud Console](https://console.cloud.google.com/) ein neues Projekt anlegen (oder ein bestehendes auswählen).
2. Unter **APIs & Dienste → Bibliothek** die **Google Drive API** suchen und **Aktivieren**.
   *(Die Google Docs API wird aktuell nicht benötigt, da der Klartext-Export über `files.export` läuft.)*
3. Unter **Google Auth Platform / OAuth-Zustimmungsbildschirm**:
   - Zielgruppe **Extern** (oder **Intern** bei Google Workspace) wählen und Anwendungsname sowie Support-E-Mail eintragen.
   - Im Bereich **Datenzugriff / Scopes** den folgenden **nur lesenden** Scope hinzufügen:
     - `https://www.googleapis.com/auth/drive.readonly`
   - Unter **Testnutzer** die eigene Google-E-Mail-Adresse hinzufügen (solange der Status auf *Testing* steht).
   - **Wichtiger Hinweis (Testing-Modus):** Google lässt Refresh-Tokens von Apps im Status *Testing* automatisch nach **7 Tagen** ablaufen (`invalid_grant`). Danach genügt ein einfaches `merge-tracks google-auth login` (ohne erneute Angabe von `--credentials`).
4. Unter **Clients / Anmeldedaten → Anmeldedaten erstellen → OAuth-Client-ID**:
   - Anwendungstyp **Desktop-App** wählen (*nicht* „Webanwendung“).
   - Die erzeugte `client_secret_*.json` herunterladen.

---

## 3. Anmeldung über die CLI (`merge-tracks google-auth`)

```bash
# Einmalige Anmeldung mit heruntergeladener Desktop-App-JSON (PKCE S256 + Loopback 127.0.0.1)
merge-tracks google-auth login --credentials ~/Downloads/client_secret_....json

# Alternative ohne JSON-Datei (Client-Secret per stdin; leer für PKCE ohne Secret)
merge-tracks google-auth login --client-id "<CLIENT_ID>" --client-secret-stdin

# Alternative ohne automatischen Browser-Start (URL wird nur ausgegeben)
merge-tracks google-auth login --credentials ~/Downloads/client_secret_....json --no-browser

# Erneute Anmeldung nach Ablauf/Widerruf (nutzt gespeicherte Client-ID/-Secret aus dem Keyring)
merge-tracks google-auth login

# Status prüfen (passiv, ohne Entsperr-Dialog und ohne Geheimnisse auszugeben)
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

Nach erfolgreichem `merge-tracks google-auth login` nutzen sowohl **`merge-tracks`** (CLI) als auch **`merge-tracks-gui`** (Wayland-GUI) die gespeicherte Anmeldung automatisch als Fallback für private Google Docs. Abgelaufene Access-Tokens werden im Hintergrund über das gespeicherte Refresh-Token erneuert und wieder im Keyring aktualisiert.

---

## 4. Verwendete API, Scope & Limits

- **Endpunkt:** `GET https://www.googleapis.com/drive/v3/files/{fileId}/export?mimeType=text/plain`
- **Scope:** `https://www.googleapis.com/auth/drive.readonly` (nur lesender Zugriff, keine Schreib-/Löschrechte)
- **Warum `drive.readonly` statt `documents.readonly` oder `drive.file`?**
  - `drive.readonly` erlaubt den exakten Klartext-Export über `files.export?mimeType=text/plain` – identisch zum Format öffentlicher Google Docs.
  - `documents.readonly` funktioniert nicht mit `files.export` (`403 Forbidden`), und `drive.file` gewährt nur Zugriff auf Dateien, die die App selbst erstellt oder per Google Picker geöffnet hat.
- **Exportlimit (10 MB):** Die Google Drive Export-API begrenzt exportierte Dateien auf **10 MB**. Falls ein Dokument dieses Limit überschreitet (`exportSizeLimitExceeded`), bitte das Dokument in Google Docs lokal als `.txt` herunterladen und per `--transcript-file` (bzw. Dateiauswahl in der GUI) übergeben.

---

## 5. Datenschutz- & Sicherheitshinweise

- **Loopback + PKCE S256 + CSRF-`state`:** Die Anmeldung bindet temporär einen freien Port auf `127.0.0.1` (`http://127.0.0.1:<port>/callback`), nutzt PKCE (`S256`) und prüft einen zufälligen `state`-Wert in konstanter Zeit.
- **Kein Drittanbieter-Server:** Sämtliche OAuth2-Anfragen gehen ausschließlich direkt an `accounts.google.com`, `oauth2.googleapis.com` und `www.googleapis.com`.
- **Speicherung im System-Keyring:** Client-ID, optionales Client-Secret, Access-Token und Refresh-Token liegen getrennt vom Gemini-API-Key unter dem Account-Attribut `google-oauth2` im Freedesktop Secret Service (`oo7`). Sie erscheinen niemals in Logs, `Debug`-Ausgaben, TOML-Konfigurationsdateien oder Fehlermeldungen.
- **Aufräumen nach dem Import:** Nach erfolgreichem `google-auth login --credentials ...` kann die heruntergeladene `client_secret_*.json`-Datei sicher gelöscht werden – für spätere Re-Logins genügt `merge-tracks google-auth login`.
- **Widerruf:** `merge-tracks google-auth logout` widerruft das Token direkt bei Google und löscht den Keyring-Eintrag. Zusätzlich kann der Zugriff jederzeit in den [Google-Kontoeinstellungen](https://myaccount.google.com/permissions) entzogen werden.
- **Hinweis zur Analyse:** Wie bei öffentlichen Dokumenten oder lokalen Transcripts wird nur der extrahierte Kapiteltext zur Analyse an die konfigurierte Gemini API gesendet (niemals das gesamte Buch oder OAuth2-Tokens).
