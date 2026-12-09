# DuckAnything 工作计划：export 工具（数据保存为期望格式）

## 概述

依据 `docs/design/export-tool.md`（定稿），实现 `export` 能力：MCP 工具 `export_data` + CLI 子命令 `export`，支持 csv / json（数组）/ parquet / duckdb / markdown 五种格式。COPY/ATTACH 走引擎内部通道（SQL 只读约束不变），安全约束按设计 3.3（`DUCKANYTHING_EXPORT_DIR`、默认拒绝覆盖、拒绝撞已挂载数据源、失败清理半写产物、`table_name` 校验）。

环境注意：本机 `CARGO_TARGET_DIR` 已设置，构建产物在 `$CARGO_TARGET_DIR/debug/duckanything`，不在 `./target`。

## 步骤 1：基础层（类型 / 配置 / 路径校验）

### 1a：导出类型与错误变体

新增 `src/core/export.rs`，改动 `src/core/error.rs`、`src/core/mod.rs`、`src/core/security.rs`（标识符校验提取）、`src/core/engine.rs`（改调用提取后的校验）。

#### 🔴 红 — 测试

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | format_parse_ok | `"csv"/"json"/"parquet"/"duckdb"/"markdown"` 均解析为对应枚举 |
| 2 | format_parse_unknown | `"xlsx"` 报 `UnsupportedFormat`，错误消息列出全部五种格式 |
| 3 | format_infer_extension | `.csv/.json/.parquet/.duckdb/.db/.md/.markdown` 推断正确；`.txt` 推断为 None |
| 4 | format_infer_fallback | 推断 None 时回落默认 `csv` |
| 5 | identifier_validation | 提取到 `security.rs` 的 `validate_identifier`：合法名通过；空串/数字开头/含非法字符报错 |
| 6 | engine_alias_regression | 现有 alias 校验测试在改用提取函数后仍全部通过（回归） |
| 7 | error_display_export | 新错误变体（如 `Export(String)`）Display 可读 |

#### 🟢 绿 — 实现

- `ExportFormat` 枚举 + `parse`/`infer_from_extension`；`ExportResult { rows_exported, bytes_written, format, path }`；`ExportOptions`（overwrite、table_name、max_rows、timeout_secs）。
- `error.rs`：新增 `Export(String)` 变体；更新 `UnsupportedFormat` 消息。
- 把 `engine.rs` 的 `validate_alias` 核心逻辑提取为 `security.rs::validate_identifier`（pub(crate)），engine 复用。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything core::export core::error core::security && cargo build`

#### 📦 提交

`feat(core): export format types, identifier validation extraction, error variants`

### 1b：导出目录配置与路径校验

改动 `src/core/security.rs`（Config + validate_export_path）。

#### 🔴 红 — 测试

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | export_dir_set_inside_ok | 设置 `DUCKANYTHING_EXPORT_DIR` 后，目录内目标通过 |
| 2 | export_dir_set_outside_rejected | 目录外目标报错 |
| 3 | export_dir_unset_default | 未设置时默认限到 `<temp>/duckanything/`，目录自动创建 |
| 4 | parent_missing_rejected | 父目录不存在报错 |
| 5 | overwrite_default_rejected | 目标已存在且未 overwrite → 报错 |
| 6 | overwrite_allowed | `overwrite: true` → 通过 |
| 7 | mounted_source_collision | 目标 canonical 路径与已挂载数据源相同 → 报错（含 symlink 场景） |
| 8 | config_from_env | `Config::from_env` 读取 `DUCKANYTHING_EXPORT_DIR`；CLI partial 覆盖语义与 timeout 一致 |

#### 🟢 绿 — 实现

- `Config` 增加 `export_dir: Option<PathBuf>` 字段 + 环境变量解析。
- `validate_export_path(target, export_dir, overwrite, mounted_paths)`：canonicalize 前缀比对（同 `validate_path` 语义）、父目录检查、覆盖检查、挂载冲突检查。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything core::security && cargo build`

#### 📦 提交

`feat(core): export dir config and validate_export_path`

## 步骤 2：引擎导出通道（engine.rs，串行）

