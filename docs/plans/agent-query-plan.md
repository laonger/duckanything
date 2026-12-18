# DuckAnything 工作计划：Agent 查询（ReAct 自然语言 → SQL）

## 概述

依据 `docs/design/agent-query.md`（定稿），实现 GUI 单一查询面板中的 Agent 能力：
「询问 Agent」输入（⌘⏎ 提交）→ ReAct 循环（list_views / describe_view / submit_sql）
→ 产出只读 SQL 写入「SQL 命令」编辑器并自动执行 → 结果复用现有 DataTable。
LLM 走 OpenAI 兼容 API（原生 function calling），配置存 `duckanything.toml` 的
`[agent]` 段（**不是** `data_sources.toml`，该文件仅存挂载数据源）。

环境注意：本机 `CARGO_TARGET_DIR` 已设置，构建产物在 `$CARGO_TARGET_DIR/debug/duckanything`，不在 `./target`。

依赖现状（groundwork 已确认）：
- `duckanything.toml` 在代码中尚不存在，`[agent]` 段为全新配置文件；
  `data_sources.toml` 读写逻辑在 `crates/gui/src/ds.rs`，**不复用、不改动**。
- 工作区现有 crate：`cli / core / mcp / gui`；新 crate `crates/agent` 独立无 GUI 依赖。

## 步骤 1（Wave 1，两任务并行）

### 1a：`crates/agent` — Agent 核心循环（纯逻辑，可独立验收）

新建 `crates/agent`（`duckanything-agent`），文件：`src/types.rs`、`src/prompt.rs`、
`src/llm.rs`、`src/tools.rs`、`src/loop.rs`、`src/lib.rs`。

依赖：`reqwest`（blocking + json）、`serde`/`serde_json`、`thiserror`。dev-deps：无 HTTP 的 fake 测试。

#### 🔴 红 — 测试（`cargo test -p duckanything-agent`，全部不发真实请求）

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | prompt_views_injection | system prompt 注入视图名列表；无视图时提示「无挂载视图」 |
| 2 | prompt_date_injection | 当前日期（`chrono::Local`）出现在 prompt 中 |
| 3 | prompt_samples_gate | `send_samples=false` 不含样例行；`true` 含每视图前 3 行 |
| 4 | tool_schemas | 三工具（list_views / describe_view / submit_sql）JSON schema 正确、名称与设计 §4.1 一致 |
| 5 | tool_args_parse | 合法参数解析成功；非法/缺失参数返回可读错误 |
| 6 | loop_happy_path | fake client：第一轮调 describe_view，第二轮 submit_sql → 循环终止，产出 SQL |
| 7 | loop_repair_once | submit_sql 执行报错 → 错误回喂模型 → 第二条 SQL 成功（修复 1 次成功） |
| 8 | loop_repair_exhausted | 连续失败达上限（2）→ 返回 `Exhausted{last_sql, error}` |
| 9 | loop_max_turns | 超过轮次上限 8 未提交 → 返回文本回复 + `MaxTurns` |
| 10 | loop_reject_non_readonly | 模型提交写操作 SQL → 不执行，作为错误进入修复循环 |
| 11 | llm_request_shape | fake HTTP（`httpmock` 或本地 stub）：请求体含 `tools`、`tool_choice`、system+user 消息；解析 `tool_calls` 响应 |
| 12 | llm_error_mapping | 401/404/超时/非 JSON 响应 → 可读错误变体 |
| 13 | submit_sql_terminates | submit_sql 后不再发起下一轮 LLM 请求 |

#### 🟢 绿 — 实现

- `types.rs`：`AgentConfig { base_url, api_key, model, send_samples }`、
  `AgentEvent`（Thinking / ToolCall / SqlSubmitted / Failed / Done，对 UI 广播）、
  `AgentOutcome`（Sql / Exhausted / MaxTurns / Error）。
- `prompt.rs`：system prompt 按设计 §6（中文、只读规则、视图列表、日期注入、样例门控）。
- `tools.rs`：工具 schema 定义 + `ToolCall` 参数解析（纯函数）。
- `llm.rs`：`LlmClient` trait（`async fn chat(...)`) + `OpenAiCompatClient`
  （reqwest blocking，60s 超时；blocking 调用由 GUI 侧包进
  `background_executor().spawn`，本 crate 不依赖 tokio runtime）。
