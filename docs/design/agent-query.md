# Agent 查询（NL→SQL）设计文档

状态：定稿（关键决策已确认，见 §9）
日期：2026-12-18

## 1. 目标

GUI 主区为**单一查询面板**（不设 Tab 切换）：上半部「询问 Agent」输入框，
用户输入自然语言问题（如「上个月销售额最高的前 5 个城市」），Agent 基于已挂载
视图的 schema 生成一条只读 SQL，**写入下方可编辑的「SQL 命令」编辑器并自动
执行**；用户也可以直接在「SQL 命令」里手写 SQL 运行（原 SQL 查询能力完全保留，
不再单独设 Tab）。结果显示在下方结果区（DataTable + 分页）。

核心价值：**帮用户免手写 SQL**，同时保留手写微调的入口。不是聊天机器人——
过程不展示对话气泡，只显示一行状态；产物就是一条 SQL + 一张结果表。

非目标（v1）：
- 多轮对话 / 聊天式 UI（每次提问独立，无会话记忆）
- Agent 直接导出、写操作（Engine 本身只读）
- CLI / MCP 侧暴露 Agent（crate 设计为 lib，后续可复用，本期只接 GUI）

## 2. 已确认的决策

1. **LLM 接入**：OpenAI 兼容 API（`base_url` + `api_key` + `model`），
   可接 DeepSeek / Qwen / OpenAI / 本地 vLLM 等。
2. **循环形态**：原生 function calling（OpenAI `tools` / `tool_calls` 协议），
   system prompt 保持 ReAct 风格引导（先思考、先看 schema、再提交 SQL）。
3. **产物形态**：Agent 最终输出一条 SQL → 写入可编辑的「SQL 命令」编辑器
   → 校验只读 → 自动执行 → 结果进 DataTable。用户可随时手改编辑器中的 SQL
   重新运行；Agent 不自行消费完整查询结果。

## 3. 架构

新增 lib crate，依赖方向 `gui → agent → core`（agent 不依赖 gpui）：

```
crates/agent/   lib "duckanything-agent"
  src/types.rs      AgentConfig / AgentEvent / AgentOutcome
  src/prompt.rs     system prompt 构建（纯函数，可单测）
  src/llm.rs        OpenAI 兼容客户端（reqwest blocking）+ LlmClient trait
  src/tools.rs      工具 JSON schema 定义 + 参数解析（纯函数）
  src/loop.rs       ReAct 主循环（对 LlmClient 泛化，可注入 fake 测试）
crates/gui/src/agent.rs   Agent 面板（询问输入、状态行、设置弹窗）
```

- LLM 客户端用 `reqwest` **blocking**（在 GPUI `background_executor().spawn`
  的线程池里跑，与 Engine 的同步调用模型一致，不引入 tokio runtime 纠缠）。
- 循环通过 `LlmClient` trait 抽象，测试注入 fake 客户端，不发真实网络请求。

## 4. Agent 循环

### 4.1 工具集（全部复用 Engine，天然只读）

| 工具 | 参数 | 返回（喂回模型） |
|---|---|---|
| `list_views` | — | 所有挂载视图名 + 格式徽标（CSV/Parquet/SQLite…） |
| `describe_view` | `view` | 列名、类型、前 3 行样例（受 §7 隐私开关控制） |
| `submit_sql` | `sql` | **终止工具**：提交最终 SQL，循环结束 |

- `list_views` 结果在首轮请求时**自动注入 system prompt**（视图列表几乎总是
  必需，省一轮工具调用）；`describe_view` 由模型按需调用。
- `submit_sql` 作为终止工具使 function calling 循环形态统一：模型要么调工具，
  要么提交 SQL；提交即出循环。

### 4.2 流程

