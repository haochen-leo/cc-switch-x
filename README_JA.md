<div align="center">

# CC Switch X

**Codex では複数のプロバイダーのモデルを一つのメニューから選択。Claude Code ではモデルの役割ごとに接続先を指定できます。**

[![Version](https://img.shields.io/github/v/release/haochen-leo/cc-switch-x?include_prereleases&color=blue&label=version)](https://github.com/haochen-leo/cc-switch-x/releases)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/haochen-leo/cc-switch-x/releases)
[![Built with Tauri](https://img.shields.io/badge/built%20with-Tauri%202-orange.svg)](https://tauri.app/)
[![Downloads](https://img.shields.io/github/downloads/haochen-leo/cc-switch-x/total)](https://github.com/haochen-leo/cc-switch-x/releases)

[English](README.md) · [简体中文](README_ZH.md) · 日本語 · [Deutsch](README_DE.md)

**[ベータ版をダウンロード](https://github.com/haochen-leo/cc-switch-x/releases) · [インストール](#インストール) · [クイックスタート](#クイックスタート) · [リリースノート](docs/release-notes/v0.1.0-beta.14-en.md) · [マニュアル](docs/user-manual/ja/README.md)**

</div>

CC Switch X は [CC Switch](https://github.com/farion1231/cc-switch) 3.20.4 をベースにした非公式の独立フォークです。プロバイダー管理、トレイからの切り替え、MCP、プロンプト、Skills を引き継ぎ、ルーティングとプロトコル変換を拡張しています。

- **Codex のモデル選択** — 公式とサードパーティのモデルを一つのリストにまとめ、不要なモデルを非表示にできます。ローカルプロキシが選択したモデルの提供元へリクエストを転送します。
- **Claude Code の役割別ルーティング** — 例えば Opus と Sonnet はメインのプロバイダーに、Haiku のバックグラウンド処理は別の接続先に振り分けられます。表示名と実際に使うモデルは個別に設定できます。
- **プロトコル変換と障害対応** — Responses、Chat Completions、Anthropic Messages のツール呼び出しとストリーミングに対応します。HTTP 429 時の再試行、サーキットブレーカー、優先順位に基づくフェイルオーバーも設定できます。
- **セッションと使用量** — Codex の圧縮済みセッションを開けます。Antigravity では Google の残り利用枠や CLI・デスクトップ版の使用量を確認でき、分岐元から引き継いだステップは一度だけ集計されます。

## スクリーンショット

画像は beta.5 のものです。現行版ではマルチモデルを有効にすると自動フェイルオーバーのスイッチが非表示になります。

| Claude Code の役割別設定 | Codex のモデル提供元を選択 |
| :---: | :---: |
| ![Claude Code の役割別設定](assets/screenshots/claude-models-en.png) | ![Codex のモデル提供元を選択](assets/screenshots/codex-models-en.png) |

**Codex デスクトップ版で公式とサードパーティのモデルを一覧表示**

![Codex デスクトップ版で公式とサードパーティのモデルを一覧表示](assets/screenshots/codex-model-picker-en.png)

## インストール

[GitHub Releases](https://github.com/haochen-leo/cc-switch-x/releases) で最新の `v0.1.0-beta.N` を選び、**Assets** を開いてください。`updater` にはアプリ内更新用のマニフェストのみが含まれます。

| OS | パッケージの選び方 |
| --- | --- |
| macOS 12 以降 | Intel と Apple シリコン共通の `macOS.dmg` または `macOS.zip` を使用します。 |
| Windows 10 以降 | x64 は `Windows.msi`、ARM64 は `Windows-arm64.msi`。ポータブル版は各アーキテクチャの `Portable.zip` を選びます。 |
| Linux | CPU に合わせて `x86_64` または `arm64` を選択。Debian / Ubuntu は `.deb`、Fedora / openSUSE は `.rpm` を使用します。`.AppImage` も利用できます。 |

更新前にアプリを終了し、`~/.cc-switch-x` をバックアップしてください。beta.10 以降は **設定 → バージョン情報** から更新を確認できます。beta.9 以前と Windows ポータブル版は手動でダウンロードしてください。

同じリリースの `SHA256SUMS.txt` でファイルを検証できます。macOS 版はアドホック署名のみで Apple の公証を受けておらず、Windows 版は未署名です。初回起動時に警告が表示される場合があります。

## クイックスタート

上部のツールバーからアプリを選び、**+** でプロバイダーを追加するか、既存の設定をインポートします。

- **Codex** — マルチモデルの設定メニューで提供元を選び、自動フェイルオーバーをオフにしてからマルチモデルを有効にします。X が自動的にローカルルーティングを開始します。Codex を完全に終了して再起動するとモデル一覧が更新されます。個別のプロバイダーへの切り替え、ルーティングの停止、フェイルオーバーの有効化の前にはマルチモデルをオフにしてください。
- **Claude Code** — プロバイダーの編集画面でモデルマッピングを設定します。役割ごとに接続先を変えるには「モデルルーティングプロバイダー」と Claude Code のローカルルーティングを有効にします。指定のない役割は現在のプロバイダーを使用します。
- **Antigravity** — Google ログインまたはサードパーティのゲートウェイを選び、切り替え後に Antigravity を完全に終了して再起動します。Google の利用枠の確認には、ログイン済みの `agy` CLI が必要です。

> **公式版からの移行** — 初回起動時に互換性のある公式版のデータベースを読み取り専用で開き、一部の設定を取り込めます。X の保存先は `~/.cc-switch-x`、既定のポートは `15722` です。両方のアプリが同じクライアント設定を書き換えるため、同一クライアントを同時に管理しないでください。[インポート範囲とデータの分離](docs/cc-switch-x-maintenance.md)

## よくある質問

<details>
<summary><strong>どのアプリに対応していますか？</strong></summary>

Claude Code、Claude Desktop、Codex、Gemini CLI、Grok Build、OpenCode、OpenClaw、Hermes、Pi、MiniMax Code、Antigravity。使える機能はアプリによって異なります。ローカルプロキシによる接続先の切り替えに対応するのは Claude Code、Codex、Gemini CLI、Grok Build です。Claude Desktop には専用のルーティング設定があります。

</details>

<details>
<summary><strong>切り替え後も以前のモデルが使われるのはなぜですか？</strong></summary>

目的のプロバイダーが有効か確認してください。Claude Code はローカルルーティング中に再起動なしで切り替えられます。起動時の設定が残っている場合はクライアントを再起動してください。Codex のマルチモデル利用中は Codex 側のモデル一覧で切り替えます。

</details>

<details>
<summary><strong>プロバイダー間でプラグイン設定を共有するには？</strong></summary>

プロバイダー編集画面の共通設定パネルで「編集内容から抽出」を選びます。内容を確認し、ほかのプロバイダーで「共通設定を適用」にチェックを入れます。個別のキーや接続先は共有する設定から外します。

</details>

<details>
<summary><strong>使用中のプロバイダーを削除したり、公式ログインに戻したりするには？</strong></summary>

一度に一つだけ使うアプリでは、先に別のプロバイダーに切り替えてから元の設定を削除します。公式ログインに戻す場合は公式プリセットを選び、クライアントの案内に従ってください。Codex では先にマルチモデルをオフにします。

</details>

<details>
<summary><strong>データはどこに保存されますか？</strong></summary>

- **データベース**: `~/.cc-switch-x/cc-switch.db`（SQLite -- プロバイダ、MCP、Prompts、Skills）
- **ローカル設定**: `~/.cc-switch-x/settings.json`（デバイスレベルの UI 設定）
- **バックアップ**: `~/.cc-switch-x/backups/`（自動ローテーション、既定で最新 10 件を保持）
- **Skills**: `~/.cc-switch-x/skills/`（デフォルトでシンボリックリンクにより対応アプリに接続）
- **Skill バックアップ**: `~/.cc-switch-x/skill-backups/`（アンインストール前に自動作成、最新 20 件を保持）

</details>

<details>
<summary><strong>Linux（Wayland + NVIDIA）Web コンテンツがクリックできない・リサイズで黒画面になる</strong></summary>

AppImage は過去のネイティブ Wayland クラッシュを避けるため `GDK_BACKEND=x11`（XWayland）を強制します。新しい Wayland + NVIDIA 環境ではこれが原因で Web コンテンツ領域がクリックできなくなり（タイトルバーのボタンは動作します）、リサイズ時に黒画面になることがあります。内蔵のエスケープハッチでネイティブ Wayland に戻せます：

```bash
CC_SWITCH_GDK_BACKEND=wayland ./CC-Switch-X-*.AppImage
```

デスクトップアイコンから起動する場合は、`.desktop` の `Exec=` 行に追記するか（例：`env CC_SWITCH_GDK_BACKEND=wayland /path/to/AppImage`）、セッション環境で設定してください。この変数は汎用です：タイル型 Wayland コンポジタ（sway/Hyprland）でクリックが効かない場合は、逆に `CC_SWITCH_GDK_BACKEND=x11` を試してください。未設定の場合は既定の動作のままです。

</details>

## 開発とアーキテクチャ

MCP、プロンプト、Skills、セッション管理、クラウド同期については[共通マニュアル](docs/user-manual/ja/README.md)をご覧ください。X のパッケージ、保存先、ポートは本ページの説明を参照してください。 [上流の変更履歴](CHANGELOG.md)

<details>
<summary><strong>アーキテクチャ概要</strong></summary>

### 設計原則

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

**コア設計パターン**

- **二層ストレージ**: 同期データは SQLite、デバイスデータは JSON
- **双方向同期**: 切り替え時はライブファイルへ書き込み、編集時はアクティブプロバイダから逆同期
- **アトミック書き込み**: 一時ファイル + rename パターンで設定破損を防止
- **並行安全**: Mutex で保護された DB 接続でレースコンディションを防止
- **レイヤードアーキテクチャ**: Commands → Services → DAO → Database を明確に分離

**主要コンポーネント**

- **ProviderService**: プロバイダの CRUD、切り替え、バックフィル、ソート
- **McpService**: MCP サーバー管理、インポート/エクスポート、ライブファイル同期
- **ProxyService**: ローカル Proxy モードのホットスイッチとフォーマット変換
- **SessionManager**: 対応する全アプリの会話履歴閲覧
- **ConfigService**: 設定のインポート/エクスポート、バックアップローテーション
- **SpeedtestService**: API エンドポイントの遅延計測

</details>

<details>
<summary><strong>開発ガイド</strong></summary>

### 開発環境

- Node.js 22.12.0 ([`.node-version`](.node-version))
- pnpm 10.12.3 ([`package.json`](package.json))
- Rust 1.95 ([`rust-toolchain.toml`](rust-toolchain.toml))
- Tauri CLI 2 (`pnpm tauri`)

### 開発コマンド

```bash
# 依存関係をインストール
pnpm install --frozen-lockfile

# ホットリロード付き開発モード
pnpm dev

# 型チェック
pnpm typecheck

# コード整形
pnpm format

# フォーマット検証
pnpm format:check

# フロントエンド単体テスト
pnpm test:unit

# ウォッチモード（開発に推奨）
pnpm test:unit:watch

# アプリをビルド
pnpm build

# デバッグビルド
pnpm tauri build --debug
```

### Rust バックエンド開発

```bash
cd src-tauri

# Rust コード整形
cargo fmt

# clippy チェック
cargo clippy

# バックエンドテスト
cargo test

# 特定テストのみ実行
cargo test test_name

# test-hooks フィーチャー付きでテスト
cargo test --features test-hooks
```

### テストガイド

**フロントエンドテスト**:

- テストフレームワークに **vitest** を使用
- **MSW (Mock Service Worker)** で Tauri API 呼び出しをモック
- コンポーネントテストに **@testing-library/react** を採用

**テスト実行**:

```bash
# 全テストを実行
pnpm test:unit

# ウォッチモード（自動再実行）
pnpm test:unit:watch

# カバレッジレポート付き
pnpm test:unit --coverage
```

### 技術スタック

**フロントエンド**: React 18 · TypeScript · Vite · TailwindCSS 3.4 · TanStack Query v5 · react-i18next · react-hook-form · zod · shadcn/ui · @dnd-kit

**バックエンド**: Tauri 2 · Rust · serde · tokio · thiserror · tauri-plugin-updater/process/dialog/store/log

**テスト**: vitest · MSW · @testing-library/react

</details>

<details>
<summary><strong>プロジェクト構成</strong></summary>

```
├── src/                        # フロントエンド (React + TypeScript)
│   ├── components/
│   │   ├── providers/          # プロバイダ管理
│   │   ├── mcp/                # MCP パネル
│   │   ├── prompts/            # Prompts 管理
│   │   ├── skills/             # Skills 管理
│   │   ├── sessions/           # Session Manager
│   │   ├── proxy/              # Proxy モードパネル
│   │   ├── openclaw/           # OpenClaw 設定パネル
│   │   ├── settings/           # 設定 (Terminal/Backup/About)
│   │   ├── deeplink/           # Deep Link インポート
│   │   ├── env/                # 環境変数管理
│   │   ├── universal/          # クロスアプリ設定
│   │   ├── usage/              # 使用量統計
│   │   └── ui/                 # shadcn/ui コンポーネントライブラリ
│   ├── hooks/                  # カスタムフック（ビジネスロジック）
│   ├── lib/
│   │   ├── api/                # Tauri API ラッパー（型安全）
│   │   └── query/              # TanStack Query 設定
│   ├── i18n/                   # 国際化
│   │   └── locales/            # 翻訳 (zh/zh-TW/en/ja)
│   ├── config/                 # プリセット (providers/mcp)
│   └── types/                  # TypeScript 型定義
├── src-tauri/                  # バックエンド (Rust)
│   └── src/
│       ├── commands/           # Tauri コマンド層（ドメイン別）
│       ├── services/           # ビジネスロジック層
│       ├── database/           # SQLite DAO 層
│       ├── proxy/              # Proxy モジュール
│       ├── session_manager/    # セッション管理
│       ├── deeplink/           # Deep Link 処理
│       └── mcp/                # MCP 同期モジュール
├── tests/                      # フロントエンドテスト
└── assets/                     # スクリーンショット & パートナーリソース
```

</details>

## 貢献

Issue や提案を歓迎します！

PR を送る前に以下をご確認ください：

- 型チェック: `pnpm typecheck`
- フォーマットチェック: `pnpm format:check`
- 単体テスト: `pnpm test:unit`

新機能の場合は、PR を送る前に Issue でディスカッションしてください。プロジェクトに合わない機能の PR はクローズされる場合があります。

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=haochen-leo/cc-switch-x&type=Date)](https://www.star-history.com/#haochen-leo/cc-switch-x&Date)

## ライセンス

MIT © Jason Young; CC Switch X の追加部分 © haochen-leo
