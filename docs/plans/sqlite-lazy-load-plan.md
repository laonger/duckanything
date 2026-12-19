# 工作计划：SQLite 懒加载（sqlite_scanner 扩展 + 数据源配置开关）

依据 `docs/design/sqlite-lazy-load.md`。共 9 个步骤、9 个 commit、2 个 Wave：Wave 1 为 core（串行），Wave 2 为 GUI 与收尾（依赖 Wave 1，串行）。

## 概述

- core 新增 `MountOptions`、扩展加载/不可用状态、懒加载挂载与类型对齐、回退物化、rebuild 重放、`is_local_sqlite_path`。
- GUI 在数据源弹窗文件标签页加"懒加载"复选框 + 说明，持久化到 `data_sources.toml`，编辑失败回滚。
- 现有 `mount_file`/`mount_s3_file` 默认开启懒加载，CLI/MCP 行为不变（扩展不可用时自动回退）。
- 注意：构建产物在 `$CARGO_TARGET_DIR`，不在 `./target`。

## Wave 1：core（串行）

### 步骤 1：挂载选项与判定函数

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T1.1 | `MountOptions::default` | `sqlite_lazy_load == true` |
| T1.2 | `is_local_sqlite_path` 扩展名 | `.sqlite`/`.sqlite3` 本地路径 → true |
| T1.3 | `is_local_sqlite_path` 嗅探 | `.db` 文件头为 SQLite → true；为 DuckDB → false |
| T1.4 | `is_local_sqlite_path` 其它 | `.csv`、远端 `s3://`、缺失文件、无扩展名 → false |

**🟢 绿 — 实现**
- `crates/core/src/engine.rs`：新增 `MountOptions { pub sqlite_lazy_load: bool }` + `Default`；`MountInfo` 加 `lazy_fallback: bool`；`MountedFile` 加 `lazy_load: bool`（先填 `false`，步骤 4 接入）。
- `Engine::is_local_sqlite_path(path: &Path) -> bool`：本地路径 + 扩展名/文件头判定（复用 `sniff_database_format` 与 `is_remote_path`）。
- 新增 `mount_file_with_options` / `mount_s3_file_with_options`，现有 `mount_file`/`mount_s3_file` 委托 `MountOptions::default()`。

**🧪 测试 → 🔍 类型检查**：`cargo test -p duckanything-core`，`cargo build 2>&1 | grep -i warn`

**♻️ 重构**：无

**📦 提交**：`feat(core): add MountOptions and is_local_sqlite_path`

### 步骤 2：sqlite_scanner 扩展加载与不可用状态

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T2.1 | 锁定模式不可用 | `allow_dir` 锁定 → 确保扩展返回 false，`sqlite_scanner_unavailable` 置位 |
| T2.2 | 不可用不重试 | 标记不可用后再次调用确保扩展立即返回 false（无 INSTALL 尝试） |
| T2.3 | 扩展可用时加载 | 若本机已缓存扩展则 `LOAD` 成功；不可用则跳过该断言（测试打印跳过原因） |

**🟢 绿 — 实现**
- `EngineInner` 新增 `sqlite_scanner_loaded: bool`、`sqlite_scanner_unavailable: bool`（初始化 `false`）。
- `ensure_sqlite_scanner(&mut EngineInner) -> bool`：已加载 → true；已标记不可用 → false；尝试 `LOAD sqlite_scanner`，失败则 `INSTALL sqlite_scanner` + `LOAD`；成功置 loaded，失败置 unavailable。
- 日志：`tracing::warn!` 记录回退原因。

**🧪 测试**：`cargo test -p duckanything-core sqlite_scanner`

**♻️ 重构**：与 `ensure_httpfs` 的加载模式对齐，不强行合并。

**📦 提交**：`feat(core): load sqlite_scanner extension with unavailable caching`