```
用户问题
  │
  ▼
LLM 请求（system: ReAct 引导 + 视图列表 / user: 问题 / tools: 上述三个）
  │◄── 模型调用 describe_view ──► Engine 取 schema ──► 结果作为 tool 消息回传 ──┐
  │                                                                            │
  ▼（循环最多 8 轮）                                                            │
submit_sql(sql) ──► is_readonly_sql 校验 ──► Engine 执行（复用现有超时/worker）   │
  │                                    │                                       │
  │                          SQL 执行失败                                       │
  │                                    │── 错误信息回传模型修复（最多 2 次）──►──┘
  ▼
AgentOutcome { sql, result | error }
```

- **SQL 修复循环**是 ReAct 的实际价值点：执行报错（列名错、类型不匹配等）
  把 DuckDB 错误原文喂回模型重生成，最多 2 次，状态行显示「修复中 (1/2)」。
- 轮次上限 8：超限未提交 SQL → 把模型当前文本回复原样展示 + 提示重试。

### 4.3 AgentEvent（循环 → UI 的进度流）

```rust
enum AgentEvent {
    Thinking,                    // 状态行: 正在分析表结构…
    DescribingView(String),      // 状态行: 正在查看 <view> 的结构…
    Repairing(usize),            // 状态行: SQL 执行失败，修复中 (n/2)…
    Finished(AgentOutcome),
}
```

UI 只消费状态行 + 最终产物，不展示中间推理文本。

## 5. GUI（crates/gui/src/agent.rs）

### 5.1 线框图（ASCII）

**主窗口 · 统一查询面板**（与 `gui-design.md` §4.0 同一窗口；主区不再分
Tab，自上而下：询问 Agent → SQL 命令 → 结果区）：

```
┌──────────────────────────────────────────────────────────────────────────────┐
│ DuckAnything                                                          ─ □ ✕ │
├────────────┬────────────┬────────────────────────────────────────────────────┤
│ 文件     ◂ │ MinIO 文件  │ ┌───────────────────────────────────────────────┐ │
│ ┌────────┐ │ [bucket/da…]│ │ 询问 Agent                      [ ⚙ Agent设置 ]│ │
│ │ sales  │ │ orders.csv  │ │ ┌───────────────────────────────────────────┐ │ │
│ │ [CSV]✎🗑│ │ users.parq… │ │ │ 上个月销售额最高的前 5 个城市             │ │ │
│ │ /Users…│ │ logs/       │ │ └───────────────────────────────────────────┘ │ │
│ ├────────┤ │             │ │ 状态行: ⟳ 正在查看 sales 的结构…              │ │
│ │ shop_i…│ │ [ 刷新 ]    │ ├───────────────────────────────────────────────┤ │
│ │[SQLite]✎🗑│ 双击插入路径 │ │ SQL 命令                                      │ │
│ ├────────┤ │             │ │ ┌───────────────────────────────────────────┐ │ │
│ │ orders…│ │             │ │ │ SELECT city, sum(amount) AS total         │ │ │
│ │[Parq]✎🗑│ │             │ │ │ FROM sales WHERE month(date) = month(     │ │ │
│ └────────┘ │             │ │ │   now() - interval '1 month')             │ │ │
│            │             │ │ │ GROUP BY city ORDER BY total DESC LIMIT 5 │ │ │
│ [ + 添加 ] │             │ │ └───────────────────────────────────────────┘ │ │
│ [MCP 服务] │             │ │ [Run ▸ ⌘⏎]   [格式: table ▾]                  │ │
│            │             │ ├───────────────────────────────────────────────┤ │
│            │             │ │ 结果 DataTable（动态列，虚拟滚动）             │ │
│            │             │ │ ┌────┬─────────┬─────────┐                  │ │
│            │             │ │ │city│ total   │ …       │                  │ │
│            │             │ │ │上海│ 98210.00│         │                  │ │
│            │             │ │ └────┴─────────┴─────────┘                  │ │
│            │             │ │ ◀ 上一页 │ 第 1 / 1 页 │ 下一页 ▶            │ │
│            │             │ ├───────────────────────────────────────────────┤ │
│            │             │ │ 状态栏: 5 行 · 8 ms · 第 1/1 页               │ │
└────────────┴────────────┴────────────────────────────────────────────────────┘
```