### 2a：COPY 通道（csv / json / parquet）

#### 🔴 红 — 测试

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | export_csv_happy | 挂载 fixture → export csv：内容含表头与全部行，`rows_exported`/`bytes_written` 正确 |
| 2 | export_json_array | 产物为纯 JSON 数组，与 `--format json` 语义一致（显式 `ARRAY true`） |
| 3 | export_parquet_schema | parquet 重新 mount 后 `describe` schema 保真 |
| 4 | export_nonreadonly_sql | `INSERT`/`COPY` 等被 `is_readonly_sql` 拒绝 |
| 5 | export_multiple_statements | 多语句 SQL 报错 |
| 6 | export_timeout_cleanup | 超时（小 timeout + 大扫描）→ `Timeout` 错误且目标文件不存在 |
| 7 | export_sql_error_cleanup | SQL 失败 → 无残留目标文件 |
| 8 | overwrite_fresh_file | overwrite 后产物为全新内容（旧内容不残留） |
| 9 | timeout_regression | 现有 run_query 超时/重建测试仍通过（复用同一 worker 模式的回归） |

#### 🟢 绿 — 实现

- `Engine::export_query(sql, target, format, opts)`：复用 `run_query_inner` 的 worker-thread + `InterruptHandle` 超时模式；内部执行 `COPY (<sql>) TO '<target>' (FORMAT ..., ARRAY true)`（json）；SQL 先过 `is_readonly_sql` + 多语句检查；失败路径删除目标文件（清理失败仅 warn）。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything core::engine && cargo build`

#### 📦 提交

`feat(engine): COPY-based export for csv/json/parquet with timeout and failure cleanup`

### 2b：duckdb 通道（ATTACH + CTAS）

#### 🔴 红 — 测试

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | export_duckdb_happy | 产物 `.duckdb` 在测试内 ATTACH 后可查到表，行数/内容正确 |
| 2 | table_name_default | 缺省表名为 `data` |
| 3 | table_name_custom | 自定义表名生效 |
| 4 | table_name_invalid | 非法 `table_name`（空/数字开头/特殊字符）报错 |
| 5 | overwrite_fresh_db | overwrite 后旧库内容不残留（先删后 ATTACH） |
| 6 | ctas_failure_cleanup | CTAS 失败 → 无残留文件且 ATTACH 已 DETACH（连接可继续用） |
| 7 | table_name_for_nonduckdb | 非 duckdb 格式传 `table_name` → 忽略或报错（定：报错，避免静默误解） |

#### 🟢 绿 — 实现

- duckdb 分支：overwrite 时先删旧文件 → `ATTACH '<target>' AS duckanything_export` → `CREATE TABLE "<table_name>" AS (<sql>)` → `DETACH`；任一步失败统一清理文件并确保 DETACH。
- `table_name` 用 `validate_identifier` 校验。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything core::engine && cargo build`

#### 📦 提交

`feat(engine): duckdb format export via ATTACH + CTAS`

### 2c：markdown 通道 + ExportResult 汇总

#### 🔴 红 — 测试

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | export_markdown_happy | 产物与 `format.rs` markdown 输出一致 |
| 2 | markdown_max_rows_param | `max_rows` 参数截断生效 |
| 3 | markdown_max_rows_default | 缺省取全局配置 `max_rows` |
| 4 | markdown_overwrite | 覆盖语义与 COPY 通道一致 |

#### 🟢 绿 — 实现

