# SQLite 支持（挂载查询）

## 1. 目标

让 DuckAnything 能把 SQLite 数据库文件当作数据源挂载查询。与现有 CSV/JSON/Parquet 支持同级的"一等格式"体验：CLI、MCP 工具、引擎三层一致。

一句话：`duckanything query data.sqlite "SELECT * FROM data_users"` 能用。

**范围决定：只做挂载查询，导出为 SQLite 格式暂不做**（`ExportFormat` 不加变体，export 通道不动；`.db` 导出语义不变）。后续如需导出，可在 `sqlite.rs` 写层基础上追加。

## 2. 技术选型

> **更新**：以下"不使用 sqlite_scanner"的结论已被推翻。现行设计是默认用 DuckDB 的 `sqlite_scanner` 扩展懒加载（本地 `LOAD` 失败时才 `INSTALL`，扩展不可用或 `DUCKANYTHING_ALLOW_DIR` 锁定模式下回退 `rusqlite` 物化），详见 [`sqlite-lazy-load.md`](sqlite-lazy-load.md)。`rusqlite` 仍保留用于只读枚举表名与列类型推断。

**（已过时）不使用 DuckDB 的 sqlite 扩展（sqlite_scanner），改用 `rusqlite`（bundled）。**

理由：
- duckdb-rs（截至 2.0.1 / DuckDB 2.0.1，crate 版本 1.20001）仍没有 `sqlite_scanner` feature，bundled 构建里没有该扩展；
- 运行时 `LOAD sqlite_scanner` 需要从 extensions.duckdb.org 在线下载，对离线 CLI/本地 MCP 工具不可接受；
- `rusqlite` + `bundled` feature 把 SQLite C 库静态编进二进制，离线可用，无运行时依赖。

代价：二进制体积增加约 1–2 MB；新增一个依赖。

## 3. 模块划分

| 模块 | 职责 |
|---|---|
| `src/core/engine.rs` | 挂载识别（扩展名 → FileFormat::Sqlite）、SQLite 物化挂载 |
| `src/core/sqlite.rs`（新） | SQLite 读隔离层：枚举表、读行、类型映射。engine.rs 只调用它，不直接碰 rusqlite |
| `src/core/export.rs` | 无需改动（ExportFormat 不加变体；`.db` → duckdb 语义不变） |
| `src/core/security.rs` | 无需改动（`validate_path` 逻辑通用） |
| `src/main.rs` | `cmd_describe` 遍历 `views` 逐个输出（其余子命令不改） |
| `src/mcp/tools.rs` | `load_file`/`list_files` 适配多视图（返回 `views` 数组）；`export_data` 不动 |
| `Cargo.toml` | 加 `rusqlite`（`cargo add rusqlite --features bundled`，取当前最新稳定版，bundled 静态编译 SQLite C 库） |

## 4. 挂载设计

### 4.1 识别

- 扩展名白名单新增：`.sqlite`、`.sqlite3` → `FileFormat::Sqlite`。
- `.db` 不加入挂载白名单：它与 duckdb 导出格式的扩展名语义冲突，且无法从扩展名区分 duckdb 文件与 sqlite 文件。（可选增强：按文件头 magic `SQLite format 3\0` 识别，初版不做，见"不做什么"。）

### 4.2 一个文件多个表 → 多个视图

SQLite 文件内含多张表，而现有挂载模型是"一个文件一个视图"。设计：

- 挂载时枚举 `sqlite_master` 中 `type='table'` 且名字不以 `sqlite_` 开头的用户表；
- 每张表物化为一个 DuckDB 内存表，视图命名 `{prefix}_{table}`，其中 `prefix` = 显式 alias 或文件 stem；
- 表名 → 视图名合法化（sanitize）：小写化，非 `[a-z0-9_]` 字符替换为 `_`，数字开头加 `t_` 前缀，结果与同挂载内其他视图名冲突时加数字后缀（`my_table`、`my_table_2`）。任何 sqlite 文件都可挂载成功；实际视图名通过 `load_file`/`list_files` 的 `views` 反馈给用户；
- `MountedFile` 增加 `views: Vec<String>`：`view_name` 保留为 prefix（对 CSV/JSON/Parquet 是唯一视图名），`views` 列出该挂载的全部实际视图名（CSV/JSON/Parquet 恰为一个元素）。消费方适配：
  - `cmd_describe`（main.rs）：遍历 `views` 逐个 describe 输出；
  - MCP `load_file`：返回 `views` 数组 + 每个视图的列信息；
  - MCP `list_files`：每个文件打印 `views` 数组；
  - MCP `describe`：按视图名查询，无需改动（物化视图与普通视图一致）；
- alias 冲突检查扩展到"prefix 与现有任何视图名/前缀不冲突"：显式 alias 冲突 → 报错（现有语义不变）；无 alias 时 stem 派生的 prefix 冲突 → 复用 `derive_view_name` 的 counter 机制自动加后缀（`shop` → `shop_2`，视图变 `shop_2_users`），挂载总是成功；

例：挂载 `shop.sqlite`（含 `users`、`orders` 表）→ 视图 `shop_users`、`shop_orders`。

### 4.3 只读保证

