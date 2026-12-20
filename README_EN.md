<div align="center">

# CC Switch X

**Pick models from one menu in Codex and route Claude Code requests by model role.**

[![Version](https://img.shields.io/github/v/release/haochen-leo/cc-switch-x?include_prereleases&color=blue&label=version)](https://github.com/haochen-leo/cc-switch-x/releases)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/haochen-leo/cc-switch-x/releases)
[![Built with Tauri](https://img.shields.io/badge/built%20with-Tauri%202-orange.svg)](https://tauri.app/)
[![Downloads](https://img.shields.io/github/downloads/haochen-leo/cc-switch-x/total)](https://github.com/haochen-leo/cc-switch-x/releases)

English · [简体中文](README_ZH.md) · [日本語](README_JA.md) · [Deutsch](README_DE.md)

**[Download Beta](https://github.com/haochen-leo/cc-switch-x/releases) · [Installation](#installation) · [Quick start](#quick-start) · [Release notes](docs/release-notes/v0.1.0-beta.14-en.md) · [User manual](docs/user-manual/en/README.md)**

</div>

CC Switch X is an independent, unofficial fork of [CC Switch](https://github.com/farion1231/cc-switch) 3.20.4. It builds on provider management, tray switching, MCP, prompts, and Skills with additional routing and protocol support.

- **Codex model picker** — Combine official and third-party providers in one list and hide individual models. The local proxy routes requests to the provider behind each model.
- **Claude Code routing** — Keep Opus and Sonnet on your primary provider and send background Haiku requests elsewhere. Set the display name and the requested model separately for each role.
- **Protocol support and recovery** — The local proxy handles tool calls and streaming across Responses, Chat Completions, and Anthropic Messages. Configure backoff for HTTP 429, circuit breakers, and priority-based failover.
- **Sessions and usage** — Read compressed Codex sessions, check your Google quota in Antigravity, and track CLI and desktop usage. Steps inherited by an Antigravity fork count only once.

## Screenshots

Screenshots from beta.5. The current version hides automatic failover while Multi-model is active.

| Assign Claude Code roles | Select Codex model sources |
| :---: | :---: |
| ![Assign Claude Code roles](assets/screenshots/claude-models-en.png) | ![Select Codex model sources](assets/screenshots/codex-models-en.png) |

**Official and third-party models in the Codex desktop app**

![Official and third-party models in the Codex desktop app](assets/screenshots/codex-model-picker-en.png)

## Installation

Open [GitHub Releases](https://github.com/haochen-leo/cc-switch-x/releases), select the newest `v0.1.0-beta.N` release, and expand **Assets**. The `updater` entry contains only the in-app update manifest.

| Platform | Choose a package |
| --- | --- |
| macOS 12+ | Use `macOS.dmg` or `macOS.zip` on both Intel and Apple silicon. |
| Windows 10+ | Use `Windows.msi` for x64 or `Windows-arm64.msi` for ARM64. For a portable install, choose the matching `Portable.zip`. |
| Linux | Choose `x86_64` or `arm64`, then `.deb` for Debian / Ubuntu, `.rpm` for Fedora / openSUSE, or `.AppImage`. |

Quit the app and back up `~/.cc-switch-x` before upgrading. From beta.10 onward, check for updates in **Settings → About**. Download updates manually for beta.9 and earlier or for Windows portable builds.

Verify downloads against the release’s `SHA256SUMS.txt`. macOS builds use ad-hoc signing without Apple notarization. Windows installers are unsigned. Your system may show a warning on first launch.

## Quick start

Select an app in the toolbar. Use **+** to add a provider or import an existing configuration.

- **Codex** — Open the settings beside **Multi-model** and select your sources. Turn off automatic failover, then enable **Multi-model**. X starts local routing for Codex automatically. Quit and reopen Codex to see the combined model list. Turn off Multi-model before switching to an individual provider, disabling routing, or enabling failover.
- **Claude Code** — Edit a provider and fill in **Model Mapping**. To route roles separately, enable **Model Routing Provider** and local routing for Claude Code. Unassigned roles follow the active provider.
- **Antigravity** — Use your Google sign-in or configure a third-party gateway. Quit and reopen Antigravity after switching. Checking Google quota requires the `agy` CLI and a signed-in account.

> **Migrating from CC Switch** — On first launch, X can import selected settings from a compatible upstream database in read-only mode. X stores its data in `~/.cc-switch-x` and defaults to port `15722`. Both apps can write to the same client configuration, so let only one manage a given client at a time. [Import scope and isolation](docs/cc-switch-x-maintenance.md)

## FAQ

<details>
<summary><strong>Which apps are supported?</strong></summary>

Claude Code, Claude Desktop, Codex, Gemini CLI, Grok Build, OpenCode, OpenClaw, Hermes, Pi, MiniMax Code, and Antigravity. Features vary by app. Local proxy takeover is available for Claude Code, Codex, Gemini CLI, and Grok Build. Claude Desktop has separate routing settings.

</details>

<details>
<summary><strong>Why is the previous model still active?</strong></summary>

Check that the new provider is enabled. Claude Code can switch providers while local routing is active. If the client still uses the configuration it loaded at startup, quit and reopen it. In Codex Multi-model mode, switch models in Codex itself.

</details>

<details>
<summary><strong>How can I keep plugin settings across providers?</strong></summary>

Edit the provider, open the common configuration panel, and click **Extract from Editor**. Review the snippet, then select **Apply Common Config** for the other providers. Keep provider-specific keys and endpoints out of the shared snippet.

</details>

<details>
<summary><strong>How do I remove the active provider or return to official sign-in?</strong></summary>

For apps that use one active provider, switch to another before removing the original. To return to official sign-in, select the official preset and follow the client’s login prompts. In Codex, turn off Multi-model first.

</details>

<details>
<summary><strong>Where is my data stored?</strong></summary>

- **Database**: `~/.cc-switch-x/cc-switch.db` (SQLite — providers, MCP, prompts, skills)
- **Local settings**: `~/.cc-switch-x/settings.json` (device-level UI preferences)
- **Backups**: `~/.cc-switch-x/backups/` (auto-rotated, keeps the 10 most recent by default)
- **Skills**: `~/.cc-switch-x/skills/` (symlinked to corresponding apps by default)
- **Skill Backups**: `~/.cc-switch-x/skill-backups/` (created automatically before uninstall, keeps 20 most recent)

</details>

<details>
<summary><strong>Linux (Wayland + NVIDIA): clicks don't register and the window black-screens on resize</strong></summary>

The AppImage forces `GDK_BACKEND=x11` (XWayland) to avoid a historical native-Wayland crash. On newer Wayland + NVIDIA setups this can leave the web content area unclickable (the title-bar buttons still work) and black-screen on resize. Launch with the opt-in escape hatch to switch back to native Wayland:

```bash
CC_SWITCH_GDK_BACKEND=wayland ./CC-Switch-X-*.AppImage
```

If you launch from a desktop icon, add it to the `.desktop` `Exec=` line (e.g. `env CC_SWITCH_GDK_BACKEND=wayland /path/to/AppImage`) or set it in your session environment. The variable is generic: on tiling Wayland compositors (sway/Hyprland) where clicks don't register, try `CC_SWITCH_GDK_BACKEND=x11` instead. Leaving it unset keeps the default behavior.

</details>

## Development and architecture

The [upstream manual](docs/user-manual/en/README.md) covers MCP, prompts, Skills, sessions, and cloud sync. For X packages, paths, and ports, follow this page. [Upstream changelog](CHANGELOG.md)

<details>
<summary><strong>Architecture Overview</strong></summary>

### Design Principles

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

**Core Design Patterns**

- **Dual-layer Storage**: SQLite for syncable data, JSON for device-level settings
- **Dual-way Sync**: Write to live files on switch, backfill from live when editing active provider
- **Atomic Writes**: Temp file + rename pattern prevents config corruption
- **Concurrency Safe**: Mutex-protected database connection avoids race conditions
- **Layered Architecture**: Clear separation (Commands → Services → DAO → Database)

**Key Components**

- **ProviderService**: Provider CRUD, switching, backfill, sorting
- **McpService**: MCP server management, import/export, live file sync
- **ProxyService**: Local proxy mode with hot-switching and format conversion
- **SessionManager**: Conversation history browsing across supported session sources
- **ConfigService**: Config import/export, backup rotation
- **SpeedtestService**: API endpoint latency measurement

</details>

<details>
<summary><strong>Development Guide</strong></summary>

### Environment Requirements

- Node.js 22.12.0 ([`.node-version`](.node-version))
- pnpm 10.12.3 ([`package.json`](package.json))
- Rust 1.95 ([`rust-toolchain.toml`](rust-toolchain.toml))
- Tauri CLI 2 (`pnpm tauri`)

### Development Commands

```bash
# Install dependencies
pnpm install --frozen-lockfile

# Dev mode (hot reload)
pnpm dev

# Type check
pnpm typecheck

# Format code
pnpm format

# Check code format
pnpm format:check

# Run frontend unit tests
pnpm test:unit

# Run tests in watch mode (recommended for development)
pnpm test:unit:watch

# Build application
pnpm build

# Build debug version
pnpm tauri build --debug
```

### Rust Backend Development

```bash
cd src-tauri

# Format Rust code
cargo fmt

# Run clippy checks
cargo clippy

# Run backend tests
cargo test

# Run specific tests
cargo test test_name

# Run tests with test-hooks feature
cargo test --features test-hooks
```

### Testing Guide

**Frontend Testing**:

- Uses **vitest** as test framework
- Uses **MSW (Mock Service Worker)** to mock Tauri API calls
- Uses **@testing-library/react** for component testing

**Running Tests**:

```bash
# Run all tests
pnpm test:unit

# Watch mode (auto re-run)
pnpm test:unit:watch

# With coverage report
pnpm test:unit --coverage
```

### Tech Stack

**Frontend**: React 18 · TypeScript · Vite · TailwindCSS 3.4 · TanStack Query v5 · react-i18next · react-hook-form · zod · shadcn/ui · @dnd-kit

**Backend**: Tauri 2 · Rust · serde · tokio · thiserror · tauri-plugin-updater/process/dialog/store/log

**Testing**: vitest · MSW · @testing-library/react

</details>

<details>
<summary><strong>Project Structure</strong></summary>

```
├── src/                        # Frontend (React + TypeScript)
│   ├── components/
│   │   ├── providers/          # Provider management
│   │   ├── mcp/                # MCP panel
│   │   ├── prompts/            # Prompts management
│   │   ├── skills/             # Skills management
│   │   ├── sessions/           # Session Manager
│   │   ├── proxy/              # Proxy mode panel
│   │   ├── openclaw/           # OpenClaw config panels
│   │   ├── settings/           # Settings (Terminal/Backup/About)
│   │   ├── deeplink/           # Deep Link import
│   │   ├── env/                # Environment variable management
│   │   ├── universal/          # Cross-app configuration
│   │   ├── usage/              # Usage statistics
│   │   └── ui/                 # shadcn/ui component library
│   ├── hooks/                  # Custom hooks (business logic)
│   ├── lib/
│   │   ├── api/                # Tauri API wrapper (type-safe)
│   │   └── query/              # TanStack Query config
│   ├── i18n/                   # Internationalization
│   │   └── locales/            # Translations (zh/zh-TW/en/ja)
│   ├── config/                 # Presets (providers/mcp)
│   └── types/                  # TypeScript definitions
├── src-tauri/                  # Backend (Rust)
│   └── src/
│       ├── commands/           # Tauri command layer (by domain)
│       ├── services/           # Business logic layer
│       ├── database/           # SQLite DAO layer
│       ├── proxy/              # Proxy module
│       ├── session_manager/    # Session management
│       ├── deeplink/           # Deep Link handling
│       └── mcp/                # MCP sync module
├── tests/                      # Frontend tests
└── assets/                     # Screenshots & partner resources
```

</details>

## Contributing

Issues and suggestions are welcome!

Before submitting PRs, please ensure:

- Pass type check: `pnpm typecheck`
- Pass format check: `pnpm format:check`
- Pass unit tests: `pnpm test:unit`

For new features, please open an issue for discussion before submitting a PR. PRs for features that are not a good fit for the project may be closed.

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=haochen-leo/cc-switch-x&type=Date)](https://www.star-history.com/#haochen-leo/cc-switch-x&Date)

## License

MIT © Jason Young; CC Switch X additions © haochen-leo
