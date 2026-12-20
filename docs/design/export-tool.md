# 设计文档：export 工具（数据保存为期望格式）

## 1. 目标

新增一个 `export` 能力：将查询结果（或整个视图）保存为用户期望的文件格式。
覆盖两个入口：

- **MCP 工具** `export_data`：AI agent 在会话中把查询结果落盘，供后续下载/共享/二次加工。
- **CLI 子命令** `export`：脚本化场景一条命令完成「查询 + 落盘」。

## 2. 模块划分

| 模块 | 职责 | 改动 |
|---|---|---|
| `src/core/engine.rs` | 新增 `export_query()`：执行 SQL 并把结果写入目标文件 | 新增 |
| `src/core/export.rs`（新） | 导出格式枚举、目标路径校验（写入方向）、覆盖策略 | 新增 |
| `src/core/security.rs` | 新增 `validate_export_path()`：父目录存在、allow_dir 约束、覆盖检查 | 修改 |
| `src/mcp/tools.rs` | 新增 `ExportDataTool`，注册到 tool handler | 修改 |
| `src/cli.rs` + `src/main.rs` | 新增 `export` 子命令 | 修改 |

## 3. 关键设计决策

### 3.1 导出实现方式：DuckDB `COPY` 而非 Rust 侧格式化

两条路线：

- **A. DuckDB `COPY (<sql>) TO '<file>' (FORMAT ...)`**：DuckDB 原生流式导出，支持 CSV/JSON/Parquet，类型保真（Parquet 保留 schema），大结果集不占内存。
- **B. 复用 `format.rs`**：跑查询 → 拿 `QueryResult` → 格式化成文本 → 写文件。能产出 Markdown/Table，但 Parquet 无法产出，且大结果全量驻留内存。

**选 A 为主**：CSV/JSON/Parquet 走 `COPY`；DuckDB 数据库文件走 `ATTACH + CREATE TABLE AS SELECT`（同样为引擎内部通道）；Markdown 作为补充走路线 B（小结果集、给人看的场景），Table 格式不提供（纯终端展示，落盘无意义）。

`COPY`/`ATTACH` 是写语句，会绕过 `is_readonly_sql` 检查——实现上不把这些语句交给 SQL 通道，而是引擎内部用参数化 API 执行，SQL 通道的只读约束不变。

### 3.2 支持的格式

| 格式 | 通道 | 说明 |
|---|---|---|
| `csv` | COPY | 默认格式，带表头 |
| `json` | COPY | JSON 数组（显式 `ARRAY true`，与现有 `--format json` 输出一致；NDJSON 不暴露，大文件场景推荐 parquet） |
| `parquet` | COPY | 类型保真，推荐用于大结果集 |
| `duckdb` | ATTACH + CTAS | 结果集写入 `.duckdb` 数据库文件，成为一张表（表名由 `table_name` 指定，默认 `data`）；同样类型保真，且产物可被本工具重新 mount 查询 |
| `markdown` | format.rs | 小结果集，受 `max_rows` 限制 |

`duckdb` 格式的覆盖语义：目标文件已存在且未显式 `overwrite` 时拒绝；`overwrite: true` 时先删除旧文件再 ATTACH，保证产物是确定性的（不会往旧库里追加表）。

格式推断：优先取显式 `format` 参数；未显式给时按目标文件扩展名推断；无法推断时默认 `csv`。

### 3.3 安全与写保护（当前项目是纯只读，这是最大的语义变化）

- **导出目录约束（独立于 `allow_dir`）**：新增环境变量 `DUCKANYTHING_EXPORT_DIR`（`Config` 新字段 `export_dir`）。
  - 已设置：导出目标必须落在该目录内（canonicalize 后前缀比对，同 `validate_path` 语义）。
  - 未设置：默认限到系统临时目录下的 `duckanything/` 子目录（按需自动创建）——开箱即用且默认安全。
  - `allow_dir` 只管输入文件，不参与导出约束，两个开关语义互不污染。
