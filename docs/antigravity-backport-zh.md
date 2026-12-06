# Antigravity 本地适配

移植依据：官方 `farion1231/cc-switch` 的 `55f5db084d53b7ebe4984f1772aef8514310a3cd`。
只接入现有 X 3.x 供应商、订阅额度和用量统计链路，数据库 schema 不变。

## 使用

- 应用切换器选择 Antigravity，首次读取现有原生网关并建立 Google Official 卡。
- 添加第三方卡，填写 API Key、接口协议和地址；支持 Gemini 原生与 OpenAI Chat Completions。
- 模型可以手填，也可以留空交给 Antigravity 自动发现。非 Gemini / Claude / GPT 模型需指定上下文长度。
- 上下文必须至少为输出上限的两倍；OpenAI 协议不投影图片支持标志，因为原生网关不会发送图片字节。
- 启用卡片后，完全退出并重新打开 Antigravity 桌面版。运行中的会话不会热切换。
- 切回 Google Official 会移除网关及网关模型，恢复 Antigravity 自己的 Google 登录。

写入目标只有 `~/.gemini/config/config.json` 中的 `gateway` 和 `models`；
保留 plugins、sidecars、userSettings 和登录状态，不写 Gemini CLI 的 `.env` 或 `settings.json`。

## 用量与额度

- 用量页选择 Antigravity，读取 CLI/Desktop 的 brain 日志和 conversations 数据库。
- 输入是排除缓存后的新输入；输出已含思考，不能重复扣缓存或加思考 Token。
- Orchestrator 通过逐次 generation metadata 归属实际模型；未提供模型证据时不拿当前供应商推断。
- 会话导入带持久化去重及增量游标，日志清理后也不会重复导入已清理历史。
- 金额沿用 API 标准价的等价估算，不代表 Google 订阅账单或剩余额度。
- 官方卡通过 `agy --print /usage --output-format json` 读取当前 Google 登录的额度，缺少 CLI 时显示安装提示。
  查询不提取 Google token，不调用私有 API，不生成模型请求；后台禁用 CLI 自动更新并传入全局代理。

本次未移植官方 4.x 路由、聚合、多账号、MCP、Skills、Prompts 和会话管理界面。

## 验证

Rust 的 `agy` 测试覆盖投影往返、原生设置保留、模型归属、缓存语义、改写回填和去重。
真实会话只读验证（只写内存数据库）：

```sh
CC_SWITCH_NATIVE_AGY_ROOT="$HOME/.gemini/antigravity/brain" cargo test --locked --manifest-path src-tauri/Cargo.toml --lib native_desktop_usage_matches_exported_counters_and_is_idempotent -- --ignored --nocapture
```