- 询问 Agent 行：标签与 `[ ⚙ Agent 设置 ]` 同一行，设置按钮常驻右上角。
- 问题输入框：gpui-kit `Editor` 多行，**⌘⏎（cmd+enter）** 提交提问；
  Agent 运行中 loading 防重复。
- 状态行：单行文本，实时反映 AgentEvent（见 §4.3），完成后显示耗时。
- **SQL 命令编辑器**（原 SQL Editor）：可编辑、语法高亮。Agent 产出的 SQL
  **直接写入此编辑器并自动执行**；用户也可随时手写/手改 SQL，按 Run（⌘⏎）
  执行——手写路径与 Agent 路径共用同一编辑器与执行管线，不再分 Tab。
- **快捷键作用域**：⌘⏎ 按**焦点**分发——焦点在「询问 Agent」输入框时提交
  提问，焦点在「SQL 命令」编辑器时执行 Run；两个输入区不会同时响应。
- 工具行 Run + 格式选择：沿用原 SQL 查询的工具行。
- 结果区：DataTable + 分页 + 状态栏，完全复用现有实现。

**Agent 设置对话框**（⚙，询问 Agent 行右上角打开）：

```
┌─ Agent 设置 ────────────────────────────────────────────────┐
│                                                            │
│ Base URL* ┌──────────────────────────────────────────────┐ │
│           │ https://api.deepseek.com/v1                  │ │
│           └──────────────────────────────────────────────┘ │
│ API Key   ┌──────────────────────────────────────────────┐ │
│           │ ••••••••••••••••••••••••        (密文显示)   │ │
│           └──────────────────────────────────────────────┘ │
│ Model*    ┌──────────────────────────────────────────────┐ │
│           │ deepseek-chat                                │ │
│           └──────────────────────────────────────────────┘ │
│                                                            │
│ [x] 发送样例数据                                           │
│   ⚠ 开启后，每个视图前 3 行样例将随请求发送到所配置的      │
│     API 端点（默认关闭，仅发送视图名与列名/类型）。        │
│                                                            │
│ 说明：你的问题与生成的 SQL 会发送到上述端点（功能本身）。  │
│ 配置保存在 ~/.config/duckanything/duckanything.toml。      │
│                                                            │
│                                          [ 取消 ] [ 保存 ] │
└────────────────────────────────────────────────────────────┘
```

**关键状态**（同一面板在不同阶段的样子，仅列差异区）：

```
── 引导态（未配置）─────────────────────────────────────────────
│ 询问 Agent                                    [ ⚙ Agent设置 ]│
│                                                              │
│   先在 [ ⚙ Agent 设置 ] 中配置模型 API（Base URL / Key /     │
│   Model），即可用自然语言查询数据。                           │
│   ┌──────────────────────────────┐                           │
│   │ 问题输入框（禁用，灰显）     │   （SQL 命令与结果区      │
│   └──────────────────────────────┘     正常可用，不受影响） │

── 运行中（Agent 循环）─────────────────────────────────────────
│ 状态行: ⟳ 正在生成 SQL…        （询问输入框 loading 防重复） │
│ （SQL 命令编辑器与结果区维持上一次的内容，直到新 SQL 产出；  │
│   Agent 运行中 Run 按钮可用，但写入会等本轮结束）           │

── 修复失败（修复循环耗尽）─────────────────────────────────────
│ 状态行: ✕ SQL 执行失败（修复 2 次未成功）: column "moth" does │
│         not exist — 可直接在下方编辑器修改后 Run             │
│ ┌──────────────────────────────────────────────┐             │
│ │ SELECT … FROM sales WHERE moth(date) = …     │ ← 最后一条 │
│ └──────────────────────────────────────────────┘   SQL 留在 │
│                                                    编辑器中  │
```

### 5.2 Agent 设置弹窗（⚙）

字段：`Base URL`*、`API Key`（密文显示）、`Model`*、
`[ ] 发送样例数据`（默认关，见 §7）。存 `duckanything.toml`（与全局配置
同文件，不写入 `data_sources.toml`）：