- `loop.rs`：ReAct 主循环，对 `LlmClient` 泛化；工具执行通过注入的
  `ToolRuntime`（GUI 侧用 Engine 实现三个工具）；轮次上限 8、修复上限 2。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything-agent && cargo build`

#### 📦 提交

`feat(agent): ReAct loop, OpenAI-compatible client, tools & prompt with fake-client tests`

### 1b：`duckanything.toml` `[agent]` 段读写（与 1a 并行）

新建 `crates/gui/src/agent_config.rs`（不动 `ds.rs`）。

#### 🔴 红 — 测试

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | load_missing_file | 文件不存在 → `AgentConfig` 全默认（未配置态） |
| 2 | load_parse | 合法 `[agent]` 段四字段正确读出 |
| 3 | load_partial | 缺字段 → 该字段用默认值，不报错 |
| 4 | load_preserves_other_sections | 文件含其他段（如未来 `[ui]`）时读 `[agent]` 不受影响 |
| 5 | save_roundtrip | 写入后重新读出一致；其他段内容保留（toml Value 往返） |
| 6 | save_creates_dir | 目录不存在时创建 `~/.config/duckanything/`（测试用 tempdir 注入 base） |
| 7 | save_io_error | 写盘失败返回错误（GUI 层转为 Notification） |
| 8 | is_configured | `base_url`+`model` 非空 → 已配置；否则引导态 |

#### 🟢 绿 — 实现

- `load(base) / save(base, cfg)`，base 可注入（生产 = `~/.config/duckanything`，
  测试 = tempdir），与 `ds.rs` 的路径策略一致。
- `toml` Value 往返保留未知段；API Key 明文存储（与 S3 secret key 策略一致）。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything-gui agent_config && cargo build`

#### 📦 提交

`feat(gui): duckanything.toml [agent] section load/save with roundtrip tests`

## 步骤 2（Wave 2，依赖 1a + 1b）：GUI 集成

改动 `crates/gui/src/agent.rs`（新建面板）、`crates/gui/src/query.rs`（SQL 命令
编辑器接线）、`crates/gui/src/main.rs`（装配）。按设计 §5.1 单一查询面板。

#### 🔴 红 — 测试（GPUI 侧测逻辑层，不测渲染）

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | ask_dispatches_loop | 提交问题 → spawn Agent 循环，状态行进入「正在生成 SQL…」，输入框 loading 防重复提交 |
| 2 | outcome_writes_editor | `AgentOutcome::Sql` → SQL 写入「SQL 命令」编辑器 → 自动触发与手写 Run 相同的执行管线 → 结果进 DataTable |
| 3 | outcome_exhausted_ui | 修复耗尽 → 状态行显示错误摘要，最后一条 SQL 留在编辑器 |
| 4 | outcome_max_turns_ui | 超轮次/闲聊 → 展示模型文本回复 + 重试按钮 |
| 5 | unconfigured_guide | 未配置 → 引导态文案 + 输入框禁用；SQL 编辑器与结果区不受影响 |
| 6 | no_views_hint | 无挂载视图 → 状态行「请先在左侧添加数据源」 |
| 7 | settings_dialog_roundtrip | ⚙ 弹窗四字段 ↔ `AgentConfig` 读写；保存后引导态解除 |
| 8 | cmd_enter_focus_scoped | 焦点在询问输入框 → 提交提问；焦点在 SQL 编辑器 → Run；不双触发 |
| 9 | tool_runtime_readonly | GUI 侧 `ToolRuntime` 实现走 `is_readonly_sql` + Engine 只读连接，写 SQL 被拒 |
| 10 | events_stream | AgentEvent 流按序驱动状态行（Thinking → ToolCall → SqlSubmitted → Done 耗时） |

#### 🟢 绿 — 实现

- `agent.rs`：面板（询问行 + ⚙ 常驻右上角、状态行、设置弹窗）；
  `ToolRuntime` 用现有 Engine 实现 list_views / describe_view / submit_sql。
- `query.rs`：SQL 命令编辑器成为唯一 SQL 入口；Agent 产出直接写入并自动执行。
- ⌘⏎ 按焦点分发（GPUI key binding 绑定到各 Editor 的焦点上下文）。
- Agent 循环跑在 `background_executor().spawn`，AgentEvent 经
  `AsyncApp` 回主线程更新 UI。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything-gui && cargo build`

#### 📦 提交

`feat(gui): unified query panel with Agent ask, status line, settings dialog and SQL editor integration`

## 步骤 3（Wave 3）：打磨

#### 🔴 红 — 测试

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | repair_status_flow | 修复循环各轮在状态行显示「第 N 次修复…」 |
| 2 | error_copy | 401/404/超时/只读违规的错误文案可读、含建议动作 |
| 3 | guide_state_copy | 引导态文案与设计 §5.1 一致 |

#### 🟢 绿 — 实现

- 修复循环状态流、错误文案、引导态、耗时显示。
- 手动验收清单：真实 DeepSeek key 走通「提问 → 生成 → 执行 → 出表」、
  手改 SQL 重跑、坏列名触发修复、断网报错。

#### 🧪 测试 → 🔍 类型检查

`cargo test && cargo build`

#### 📦 提交

`polish(gui): agent repair-loop status flow, error copy and guide state`

## 里程碑

| Wave | 内容 | 验收 |
|---|---|---|
| 1（并行 1a/1b） | agent crate + `[agent]` 配置 | `cargo test -p duckanything-agent`、`cargo test -p duckanything-gui agent_config` 全绿 |
| 2 | GUI 集成 | `cargo test -p duckanything-gui` 全绿；fake 流程可点通 |
| 3 | 打磨 | `cargo test` 全绿 + 真实 key 手动验收 |
