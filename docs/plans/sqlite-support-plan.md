# 工作计划：SQLite 挂载查询支持

## 概述

按 `docs/design/sqlite-support.md` 实施：新增 `rusqlite`（bundled）依赖，SQLite 文件挂载为多个物化视图（`{prefix}_{table}`），打通 CLI `describe`、MCP `load_file`/`list_files` 的多视图返回。共 7 个子步骤、7 个 commit、4 个 Wave（前三个串行，最后 3 任务并行）。

## 步骤 1：基础层（依赖 + 类型 + 错误变体）

### 1a：Cargo 依赖与基础类型

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T1.1 | `Sqlite` 错误变体 Display | `DuckAnythingError::Sqlite("...")` 输出含 `sqlite error:` 前缀，可辨识 |
| T1.2 | `FileFormat::Sqlite` 存在 | 变体可构造、可匹配（编译期保证 match 分支完整） |

**🟢 绿 — 实现**
- `cargo add rusqlite --features bundled`
- `FileFormat` 加 `Sqlite` 变体（`read_fn` 对 Sqlite 不适用——物化挂载不走表函数，match 分支返回 `unreachable!` 或重构为 Option，实现时取最小改动）
- `DuckAnythingError` 加 `Sqlite(String)` + Display 分支

**🧪 测试 → 🔍 类型检查**：`cargo test && cargo build 2>&1 | grep -i warn`（注意：产物在 `$CARGO_TARGET_DIR`，不在 `./target`）

**♻️ 重构**：无

**📦 提交**：`feat(core): add FileFormat::Sqlite and DuckAnythingError::Sqlite foundations`

## 步骤 2：SQLite 读隔离层

### 2a：`src/core/sqlite.rs`（新模块）

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T2.1 | 用户表枚举 | 排除 `sqlite_` 内部表与视图，只返回 `type='table'` 用户表 |
| T2.2 | 类型映射——基本类型 | INTEGER→BIGINT、REAL→DOUBLE、TEXT→VARCHAR、BLOB→BLOB |
| T2.3 | 类型映射——全 NULL/空表 | 列类型为 VARCHAR 占位 |
| T2.4 | 类型映射——混合类型列 | 同列 INTEGER+TEXT → 提升为 VARCHAR，值转字符串 |
| T2.5 | 表名 sanitize | 大写→小写、空格/特殊字符→`_`、数字开头→`t_` 前缀、冲突→数字后缀 |
| T2.6 | 读行 | 含 NULL、BLOB、负数、Unicode 文本的行能完整读出 |
| T2.7 | 损坏文件 | 非 sqlite 内容 → 返回 `Sqlite` 错误 |
| T2.8 | 空库 | 零用户表 → 返回错误，消息说明无可挂载表 |

**🟢 绿 — 实现**：只读打开（`SQLITE_OPEN_READ_ONLY`）、枚举、逐表读行、类型推断、sanitize 函数。engine.rs 之外唯一接触 rusqlite 的地方。

**🧪 测试**：`cargo test sqlite`

**♻️ 重构**：类型推断逻辑若重复则提取。

**📦 提交**：`feat(core): add sqlite read layer (enumerate, materialize rows, sanitize)`

## 步骤 3：引擎挂载集成

### 3a：engine.rs 挂载识别与物化

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T3.1 | 挂载 `.sqlite` | 每张用户表生成 `{prefix}_{table}` 视图，`SELECT` 可查、数据正确 |
| T3.2 | 挂载 `.sqlite3` | 同上 |
| T3.3 | `MountedFile.views` | sqlite 挂载列出全部视图；CSV 挂载恰为一个元素（回归） |
| T3.4 | prefix counter 去重 | 无 alias 重复挂载同 stem → `shop`、`shop_2`，视图 `shop_2_users` |
| T3.5 | 显式 alias 冲突 | alias 撞现有视图 → 报错（现有语义） |
| T3.6 | alias 指定 prefix | `--alias mys` → 视图 `mys_users` |
| T3.7 | 空库/损坏文件 | 挂载报错，连接状态不被破坏（可继续挂载其他文件） |
| T3.8 | 只读保证 | 挂载前后源文件内容 hash 不变 |
| T3.9 | rebuild 重放 | 触发连接重建后 sqlite 视图仍可查 |
| T3.10 | `.db` 拒绝 | `.db` 挂载仍报 UnsupportedFormat，且错误信息枚举含 `sqlite` |