```toml
[agent]
base_url = "https://api.deepseek.com/v1"
api_key  = "sk-…"
model    = "deepseek-chat"
send_samples = false
```

- 写时机与挂载列表一致（变更立即写盘，失败仅 Notification）。
- 未配置时 Agent 面板显示引导态：「先在 ⚙ Agent 设置 中配置模型 API」，
  输入框禁用。
- API Key 明文存本地配置文件——与现有 S3 secret key 的存储策略一致。

## 6. Prompt 设计（prompt.rs）

System prompt（中文，随视图列表注入）要点：

```
你是 DuckAnything 的数据查询助手。用户会用自然语言提问，你的任务是通过
工具了解表结构，最终提交一条可在 DuckDB 执行的只读 SELECT SQL。

规则：
1. 只生成单条 SELECT 语句；禁止任何写操作（INSERT/UPDATE/CREATE…）。
2. 只使用 list_views 中列出的视图名，不要臆造表或列。
3. 不确定列结构时，先用 describe_view 查看，不要猜。
4. 方言为 DuckDB（可用 date_trunc、strftime 等函数）。
5. 思考清楚再行动：先明确问题涉及哪些视图与过滤条件，再查结构，最后提交。
6. 通过 submit_sql 工具提交最终 SQL，不要在文本里输出 SQL。
```

当前日期注入 prompt（处理「上个月」等相对时间表述）。

## 7. 安全与隐私

- **只读保证**：Agent 产出的 SQL 与手写 SQL 走同一 `is_readonly_sql` 校验 +
  Engine 只读连接，模型无法绕过。
- **数据出域最小化**：发送给 LLM 的内容 = 视图名 + 列名/类型 +
  （可选）每视图前 3 行样例。样例数据默认**不发送**（`send_samples = false`），
  设置弹窗开启时提示「样例数据将发送到所配置的 API 端点」。
- 用户问题与生成的 SQL 必然出域（这是功能本身），在设置弹窗说明文字中注明。
- LLM 请求超时 60s；单次提问整体无额外超时（轮次上限即兜底）。

## 8. 错误处理

| 情形 | 表现 |
|---|---|
| 未配置 Agent | 面板引导态，输入框禁用 |
| 网络 / 401 / 404（模型不存在） | Notification + 状态行显示错误摘要 |
| 模型不调 submit_sql（闲聊 / 超轮次） | 展示其文本回复 + 「重试」按钮 |
| SQL 校验失败（模型违反只读） | 当作执行失败进入修复循环，错误注明原因 |
| SQL 执行失败且修复耗尽 | 状态行错误 + 最后一条 SQL 留在编辑器中，可手改后 Run |
| 无挂载视图 | 状态行提示「请先在左侧添加数据源」 |

## 9. 待定问题

1. ~~LLM 接入~~ → OpenAI 兼容 API
2. ~~循环形态~~ → 原生 function calling + ReAct 风格 prompt
3. ~~产物形态~~ → Agent 输出 SQL，GUI 执行并展示结果（非聊天流）

## 10. 测试

- `crates/agent` 单测（不发真实请求）：
  - prompt 构建：视图列表注入、日期注入、send_samples 开关对样例的控制
  - 工具 schema 与参数解析（含非法参数）
  - 循环逻辑（fake `LlmClient`）：正常路径、describe 多轮、
    SQL 报错修复 1 次成功 / 2 次耗尽、超轮次、拒绝只读违规 SQL
  - `submit_sql` 终止语义
- GUI 侧：Agent 产出 SQL 写入「SQL 命令」编辑器并自动执行、手写 SQL 正常
  Run、设置读写 `duckanything.toml` 的 `[agent]` 段。

## 11. 实现拆分

- **W1** `crates/agent`：types / prompt / llm / tools / loop + 全部单测
  （fake client，可独立验收 `cargo test -p duckanything-agent`）。
- **W2** GUI：统一查询面板（询问 Agent 输入 + 状态行 + SQL 命令编辑器接线 +
  设置弹窗与 `[agent]` 配置持久化）。
- **W3** 打磨：修复循环状态流、错误文案、引导态。
