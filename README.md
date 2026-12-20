<div align="center">

# CC Switch X

**在 Codex 里跨供应商选模型，在 Claude Code 里按角色分配模型。**

[![Version](https://img.shields.io/github/v/release/haochen-leo/cc-switch-x?include_prereleases&color=blue&label=version)](https://github.com/haochen-leo/cc-switch-x/releases)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/haochen-leo/cc-switch-x/releases)
[![Built with Tauri](https://img.shields.io/badge/built%20with-Tauri%202-orange.svg)](https://tauri.app/)
[![Downloads](https://img.shields.io/github/downloads/haochen-leo/cc-switch-x/total)](https://github.com/haochen-leo/cc-switch-x/releases)

中文 · [English](README_EN.md) · [日本語](README_JA.md) · [Deutsch](README_DE.md)

**[下载 Beta](https://github.com/haochen-leo/cc-switch-x/releases) · [安装与更新](#安装与更新) · [快速开始](#快速开始) · [本版说明](docs/release-notes/v0.1.0-beta.14-zh.md) · [用户手册](docs/user-manual/zh/README.md)**

</div>

CC Switch X 是 [CC Switch](https://github.com/farion1231/cc-switch) 的非官方独立分支，基于上游 3.20.4。它保留了供应商管理、托盘切换、MCP、提示词和 Skills，重点改进多供应商之间的模型选择和协议转换。

- **Codex 多模型** — 将官方和第三方模型放在同一份列表里，按需隐藏不常用的模型。选中模型后，本地路由会把请求转给对应的供应商。
- **Claude Code 按角色路由** — 例如，让 Opus 和 Sonnet 使用主供应商，把 Haiku 的后台请求交给另一家。每个角色都可以单独设置显示名称和实际请求模型。
- **协议与故障处理** — 通过本地路由接入 Responses、Chat Completions 和 Anthropic Messages，处理工具调用和流式响应。可设置 429 退避重试、熔断和按优先级故障转移。
- **会话与用量** — 可读取 Codex 压缩会话，查看 Antigravity 的 Google 订阅额度。统计 Antigravity CLI 和桌面端用量时，分叉会话继承的步骤只计一次。

## 界面预览

以下截图来自 beta.5。当前版本开启“多模型”后会隐藏自动故障转移开关。

| Claude Code 按角色指定供应商 | Codex 勾选模型来源 |
| :---: | :---: |
| ![Claude Code 按角色指定供应商](assets/screenshots/claude-models-en.png) | ![Codex 勾选模型来源](assets/screenshots/codex-models-en.png) |

**Codex 桌面端显示来自不同供应商的模型**

![Codex 桌面端显示来自不同供应商的模型](assets/screenshots/codex-model-picker-en.png)

## 安装与更新

在 [GitHub Releases](https://github.com/haochen-leo/cc-switch-x/releases) 中选择最新的 `v0.1.0-beta.N` 版本，展开 **Assets**。标为 `updater` 的条目只提供应用内更新清单。

| 系统 | 如何选择安装包 |
| --- | --- |
| macOS 12+ | Intel 和 Apple 芯片共用 `macOS.dmg`，也可下载 `macOS.zip`。 |
| Windows 10+ | x64 选 `Windows.msi`，ARM64 选 `Windows-arm64.msi`。免安装版选对应架构的 `Portable.zip`。 |
| Linux | 按处理器选择 `x86_64` 或 `arm64`。Debian / Ubuntu 用 `.deb`，Fedora / openSUSE 用 `.rpm`，也可用 `.AppImage`。 |

升级前请退出应用并备份 `~/.cc-switch-x`。从 beta.10 起可在 **设置 → 关于** 中检查更新。beta.9 及更早版本、Windows 便携版请手动下载。

安装包可用同版 `SHA256SUMS.txt` 校验。macOS 使用 ad-hoc 签名，未经 Apple 公证。Windows 安装包未使用代码签名证书，首次打开时系统可能提示风险。

## 快速开始

在顶部选择要管理的应用，点击 **+** 添加供应商，或导入已有配置。不同应用的接入方式略有区别。

- **Codex** — 在“多模型”旁的设置菜单中勾选来源，再开启“多模型”。如果已启用自动故障转移，请先关闭它。X 会自动接管 Codex 请求。完全退出并重新打开 Codex，即可在模型列表中选择。要切回单个供应商、停用接管或启用故障转移，请先关闭“多模型”。
- **Claude Code** — 编辑供应商，在“模型映射”中填写模型。要按角色分配供应商，打开“模型路由供应商”并启用 Claude 本地路由接管。未指定的角色跟随当前供应商。
- **Antigravity** — 选择 Google 官方登录或配置第三方网关。切换后请完全退出并重启 Antigravity。查询 Google 额度需要安装并登录 `agy` CLI。[配置与用量说明](docs/antigravity-backport-zh.md)

> **从官方版迁移**　首次启动检测到兼容的官方数据库时，可选择只读导入部分配置。X 使用独立目录 `~/.cc-switch-x`，默认代理端口为 `15722`。两个应用仍会改写同一份客户端配置，请避免同时接管同一客户端。[导入范围与数据隔离](docs/cc-switch-x-maintenance-zh.md)

## 常见问题

<details>
<summary><strong>支持哪些应用？</strong></summary>

Claude Code、Claude Desktop、Codex、Gemini CLI、Grok Build、OpenCode、OpenClaw、Hermes、Pi、MiniMax Code、Antigravity。各应用支持的功能不同。本地代理接管适用于 Claude Code、Codex、Gemini CLI 和 Grok Build。Claude Desktop 有独立的路由设置。

</details>

<details>
<summary><strong>切换后为什么还在使用原来的模型？</strong></summary>

先确认已启用目标供应商。Claude Code 在本地接管下可以热切换。若客户端仍在使用启动时加载的配置，请完全退出并重启客户端。Codex 开启“多模型”后，请在 Codex 自己的模型列表里切换。

</details>

<details>
<summary><strong>如何让不同供应商共用插件配置？</strong></summary>

编辑供应商时点击“编辑通用配置” → “从编辑内容提取”。检查提取内容，再为其他供应商勾选“应用通用配置”。不要把某家供应商专用的密钥和地址放入共用片段。

</details>

<details>
<summary><strong>如何删除当前供应商或切回官方登录？</strong></summary>

对于一次只能启用一家供应商的应用，请先切换到另一家，再删除原卡片。要恢复官方登录，选择官方预设并按客户端提示登录。Codex 聚合期间，请先退出“多模型”。

</details>

<details>
<summary><strong>我的数据存储在哪里？</strong></summary>

- **数据库**：`~/.cc-switch-x/cc-switch.db`（SQLite — 供应商、MCP、提示词、技能）
- **本地设置**：`~/.cc-switch-x/settings.json`（设备级 UI 偏好设置）
- **备份**：`~/.cc-switch-x/backups/`（自动轮换，默认保留最近 10 个）
- **Skills**：`~/.cc-switch-x/skills/`（默认通过软链接连接到对应应用）
- **技能备份**：`~/.cc-switch-x/skill-backups/`（卸载前自动创建，保留最近 20 个）

</details>

<details>
<summary><strong>Linux（Wayland + NVIDIA）网页内容点不动、缩放后黑屏</strong></summary>

AppImage 会强制 `GDK_BACKEND=x11`（走 XWayland）以规避历史上的原生 Wayland 崩溃。但在较新的 Wayland + NVIDIA 环境下，这会导致网页内容区点不动（标题栏按钮仍可点）、窗口缩放后黑屏。可用内置的逃生开关切回原生 Wayland：

```bash
CC_SWITCH_GDK_BACKEND=wayland ./CC-Switch-X-*.AppImage
```

如果你是从桌面图标启动的，请把它写进 `.desktop` 的 `Exec=` 行（如 `env CC_SWITCH_GDK_BACKEND=wayland /path/to/AppImage`），或在会话环境中设置。该变量是通用的：在 tiling Wayland 合成器（sway/Hyprland）下若出现点击失效，可反过来设 `CC_SWITCH_GDK_BACKEND=x11`。不设置则保持默认行为。

</details>

## 开发与架构

[通用功能手册](docs/user-manual/zh/README.md)涵盖 MCP、提示词、Skills、会话管理和云同步。涉及安装包、目录和端口时，请以本页的 X 版说明为准。 [上游更新日志](CHANGELOG.md)

<details>
<summary><strong>架构总览</strong></summary>

### 设计原则

```
┌─────────────────────────────────────────────────────────────┐
│                    前端 (React + TS)                         │
│  ┌─────────────┐  ┌──────────────┐  ┌──────────────────┐    │
│  │ Components  │  │    Hooks     │  │  TanStack Query  │    │
│  │   （UI）     │──│ （业务逻辑）   │──│   （缓存/同步）    │    │
│  └─────────────┘  └──────────────┘  └──────────────────┘    │
└────────────────────────┬────────────────────────────────────┘
                         │ Tauri IPC
┌────────────────────────▼────────────────────────────────────┐
│                  后端 (Tauri + Rust)                         │
│  ┌─────────────┐  ┌──────────────┐  ┌──────────────────┐    │
│  │  Commands   │  │   Services   │  │  Models/Config   │    │
│  │ （API 层）   │──│  （业务层）    │──│    （数据）       │    │
│  └─────────────┘  └──────────────┘  └──────────────────┘    │
└─────────────────────────────────────────────────────────────┘
```

**核心设计模式**

- **双层存储**：SQLite 存储可同步数据，JSON 存储设备级设置
- **双向同步**：切换时写入 live 文件，编辑当前供应商时从 live 回填
- **原子写入**：临时文件 + 重命名模式防止配置损坏
- **并发安全**：Mutex 保护的数据库连接避免竞态条件
- **分层架构**：清晰分离（Commands → Services → DAO → Database）

**核心组件**

- **ProviderService**：供应商增删改查、切换、回填、排序
- **McpService**：MCP 服务器管理、导入导出、live 文件同步
- **ProxyService**：本地 Proxy 模式，支持热切换和格式转换
- **SessionManager**：浏览支持的会话来源
- **ConfigService**：配置导入导出、备份轮换
- **SpeedtestService**：API 端点延迟测量

</details>

<details>
<summary><strong>开发指南</strong></summary>

### 环境要求

- Node.js 22.12.0 ([`.node-version`](.node-version))
- pnpm 10.12.3 ([`package.json`](package.json))
- Rust 1.95 ([`rust-toolchain.toml`](rust-toolchain.toml))
- Tauri CLI 2 (`pnpm tauri`)

### 开发命令

```bash
# 安装依赖
pnpm install --frozen-lockfile

# 开发模式（热重载）
pnpm dev

# 类型检查
pnpm typecheck

# 代码格式化
pnpm format

# 检查代码格式
pnpm format:check

# 运行前端单元测试
pnpm test:unit

# 监听模式运行测试（推荐开发时使用）
pnpm test:unit:watch

# 构建应用
pnpm build

# 构建调试版本
pnpm tauri build --debug
```

### Rust 后端开发

```bash
cd src-tauri

# 格式化 Rust 代码
cargo fmt

# 运行 clippy 检查
cargo clippy

# 运行后端测试
cargo test

# 运行特定测试
cargo test test_name

# 运行带测试 hooks 的测试
cargo test --features test-hooks
```

### 测试说明

**前端测试**：

- 使用 **vitest** 作为测试框架
- 使用 **MSW (Mock Service Worker)** 模拟 Tauri API 调用
- 使用 **@testing-library/react** 进行组件测试

**运行测试**：

```bash
# 运行所有测试
pnpm test:unit

# 监听模式（自动重跑）
pnpm test:unit:watch

# 带覆盖率报告
pnpm test:unit --coverage
```

### 技术栈

**前端**：React 18 · TypeScript · Vite · TailwindCSS 3.4 · TanStack Query v5 · react-i18next · react-hook-form · zod · shadcn/ui · @dnd-kit

**后端**：Tauri 2 · Rust · serde · tokio · thiserror · tauri-plugin-updater/process/dialog/store/log

**测试**：vitest · MSW · @testing-library/react

</details>

<details>
<summary><strong>项目结构</strong></summary>

```
├── src/                        # 前端 (React + TypeScript)
│   ├── components/
│   │   ├── providers/          # 供应商管理
│   │   ├── mcp/                # MCP 面板
│   │   ├── prompts/            # Prompts 管理
│   │   ├── skills/             # Skills 管理
│   │   ├── sessions/           # 会话管理器
│   │   ├── proxy/              # Proxy 模式面板
│   │   ├── openclaw/           # OpenClaw 配置面板
│   │   ├── settings/           # 设置（终端/备份/关于）
│   │   ├── deeplink/           # Deep Link 导入
│   │   ├── env/                # 环境变量管理
│   │   ├── universal/          # 跨应用配置
│   │   ├── usage/              # 用量统计
│   │   └── ui/                 # shadcn/ui 组件库
│   ├── hooks/                  # 自定义 hooks（业务逻辑）
│   ├── lib/
│   │   ├── api/                # Tauri API 封装（类型安全）
│   │   └── query/              # TanStack Query 配置
│   ├── i18n/                   # 国际化
│   │   └── locales/            # 翻译 (zh/zh-TW/en/ja)
│   ├── config/                 # 预设 (providers/mcp)
│   └── types/                  # TypeScript 类型定义
├── src-tauri/                  # 后端 (Rust)
│   └── src/
│       ├── commands/           # Tauri 命令层（按领域）
│       ├── services/           # 业务逻辑层
│       ├── database/           # SQLite DAO 层
│       ├── proxy/              # Proxy 模块
│       ├── session_manager/    # 会话管理
│       ├── deeplink/           # Deep Link 处理
│       └── mcp/                # MCP 同步模块
├── tests/                      # 前端测试
└── assets/                     # 截图 & 合作商资源
```

</details>

## 贡献

欢迎提交 Issue 反馈问题和建议！

提交 PR 前请确保：

- 通过类型检查：`pnpm typecheck`
- 通过格式检查：`pnpm format:check`
- 通过单元测试：`pnpm test:unit`

新功能开发前，欢迎先开 Issue 讨论实现方案，不适合项目的功能性 PR 有可能会被关闭。

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=haochen-leo/cc-switch-x&type=Date)](https://www.star-history.com/#haochen-leo/cc-switch-x&Date)

## License

MIT © Jason Young；CC Switch X 新增部分 © haochen-leo