- rusqlite 以 `SQLITE_OPEN_READ_ONLY` 打开源文件，挂载过程绝不写源文件；
- 物化到 DuckDB 内存表后即与源文件脱钩，查询超时/重建连接不影响源文件。

### 4.4 物化与类型映射

- 挂载时全量读入：逐表 `SELECT *` 读 rusqlite 行 → 插入 DuckDB prepared statement。大文件的读取成本在挂载时一次性付出（与 CSV 的惰性读取不同，换取实现简单与查询期零耦合）；
- 类型映射（SQLite 动态类型 → DuckDB 静态类型，按列值推断）：
  - INTEGER → BIGINT；REAL → DOUBLE；TEXT → VARCHAR；BLOB → BLOB；
  - 全 NULL/空表 → VARCHAR（占位）；
  - 同列混合类型（SQLite 允许）→ 提升为 VARCHAR，值转字符串；
- 空库（零用户表）→ 挂载报错，消息说明文件里没有可挂载的表（错误变体见 4.6）。

### 4.5 rebuild 兼容

连接重建（查询超时不可恢复时）会重放全部挂载记录；SQLite 挂载记录重放时重新物化，行为与 CSV 一致，无需特殊处理。

### 4.6 错误处理

- `DuckAnythingError` 新增 `Sqlite(String)` 变体承载 rusqlite 错误（文件损坏、非 sqlite 文件、权限、锁冲突），Display 补对应分支，错误信息可辨识（如 `sqlite error: file is not a database`）；
- 空库（零用户表）→ 挂载报错（`Sqlite` 变体），消息说明文件里没有可挂载的表。

## 5. 导出（明确不做）

`ExportFormat` 不加 `Sqlite` 变体；扩展名推断不变（`.db` → duckdb）；`export` 子命令与 `export_data` 工具不动。后续如需导出，可在 `sqlite.rs` 基础上追加写层。

## 6. 依赖关系

```
engine.rs ──调用──> sqlite.rs（新，唯一接触 rusqlite 的地方）
engine.rs ──调用──> security.rs（不变）
cli.rs / main.rs / mcp/tools.rs ──透传──> engine.rs（无新参数）
```

## 7. 核心数据流

**挂载**：`mount_file(.sqlite)` → 校验路径/扩展名 → rusqlite 只读打开 → 枚举用户表 → 逐表读行 → 写入 DuckDB 内存表（`{prefix}_{table}`）→ 记录 MountedFile。

**查询**：与现有视图完全一致（`run_query` 直接查物化后的 DuckDB 表）。

## 8. 不做什么

- 不按文件头 magic 识别 `.db` 文件的真实格式（初版只认扩展名）；
- 不做 SQLite WAL/并发写场景的特殊处理（源文件只读打开，遇到锁冲突直接报错）；
- 不做增量/惰性挂载（全量物化，文件大小以内存可容纳为限，文档注明）;
- 挂载不加超时保护：物化是同步重操作，超大文件会阻塞到读完（与内存限制同属"非目标场景"，文档注明即可，不做中途回滚机制）；
- 不支持挂载 sqlite 视图（`sqlite_master` 中 `type='view'`），只挂用户表；
- CLI/MCP 层不加新参数（挂载按扩展名自动识别，复用现有 query/mount 入口）。

## 9. 文案同步

实现时同步更新所有提及支持格式的文案：MCP 工具 schema 描述（`load_file` 的 "csv, json, or parquet"、`describe` 等处）、README、AGENTS.md、`UnsupportedFormat` 错误信息中的格式枚举列表（`supported: csv, json, parquet, sqlite`，注意 markdown/duckdb 是导出专用格式，保持原分类）。

## 10. 测试策略

跟随现有布局（就地分散，tempfile 夹具）：
- `sqlite.rs`：读写层单测——类型映射（INTEGER/REAL/TEXT/BLOB/全 NULL/混合类型）、表名 sanitize（大写/空格/数字开头/冲突后缀）、用户表枚举（排除 `sqlite_` 内部表）；
- `engine.rs`：挂载集成测试——挂载 `.sqlite`/`.sqlite3` → 每表一视图可查询、`views` 字段、prefix counter 去重、alias 冲突报错、空库报错、损坏文件报错、只读保证（挂载后源文件 mtime/内容不变）、rebuild 重放；
- `tools.rs`：MCP 层——`load_file` 返回 `views` 数组 + 每视图列信息、`list_files` 打印 views、`describe` 对物化视图可用；
- `main.rs`：`cmd_describe` 多视图输出；
- 回归：现有 132 个测试不动、全绿；非 sqlite 格式行为不变。

## 11. 验收标准

1. 挂载 `.sqlite`/`.sqlite3` 文件后，其中每张用户表可通过 `{prefix}_{table}` 视图查询（CLI query / MCP run_sql）；
2. 挂载过程对源文件零写入（只读打开）；
3. 非 sqlite 格式行为完全不变；`.db` 扩展名语义不变（导出→duckdb，挂载→拒绝）；导出功能完全不动；
4. 损坏/非 sqlite 文件、空库给出清晰错误；
5. 全量测试通过（现有 132 个 + 新增用例），build 零 warning。