- markdown 分支：`run_query`（复用现有超时机制）→ `format.rs` 格式化 → 原子写盘（内存格式化完再写）。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything core::engine && cargo build`

#### 📦 提交

`feat(engine): markdown export channel with max_rows`

## 步骤 3：两个入口（并行）

### 3a：MCP 工具 export_data

改动 `src/mcp/tools.rs`、`src/mcp/server.rs`。

#### 🔴 红 — 测试

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | tool_tryfrom_args | 参数解析：sql/file 必填，format/table_name/overwrite/max_rows/timeout_secs 可选 |
| 2 | tool_listed | `tools/list` 含 `export_data`，`read_only_hint=false`、`destructive_hint=false`、`idempotent_hint=false` |
| 3 | tool_call_happy | 调用返回 `{"ok":true,"data":{rows,bytes,path,format}}` envelope |
| 4 | tool_call_error | 校验失败/SQL 失败映射为 isError 结果，消息可读 |
| 5 | tools_list_regression | 现有四工具 `tools/list`/调用测试仍通过 |

#### 🟢 绿 — 实现

- `ExportDataTool`（TryFrom `CallToolRequestParams`）加入 `tool_box!` 列表；`server.rs` dispatch 增加分支。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything mcp && cargo build`

#### 📦 提交

`feat(mcp): export_data tool`

### 3b：CLI 子命令 export

改动 `src/cli.rs`、`src/main.rs`。

#### 🔴 红 — 测试

| # | 测试用例 | 简明描述 |
|---|---|---|
| 1 | cli_parse | `export <file> "<sql>" --to <out> [--format] [--overwrite] [--table-name] [--max-rows] [--timeout-secs]` 解析正确 |
| 2 | cli_e2e_csv | 端到端：mount fixture → export → 产物文件内容正确 |
| 3 | cli_unsupported_format | 错误消息列出全部五种格式 |
| 4 | cli_query_regression | 现有 `query`/`describe` 子命令测试仍通过 |

#### 🟢 绿 — 实现

- clap 子命令 `export`，与 `query` 子命令对齐（数据源位置参数 + `--to` 输出路径），调用同一 `Engine::export_query`。

#### 🧪 测试 → 🔍 类型检查

`cargo test -p duckanything cli && cargo build`

#### 📦 提交

`feat(cli): export subcommand`

## 步骤 4：文档收尾

### 4a：README / AGENTS.md 更新

#### 🟢 实现

- README：新工具/子命令说明、`DUCKANYTHING_EXPORT_DIR`、默认临时目录行为、格式清单。
- AGENTS.md：工具数（4→5）、export 语义要点（内部通道、安全约束）。

#### 📦 提交

`docs: export tool usage and security model`

## Wave 并行策略

### Wave 1：基础层（2 个并行任务）
- 任务 A：1a（export.rs / error.rs / security.rs 标识符提取）
- 任务 B：1b（security.rs Config + validate_export_path）
- ⚠️ 1a 与 1b 都可能触碰 `security.rs`：约定 1a 只做标识符提取（函数级新增），1b 只做 Config/validate_export_path，合并时人工确认无冲突；若冲突则 1b 等 1a。

### Wave 2：引擎通道（串行单任务，同文件 engine.rs）
- 2a → 2b → 2c

### Wave 3：入口（2 个并行任务 + 1 文档任务）
- 任务 A：3a（tools.rs / server.rs）
- 任务 B：3b（cli.rs / main.rs）
- 任务 C：4a（README / AGENTS.md，与代码无文件冲突，可并行）

## 依赖关系总览

```
1a ─┬─→ 2a ─→ 2b ─→ 2c ─┬─→ 3a ─┐
1b ─┘                    └─→ 3b ─┼─→ 完成
                          4a ───┘（4a 仅依赖设计定稿）
```

## 测试覆盖汇总

| Wave | 并行数 | 模块 | 步骤 | 测试用例数 |
|---|---|---|---|---|
| 1 | 2 | export.rs / error.rs / security.rs | 1a, 1b | 7 + 8 |
| 2 | 1（串行） | engine.rs | 2a, 2b, 2c | 9 + 7 + 4 |
| 3 | 3 | mcp / cli / docs | 3a, 3b, 4a | 5 + 4 + 0 |

## 备注

- 已知限制（有意不做）：`.duckdb` mount 支持（后续独立需求）、NDJSON、XLSX/Arrow IPC、导出进度回调。
- 非 duckdb 格式传 `table_name` 定为报错（防静默误解），见 2b 测试 #7。
- 失败清理只删本次导出的目标文件；清理失败仅 warn 不吞错。
- MCP envelope 沿用 `{"ok":true,"data":...,"metadata":{...}}` 约定。
