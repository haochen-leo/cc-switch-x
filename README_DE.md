<div align="center">

# CC Switch X

**In Codex Modelle aus einem gemeinsamen Menü wählen und in Claude Code jeder Modellrolle einen Anbieter zuweisen.**

[![Version](https://img.shields.io/github/v/release/haochen-leo/cc-switch-x?include_prereleases&color=blue&label=version)](https://github.com/haochen-leo/cc-switch-x/releases)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/haochen-leo/cc-switch-x/releases)
[![Built with Tauri](https://img.shields.io/badge/built%20with-Tauri%202-orange.svg)](https://tauri.app/)
[![Downloads](https://img.shields.io/github/downloads/haochen-leo/cc-switch-x/total)](https://github.com/haochen-leo/cc-switch-x/releases)

[English](README.md) · [简体中文](README_ZH.md) · [日本語](README_JA.md) · Deutsch

**[Beta herunterladen](https://github.com/haochen-leo/cc-switch-x/releases) · [Installation](#installation) · [Schnellstart](#schnellstart) · [Versionshinweise](docs/release-notes/v0.1.0-beta.14-en.md) · [Handbuch](docs/user-manual/en/README.md)**

</div>

CC Switch X ist ein unabhängiger, inoffizieller Fork von [CC Switch](https://github.com/farion1231/cc-switch) 3.20.4. Er übernimmt die Anbieterverwaltung, den Wechsel über das Tray-Menü, MCP, Prompts und Skills und erweitert das Routing und die Protokollunterstützung.

- **Modellauswahl in Codex** — Kombinieren Sie offizielle Modelle und Modelle von Drittanbietern in einer Liste. Einzelne Modelle lassen sich ausblenden. Der lokale Proxy leitet Anfragen an den jeweils zuständigen Anbieter weiter.
- **Rollen in Claude Code** — Sie können Opus und Sonnet beim Hauptanbieter belassen und Hintergrundaufgaben von Haiku an einen anderen Anbieter senden. Anzeigename und angefordertes Modell sind pro Rolle getrennt einstellbar.
- **Protokolle und Ausfallschutz** — Der lokale Proxy verarbeitet Werkzeugaufrufe und Streaming für Responses, Chat Completions und Anthropic Messages. Bei HTTP 429 sind verzögerte Wiederholungen möglich. Auch Schutzschaltungen und Failover nach Priorität lassen sich konfigurieren.
- **Sitzungen und Nutzung** — Öffnen Sie komprimierte Codex-Sitzungen und prüfen Sie in Antigravity Ihr Google-Kontingent sowie die Nutzung über CLI und Desktop. Aus der Ursprungssitzung übernommene Schritte zählen nur einmal.

## Screenshots

Die Bilder stammen aus beta.5. In der aktuellen Version ist der Schalter für automatisches Failover ausgeblendet, solange Multi-model aktiv ist.

| Modellrollen in Claude Code zuweisen | Modellquellen in Codex auswählen |
| :---: | :---: |
| ![Modellrollen in Claude Code zuweisen](assets/screenshots/claude-models-en.png) | ![Modellquellen in Codex auswählen](assets/screenshots/codex-models-en.png) |

**Offizielle Modelle und Drittanbieter in der Codex-Desktop-App**

![Offizielle Modelle und Drittanbieter in der Codex-Desktop-App](assets/screenshots/codex-model-picker-en.png)

## Installation

Wählen Sie unter [GitHub Releases](https://github.com/haochen-leo/cc-switch-x/releases) die neueste Version im Format `v0.1.0-beta.N` und öffnen Sie **Assets**. Der Eintrag `updater` enthält nur das Manifest für die integrierte Updatefunktion.

| System | Passendes Paket |
| --- | --- |
| macOS ab 12 | `macOS.dmg` oder `macOS.zip` für Intel und Apple Silicon. |
| Windows ab 10 | `Windows.msi` für x64 oder `Windows-arm64.msi` für ARM64. Für die portable Version wählen Sie die passende `Portable.zip`. |
| Linux | Wählen Sie `x86_64` oder `arm64`, dann `.deb` für Debian / Ubuntu, `.rpm` für Fedora / openSUSE oder `.AppImage`. |

Beenden Sie die App vor dem Update und sichern Sie `~/.cc-switch-x`. Ab beta.10 können Sie in den Einstellungen unter **About** nach Updates suchen. Für beta.9 und ältere Versionen sowie die portable Windows-Version ist ein manueller Download erforderlich.

Prüfen Sie die Dateien mit `SHA256SUMS.txt` aus derselben Version. Die macOS-App hat eine Ad-hoc-Signatur ohne Apple-Notarisierung. Die Windows-Installationspakete sind unsigniert. Beim ersten Start kann eine Warnung erscheinen.

## Schnellstart

Wählen Sie oben die gewünschte App. Fügen Sie über **+** einen Anbieter hinzu oder importieren Sie eine vorhandene Konfiguration.

- **Codex** — Wählen Sie im Menü neben **Multi-model** die Quellen aus. Deaktivieren Sie das automatische Failover und aktivieren Sie dann **Multi-model**. X übernimmt das lokale Routing für Codex. Beenden Sie Codex vollständig und starten Sie es erneut, um die Modellliste zu laden. Schalten Sie Multi-model aus, bevor Sie einen einzelnen Anbieter auswählen, das Routing beenden oder Failover aktivieren.
- **Claude Code** — Bearbeiten Sie den Anbieter unter **Model Mapping**. Aktivieren Sie für die Zuordnung nach Rollen **Model Routing Provider** und das lokale Routing für Claude Code. Rollen ohne eigene Zuordnung verwenden den aktiven Anbieter.
- **Antigravity** — Nutzen Sie die Google-Anmeldung oder konfigurieren Sie ein Gateway eines Drittanbieters. Starten Sie Antigravity nach dem Wechsel neu. Für die Abfrage des Google-Kontingents benötigen Sie die `agy`-CLI mit einem angemeldeten Konto.

> **Umstieg von CC Switch** — Beim ersten Start kann X ausgewählte Einstellungen aus einer kompatiblen Datenbank der offiziellen Version übernehmen. Die Quelldatenbank wird nur gelesen. X verwendet `~/.cc-switch-x` und standardmäßig Port `15722`. Beide Apps können dieselbe Client-Konfiguration ändern. Verwalten Sie daher jeden Client immer nur mit einer der beiden Apps. [Import und Datentrennung](docs/cc-switch-x-maintenance.md)

## FAQ

<details>
<summary><strong>Welche Apps werden unterstützt?</strong></summary>

Claude Code, Claude Desktop, Codex, Gemini CLI, Grok Build, OpenCode, OpenClaw, Hermes, Pi, MiniMax Code und Antigravity. Der Funktionsumfang ist je nach App unterschiedlich. Der lokale Proxy kann Anfragen von Claude Code, Codex, Gemini CLI und Grok Build übernehmen. Claude Desktop hat eigene Routing-Einstellungen.

</details>

<details>
<summary><strong>Warum bleibt das bisherige Modell aktiv?</strong></summary>

Prüfen Sie, ob der neue Anbieter aktiv ist. Claude Code kann bei aktivem lokalem Routing im laufenden Betrieb wechseln. Lädt der Client seine Einstellungen nur beim Start, starten Sie ihn neu. Im Modus Multi-model wählen Sie das Modell direkt in Codex aus.

</details>

<details>
<summary><strong>Wie übernehme ich Plugin-Einstellungen für weitere Anbieter?</strong></summary>

Öffnen Sie beim Bearbeiten eines Anbieters den Bereich für die gemeinsame Konfiguration und extrahieren Sie die aktuellen Einstellungen. Prüfen Sie das Ergebnis, bevor Sie es bei weiteren Anbietern anwenden. Lassen Sie anbieterspezifische Schlüssel und Adressen aus der gemeinsamen Konfiguration heraus.

</details>

<details>
<summary><strong>Wie entferne ich den aktiven Anbieter oder wechsle zur offiziellen Anmeldung?</strong></summary>

Bei Apps mit nur einem aktiven Anbieter wechseln Sie vor dem Löschen zu einem anderen Anbieter. Für die offizielle Anmeldung wählen Sie die offizielle Vorlage und folgen den Hinweisen des Clients. Schalten Sie in Codex zuerst Multi-model aus.

</details>

<details>
<summary><strong>Wo werden meine Daten gespeichert?</strong></summary>

- **Datenbank**: `~/.cc-switch-x/cc-switch.db` (SQLite — Anbieter, MCP, Prompts, Skills)
- **Lokale Einstellungen**: `~/.cc-switch-x/settings.json` (gerätebezogene UI-Einstellungen)
- **Backups**: `~/.cc-switch-x/backups/` (automatisch rotiert, standardmäßig die 10 neuesten)
- **Skills**: `~/.cc-switch-x/skills/` (standardmäßig per Symlink mit den entsprechenden Apps verbunden)
- **Skill-Backups**: `~/.cc-switch-x/skill-backups/` (vor der Deinstallation automatisch erstellt, behält die 20 neuesten)

</details>

<details>
<summary><strong>Linux (Wayland + NVIDIA): Klicks im Webinhalt reagieren nicht, schwarzer Bildschirm beim Größenändern</strong></summary>

Das AppImage erzwingt `GDK_BACKEND=x11` (XWayland), um einen historischen nativen Wayland-Absturz zu vermeiden. Auf neueren Wayland-+-NVIDIA-Systemen kann das dazu führen, dass der Webinhalt nicht anklickbar ist (die Titelleisten-Schaltflächen funktionieren weiterhin) und das Fenster beim Größenändern schwarz wird. Starten Sie mit dem optionalen Notausgang, um zu nativem Wayland zu wechseln:

```bash
CC_SWITCH_GDK_BACKEND=wayland ./CC-Switch-X-*.AppImage
```

Wenn Sie über ein Desktop-Symbol starten, fügen Sie es der `Exec=`-Zeile der `.desktop`-Datei hinzu (z. B. `env CC_SWITCH_GDK_BACKEND=wayland /pfad/zum/AppImage`) oder setzen Sie es in Ihrer Sitzungsumgebung. Die Variable ist generisch: Auf Tiling-Wayland-Compositors (sway/Hyprland), bei denen Klicks nicht reagieren, versuchen Sie umgekehrt `CC_SWITCH_GDK_BACKEND=x11`. Bleibt sie ungesetzt, bleibt das Standardverhalten erhalten.

</details>

## Entwicklung und Architektur

Das [englische Handbuch](docs/user-manual/en/README.md) beschreibt MCP, Prompts, Skills, Sitzungen und Cloud-Synchronisierung. Für Pakete, Verzeichnisse und Ports von X gelten die Angaben auf dieser Seite. [Upstream-Changelog](CHANGELOG.md)

<details>
<summary><strong>Architekturüberblick</strong></summary>

### Designprinzipien

```
┌─────────────────────────────────────────────────────────────┐
│                    Frontend (React + TS)                    │
│  ┌─────────────┐  ┌──────────────┐  ┌──────────────────┐    │
│  │ Components  │  │    Hooks     │  │  TanStack Query  │    │
│  │   (UI)      │──│ (Bus. Logic) │──│   (Cache/Sync)   │    │
│  └─────────────┘  └──────────────┘  └──────────────────┘    │
└────────────────────────┬────────────────────────────────────┘
                         │ Tauri IPC
┌────────────────────────▼────────────────────────────────────┐
│                  Backend (Tauri + Rust)                     │
│  ┌─────────────┐  ┌──────────────┐  ┌──────────────────┐    │
│  │  Commands   │  │   Services   │  │  Models/Config   │    │
│  │ (API Layer) │──│ (Bus. Layer) │──│     (Data)       │    │
│  └─────────────┘  └──────────────┘  └──────────────────┘    │
└─────────────────────────────────────────────────────────────┘
```

**Kern-Designmuster**

- **Zweischichtiger Speicher**: SQLite für synchronisierbare Daten, JSON für gerätebezogene Einstellungen
- **Bidirektionale Synchronisierung**: Schreiben in Live-Dateien beim Umschalten, Backfill aus den Live-Dateien beim Bearbeiten des aktiven Anbieters
- **Atomare Schreibvorgänge**: Das Muster aus temporärer Datei + Umbenennen verhindert die Beschädigung von Konfigurationen
- **Nebenläufigkeitssicher**: Eine durch Mutex geschützte Datenbankverbindung vermeidet Race Conditions
- **Geschichtete Architektur**: Klare Trennung (Commands → Services → DAO → Database)

**Schlüsselkomponenten**

- **ProviderService**: Anbieter-CRUD, Umschaltung, Backfill, Sortierung
- **McpService**: Verwaltung von MCP-Servern, Import/Export, Synchronisierung von Live-Dateien
- **ProxyService**: Lokaler Proxy-Modus mit Hot-Switching und Formatkonvertierung
- **SessionManager**: Durchsuchen des Gesprächsverlaufs über alle unterstützten Apps hinweg
- **ConfigService**: Konfigurations-Import/-Export, Backup-Rotation
- **SpeedtestService**: Messung der Latenz von API-Endpunkten

</details>

<details>
<summary><strong>Entwicklungsleitfaden</strong></summary>

### Umgebungsanforderungen

- Node.js 22.12.0 ([`.node-version`](.node-version))
- pnpm 10.12.3 ([`package.json`](package.json))
- Rust 1.95 ([`rust-toolchain.toml`](rust-toolchain.toml))
- Tauri CLI 2 (`pnpm tauri`)

### Entwicklungsbefehle

```bash
# Abhängigkeiten installieren
pnpm install --frozen-lockfile

# Entwicklungsmodus (Hot Reload)
pnpm dev

# Typprüfung
pnpm typecheck

# Code formatieren
pnpm format

# Codeformatierung prüfen
pnpm format:check

# Frontend-Unit-Tests ausführen
pnpm test:unit

# Tests im Watch-Modus ausführen (für die Entwicklung empfohlen)
pnpm test:unit:watch

# Anwendung bauen
pnpm build

# Debug-Version bauen
pnpm tauri build --debug
```

### Entwicklung des Rust-Backends

```bash
cd src-tauri

# Rust-Code formatieren
cargo fmt

# Clippy-Prüfungen ausführen
cargo clippy

# Backend-Tests ausführen
cargo test

# Bestimmte Tests ausführen
cargo test test_name

# Tests mit dem Feature test-hooks ausführen
cargo test --features test-hooks
```

### Testleitfaden

**Frontend-Tests**:

- Verwendet **vitest** als Test-Framework
- Verwendet **MSW (Mock Service Worker)**, um Tauri-API-Aufrufe zu mocken
- Verwendet **@testing-library/react** für Komponententests

**Tests ausführen**:

```bash
# Alle Tests ausführen
pnpm test:unit

# Watch-Modus (automatische erneute Ausführung)
pnpm test:unit:watch

# Mit Coverage-Bericht
pnpm test:unit --coverage
```

### Tech-Stack

**Frontend**: React 18 · TypeScript · Vite · TailwindCSS 3.4 · TanStack Query v5 · react-i18next · react-hook-form · zod · shadcn/ui · @dnd-kit

**Backend**: Tauri 2 · Rust · serde · tokio · thiserror · tauri-plugin-updater/process/dialog/store/log

**Testing**: vitest · MSW · @testing-library/react

</details>

<details>
<summary><strong>Projektstruktur</strong></summary>

```
├── src/                        # Frontend (React + TypeScript)
│   ├── components/
│   │   ├── providers/          # Anbieterverwaltung
│   │   ├── mcp/                # MCP-Panel
│   │   ├── prompts/            # Prompts-Verwaltung
│   │   ├── skills/             # Skills-Verwaltung
│   │   ├── sessions/           # Session Manager
│   │   ├── proxy/              # Proxy-Modus-Panel
│   │   ├── openclaw/           # OpenClaw-Konfigurationspanels
│   │   ├── settings/           # Einstellungen (Terminal/Backup/About)
│   │   ├── deeplink/           # Deep-Link-Import
│   │   ├── env/                # Verwaltung von Umgebungsvariablen
│   │   ├── universal/          # App-übergreifende Konfiguration
│   │   ├── usage/              # Nutzungsstatistik
│   │   └── ui/                 # shadcn/ui-Komponentenbibliothek
│   ├── hooks/                  # Eigene Hooks (Geschäftslogik)
│   ├── lib/
│   │   ├── api/                # Tauri-API-Wrapper (typsicher)
│   │   └── query/              # TanStack-Query-Konfiguration
│   ├── i18n/                   # Internationalisierung
│   │   └── locales/            # Übersetzungen (zh/zh-TW/en/ja)
│   ├── config/                 # Presets (providers/mcp)
│   └── types/                  # TypeScript-Definitionen
├── src-tauri/                  # Backend (Rust)
│   └── src/
│       ├── commands/           # Tauri-Befehlsschicht (nach Domäne)
│       ├── services/           # Geschäftslogikschicht
│       ├── database/           # SQLite-DAO-Schicht
│       ├── proxy/              # Proxy-Modul
│       ├── session_manager/    # Sitzungsverwaltung
│       ├── deeplink/           # Deep-Link-Verarbeitung
│       └── mcp/                # MCP-Synchronisierungsmodul
├── tests/                      # Frontend-Tests
└── assets/                     # Screenshots & Partnerressourcen
```

</details>

## Mitwirken

Issues und Vorschläge sind willkommen!

Bitte stellen Sie vor dem Einreichen von PRs Folgendes sicher:

- Typprüfung besteht: `pnpm typecheck`
- Formatprüfung besteht: `pnpm format:check`
- Unit-Tests bestehen: `pnpm test:unit`

Eröffnen Sie für neue Funktionen bitte vor dem Einreichen eines PR ein Issue zur Diskussion. PRs für Funktionen, die nicht gut zum Projekt passen, können geschlossen werden.

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=haochen-leo/cc-switch-x&type=Date)](https://www.star-history.com/#haochen-leo/cc-switch-x&Date)

## Lizenz

MIT © Jason Young; CC Switch X-Erweiterungen © haochen-leo