### 步骤 3：懒加载挂载、类型对齐与回退

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T3.1 | 懒加载挂载 | 扩展可用时挂载 SQLite → 视图可查、数据正确、`lazy_fallback == false`、`MountedFile.lazy_load == true` |
| T3.2 | 视图名一致 | 同一文件懒加载与物化两条路径的 `views` 列表完全相同（含 sanitize/冲突后缀） |
| T3.3 | 类型一致性 | 无类型列、混合类型列、全 NULL 列：懒加载与物化的 `describe` 列类型一致，查询值一致 |
| T3.4 | 回退物化 | 锁定模式（扩展不可用）挂载 → 成功、`lazy_fallback == true`、查询可用、视图名与懒加载一致 |
| T3.5 | 关闭开关 | `sqlite_lazy_load = false` → 走物化，`lazy_fallback == false` |
| T3.6 | 只读保证 | 懒加载挂载并查询后源文件内容与 mtime 不变 |
| T3.7 | 非 SQLite 忽略选项 | CSV 挂载传 `sqlite_lazy_load = true/false` 结果相同 |

**🟢 绿 — 实现**
- `crates/core/src/sqlite.rs`：新增 `sample_column_types(path, table, limit=100)`（只读 `SELECT * LIMIT 100`，复用 `infer_column_types`）；表枚举已有。
- `crates/core/src/engine.rs`：`mount_sqlite_lazy(path, view_name)`：
  1. `ensure_sqlite_scanner`，失败 → 回退 `materialize_sqlite`，`lazy_fallback = true`；
  2. 枚举用户表，清洗/冲突命名（复用现有逻辑，保证两路径一致）；
  3. 每表 `CREATE VIEW "v" AS SELECT * FROM sqlite_scan('path', 'table')`（`sql_string_literal` + 标识符转义）；
  4. `DESCRIBE` 与采样推断对比，`BLOB` vs 期望 `VARCHAR` 的列重建视图包 `CAST("col" AS VARCHAR)`；
  5. 记录 `MountedFile.lazy_load = true`。
- `mount_file_impl` 接受 `MountOptions`，SQLite 分支按 `sqlite_lazy_load` 分派。

**🧪 测试**：`cargo test -p duckanything-core sqlite`

**♻️ 重构**：抽取视图命名/冲突处理为共享辅助函数，两路径共用。

**📦 提交**：`feat(core): lazy SQLite mount via sqlite_scan with materialize fallback`

### 步骤 4：rebuild 重放

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T4.1 | 懒加载 rebuild | 懒加载挂载后 `rebuild` → 视图仍可查、数据正确 |
| T4.2 | 物化 rebuild 回归 | 物化挂载 `rebuild` 仍走物化（现有测试保持通过） |
| T4.3 | unavailable 时 rebuild | 扩展不可用挂载（已回退）后 `rebuild` 不重试 INSTALL，直接物化成功 |
| T4.4 | 新连接重置 | `rebuild` 后 `sqlite_scanner_loaded` 重置并重新确保扩展 |

**🟢 绿 — 实现**
- `rebuild`（`engine.rs:1185` 附近）遍历 `mounted`：SQLite 且 `lazy_load` → 重新确保扩展（unavailable 则物化）+ 重建视图；否则重新物化。
- 新连接重置 `sqlite_scanner_loaded`，保留 `sqlite_scanner_unavailable`。

**🧪 测试**：`cargo test -p duckanything-core rebuild`

**♻️ 重构**：无

**📦 提交**：`feat(core): replay lazy SQLite mounts on rebuild`

### 步骤 5：core 回归与 CLI/MCP 验证

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T5.1 | 现有 core 测试全绿 | 含 `mount_sqlite_*`、`sniff_database_format` 等 |
| T5.2 | CLI `describe`/`query` SQLite | 默认选项下可挂载查询（扩展不可用自动回退） |
| T5.3 | MCP `load_file` 返回视图列表 | SQLite 挂载返回全部视图（回归） |

**🟢 绿 — 实现**：仅修复因签名/字段变更导致的编译或断言问题。

**🧪 测试**：`cargo test --workspace`

**♻️ 重构**：无

**📦 提交**：`test(core): cover lazy SQLite mount regressions`（如无改动可合并到步骤 4）

## Wave 2：GUI 与收尾（依赖 Wave 1，串行）