**🟢 绿 — 实现**：扩展名白名单加 `.sqlite`/`.sqlite3`；`mount_file` 分派到 `sqlite.rs` 物化；`MountedFile`/`MountInfo` 加 `views` 字段；`UnsupportedFormat` 消息更新格式列表。

**🧪 测试**：`cargo test`（全量，重点回归 CSV/JSON/Parquet）

**♻️ 重构**：挂载分派若 if-else 过长可提取 match。

**📦 提交**：`feat(engine): mount sqlite files as materialized views`

## Wave 4：消费方适配（3 个并行任务）

### 4a：main.rs `cmd_describe` 多视图

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T4a.1 | describe sqlite 文件 | 输出全部视图（每视图一段列信息） |
| T4a.2 | describe CSV 回归 | 单视图输出不变 |

**🟢 绿 — 实现**：遍历 `mount.views` 逐个 `describe_view` 输出。

**📦 提交**：`feat(cli): describe all views of a mounted sqlite file`

### 4b：tools.rs MCP 多视图

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T4b.1 | `load_file` 返回 views | 返回 `views` 数组 + 每视图列信息（sqlite 多视图） |
| T4b.2 | `load_file` CSV 回归 | 单视图返回结构兼容（`view_name` 保留） |
| T4b.3 | `list_files` 打印 views | 每文件输出 `views` 数组 |
| T4b.4 | `describe` 物化视图 | 对 `shop_users` 这类物化视图 describe 正常 |
| T4b.5 | schema 文案 | `load_file` 参数描述补 sqlite |

**🟢 绿 — 实现**：`load_file`/`list_files` 适配 `views` 字段；工具 schema 描述更新。

**📦 提交**：`feat(mcp): expose multi-view mounts in load_file/list_files`

### 4c：文档文案同步（README、AGENTS.md）

**🟢 绿 — 实现**：README/AGENTS.md 的支持格式列表补 sqlite（挂载）；注明导出不含 sqlite、`.db` 语义不变、大文件以内存可容纳为限。

**📦 提交**：`docs: document sqlite mount support`

> 注：MCP schema 文案归 4b（同文件避免冲突），4c 只动 README/AGENTS.md。

## Wave 并行策略

```
Wave 1（1 任务）：1a 基础层
Wave 2（1 任务）：2a sqlite.rs 读层          ← 依赖 1a
Wave 3（1 任务）：3a engine.rs 挂载集成      ← 依赖 2a
Wave 4（3 并行）：4a main.rs ∥ 4b tools.rs ∥ 4c 文档   ← 依赖 3a（4c 仅依赖设计定稿）
```

## 依赖关系总览

```
1a ──> 2a ──> 3a ──┬──> 4a (main.rs)
                    ├──> 4b (tools.rs)
                    └──> 4c (README/AGENTS.md，无代码依赖)
```

## 测试覆盖汇总

| Wave | 并行数 | 模块 | 步骤 | 新增用例 |
|---|---|---|---|---|
| 1 | 1 | errors/format | 1a | 2 |
| 2 | 1 | sqlite.rs | 2a | 8 |
| 3 | 1 | engine.rs | 3a | 10 |
| 4 | 3 | main.rs / tools.rs / docs | 4a–4c | 2+5 |
| — | — | 合计 | | **27** |

## 备注

- 本机构建产物在 `$CARGO_TARGET_DIR/debug/`（`/Users/laonger/.cargo/temp/debug/duckanything`），不在 `./target`；
- rusqlite bundled 首次编译会编 SQLite C 源码，Wave 1 构建时间会明显变长（一次性）；
- 每个 commit 后保持 `cargo test` 全绿；Wave 3 是风险集中点（T3.7 错误后连接状态、T3.9 rebuild），实现时优先验证；
- 已知限制（不做什么）已在设计文档 §8 记录，不重复建 TODO 文档。