- **路径校验**：新函数 `validate_export_path()`——父目录存在（默认目录由引擎自动创建）；`export_dir` 前缀约束；覆盖检查；不得与已挂载数据源同路径。
- **失败清理**：导出未成功完成（超时 interrupt、SQL 失败）时，删除本次创建/覆盖的目标文件，避免半写产物残留污染重试路径；清理失败只记 warn 日志，不吞原始错误。markdown 通道先在内存格式化完再写盘，天然原子。
- **覆盖策略**：默认**拒绝覆盖已存在的文件**；显式 `overwrite: true` 才允许。防止 agent 误删用户数据。
- **只读声明**：MCP tool 的 `read_only_hint = false`、`destructive_hint = false`（默认不覆盖）、`idempotent_hint = false`。
- `max_rows`：Markdown 通道受 `max_rows` 限制——工具可选参数 `max_rows`（CLI `--max-rows`），缺省取全局配置值；COPY 通道不受限（导出本意就是全量数据），但受查询 `timeout_secs` 约束。

### 3.4 输入

- `sql`：与 `duckanything_run_sql` 相同的只读 SQL（SELECT/WITH/FROM），导出其结果集。
- `file`：目标输出路径。
- `format`：可选，见 3.2。
- `table_name`：可选，仅 `duckdb` 格式有效，结果集写入的表名，默认 `data`。合法性校验复用 `validate_alias` 同款规则（`[a-z0-9_]+` 且不以数字开头），不合法直接报错——导出走内部通道，标识符校验是主防线，双引号拼接仅是纵深防御。
- `overwrite`：可选，默认 false。
- `timeout_secs`：可选，同 `duckanything_run_sql` 语义。

CLI 形态：`duckanything export <file数据源> "<sql>" --to <输出路径> [--format ...] [--overwrite]`（与 `query` 子命令对齐：数据源作为位置参数）。

## 4. 核心数据流

```
调用方（MCP tool / CLI）
  → validate_export_path（父目录 / allow_dir / 覆盖检查）
  → engine.export_query(sql, target, format, overwrite, table_name)
      ├─ csv/json/parquet: DuckDB 内部 COPY 流式写盘
      ├─ duckdb: 先删旧文件（overwrite 时）→ ATTACH → CREATE TABLE AS SELECT → DETACH
      └─ markdown: run_query → format.rs → 写文件
  → 返回 ExportResult { rows_exported, bytes_written, format, path }
```

MCP envelope 沿用现有 `{"ok": true, "data": ..., "metadata": {...}}` 约定。

## 5. 不做什么

- 不支持导出为 XLSX / Arrow IPC（后续可加）。
- 不支持导出整个视图的快捷方式（`SELECT * FROM view` 即可表达）。
- 不做导出进度回调 / 异步任务。
- 不改动现有四个工具与只读 SQL 通道的行为。

## 6. 验收标准

1. `export` 三种 COPY 格式 + duckdb + markdown 均可落盘且内容正确（Parquet 重新 mount 后 `describe` 验证 schema 保真；`.duckdb` 产物在测试内通过引擎内部 ATTACH 验证表内容——`load_file` 支持 `.duckdb` 属后续独立需求，本次不做）。
2. 未设 `overwrite` 时对已存在文件报错；设了才覆盖。
3. 设置 `DUCKANYTHING_EXPORT_DIR` 后，目标路径在目录外时报错；未设置时导出被限到默认临时目录内。
4. SQL 通道仍然拒绝 COPY/INSERT 等写语句（只读约束未被绕开）。
5. MCP 工具与 CLI 子命令共享同一引擎导出路径；`cargo test` 覆盖上述场景。

## 7. 已决议题（原开放问题）

- Markdown 保留（复用 `format.rs` 成本低，给人看的落盘场景真实存在）。
- JSON 用数组形式（显式 `ARRAY true`）；NDJSON 不暴露。
- CLI 按 `export <file> "<sql>" --to <out> [--format] [--overwrite] [--table-name] [--max-rows] [--timeout-secs]` 设计。
- 导出目录约束采用独立开关 `DUCKANYTHING_EXPORT_DIR`，未设置时默认限到临时目录 `duckanything/` 子目录（方案 B）。
- `load_file` 支持 `.duckdb` 为后续独立需求，本次不做（方案 A）。