### 步骤 6：持久化字段

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T6.1 | 缺省开启 | 旧配置无 `lazy_load` 字段 → 反序列化为 `true` |
| T6.2 | 默认不写盘 | `lazy_load = true` 序列化结果不含该字段 |
| T6.3 | false 显式写 | `lazy_load = false` 序列化结果含 `lazy_load = false` |
| T6.4 | 往返 | 序列化再反序列化相等 |

**🟢 绿 — 实现**
- `crates/gui/src/ds.rs`：`MountRecord` 新增 `#[serde(default = "default_true", skip_serializing_if = "is_true")] pub lazy_load: bool`；提供 `default_true`/`is_true`；`normalize`/构造处补默认值。

**🧪 测试**：`cargo test -p duckanything-gui ds`

**♻️ 重构**：无

**📦 提交**：`feat(gui): persist per-mount lazy_load flag`

### 步骤 7：sources 透传与编辑回滚

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T7.1 | `add_mount` 传选项 | 传 `lazy_load = false` → 引擎走物化；记录写入 `false` |
| T7.2 | `edit_mount` 切换 | 切换开关后卸载旧挂载、按新选项重挂、配置更新 |
| T7.3 | 编辑失败回滚 | 新路径挂载失败 → 旧挂载恢复、旧配置保留、返回错误 |
| T7.4 | 回滚也失败 | 旧路径也不可用 → 返回错误、配置不变 |
| T7.5 | 启动恢复 | `restore_mounts` 按记录的 `lazy_load` 传选项 |

**🟢 绿 — 实现**
- `crates/gui/src/sources.rs`：`add_mount`/`edit_mount`/`restore_mounts` 接收 `lazy_load: bool`，调用 `mount_file_with_options`/`mount_s3_file_with_options`；`edit_mount` 失败时用旧 `MountRecord` 重新挂载。
- `RestoreOutcome` 若需携带回退标记则扩展（启动恢复只记日志，不提示）。

**🧪 测试**：`cargo test -p duckanything-gui sources`

**♻️ 重构**：挂载调用收敛到一个辅助函数。

**📦 提交**：`feat(gui): pass lazy_load to engine and roll back failed edits`

### 步骤 8：数据源弹窗复选框与文案

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T8.1 | 显示判定 | SQLite 路径显示、CSV 路径隐藏（纯函数测试） |
| T8.2 | 默认值 | 新添加 `lazy_load == true`；编辑预填记录值 |
| T8.3 | 提交 | 添加/编辑提交时把复选框值传给 `add_mount`/`edit_mount` |
| T8.4 | 回退提示 | `MountInfo.lazy_fallback == true` 时显示提示文案（纯函数/状态测试） |
| T8.5 | i18n | 中英文 key 都存在、占位符一致 |

**🟢 绿 — 实现**
- `crates/gui/src/main.rs`：`AddDialog` 加 `lazy_load: bool`；`render_file_tab` 在 `Engine::is_local_sqlite_path` 为真时渲染复选框 + 一行说明；提交/编辑预填；挂载结果 `lazy_fallback` 时提示。
- `crates/gui/locales/en.yml`、`zh-CN.yml`：新增复选框标签、说明、回退提示 key。

**🧪 测试**：`cargo test -p duckanything-gui`

**♻️ 重构**：无

**📦 提交**：`feat(gui): add lazy-load checkbox to data source dialog`

### 步骤 9：收尾验证与文档

**🔴 红 — 测试**

| # | 测试用例 | 简明描述 |
|---|---|---|
| T9.1 | 全量测试 | `cargo test --workspace` 全绿 |
| T9.2 | 质量门禁 | `cargo clippy --workspace --all-targets` 无新警告；`cargo fmt --check` 通过 |

**🟢 绿 — 实现**
- 更新 `docs/design/sqlite-support.md` 中被推翻的"不使用 sqlite_scanner"结论（指向新设计文档）。
- 确认临时探针 `crates/core/tests/sqlite_scanner_probe.rs` 的去留（需用户确认）。
- 可选：更新 `AGENTS.md` 过时的 SQLite 物化描述。

**🧪 测试**：`cargo test --workspace && cargo clippy --workspace --all-targets && cargo fmt --check`

**♻️ 重构**：无

**📦 提交**：`docs: update SQLite design notes for lazy loading`
