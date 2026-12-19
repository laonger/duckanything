# SQLite 懒加载（sqlite_scanner 扩展 + 数据源配置窗口开关）

## 1. 目标

把 SQLite 挂载从"挂载时全量物化进内存"改为"查询时按需读取"，并在**数据源配置窗口**（添加/编辑数据源弹窗的文件标签页）提供一个"懒加载"复选框（附简短说明），按数据源保存，由用户决定每个 SQLite 数据源是否启用。离线或扩展不可用时自动回退到现有物化路径，行为不变。

一句话：开启懒加载后，挂载 SQLite 文件不再把整库读进内存，查询时才从文件读数据。

## 2. 技术选型

**采用 DuckDB 的 `sqlite_scanner` 扩展，运行时安装/加载。**

已实证（bundled duckdb-rs 1.20001）：`INSTALL sqlite_scanner` → `LOAD sqlite_scanner` → `sqlite_scan` 查询均成功。扩展缓存在 `~/.duckdb/extensions/`，首次安装需联网，之后离线可用。

- 保留 `rusqlite` 只读读取层，但仅用于**枚举用户表**（轻量操作，不读数据）与名称清洗；回退路径仍用它做全量物化。
- 原 `sqlite-support.md` 中"不使用 sqlite_scanner"的结论被本次实证推翻：crate 没有编译期 feature，但运行时在线安装可行。
- 已知约束：`DUCKANYTHING_ALLOW_DIR` 锁定模式会设置 `enable_external_access = false`，扩展无法加载 → 该模式下懒加载不可用，自动回退物化。
- 只读保证：`sqlite_scan` 以只读方式打开源文件；实现时需用测试验证挂载/查询后源文件内容与 mtime 不变。

## 3. 模块划分

| 模块 | 职责 |
|---|---|
| `crates/core/src/engine.rs` | 挂载 API 增加懒加载选项（默认开启）、扩展确保加载、回退、rebuild 重放；`MountOptions`、`MountInfo.lazy_fallback`、`MountedFile.lazy_load` |
| `crates/core/src/sqlite.rs` | 保留表枚举与读行（回退路径）；采样推断（复用 `infer_column_types`）；懒加载视图创建所需的表函数名 |
| `crates/gui/src/ds.rs` | `MountRecord` 新增 `lazy_load` 字段（缺省 `true`，兼容旧配置） |
| `crates/gui/src/sources.rs` | `add_mount` / `edit_mount` / 启动恢复透传懒加载选项到引擎；编辑失败回滚 |
| `crates/gui/src/main.rs` | `AddDialog` 新增懒加载状态；文件标签页条件渲染复选框 + 说明；提交/编辑预填 |
| `crates/gui/locales/{en,zh-CN}.yml` | 复选框标签与说明文案 |

不改：`security.rs` 的 `Config`（不做全局开关）、Agent 设置弹窗、`duckanything.toml`、CLI/MCP 参数入口。

## 4. 详细设计

### 4.1 引擎挂载选项与接口

- 新增 `MountOptions { pub sqlite_lazy_load: bool }`，`Default` 为 `true`。
- 新增 `Engine::mount_file_with_options(path, alias, options)` 与 `Engine::mount_s3_file_with_options(path, alias, connection_id, options)`；现有 `mount_file` / `mount_s3_file` 等价于传 `MountOptions::default()`（默认开启），CLI/MCP 无需改动。
- 选项仅对**本地 SQLite 文件**生效，其它格式忽略。
- `MountInfo` 新增 `lazy_fallback: bool`（true = 请求懒加载但回退物化）；`MountedFile` 新增 `lazy_load: bool`，供 `rebuild` 重放时使用。
- `Engine` 暴露 `pub fn is_local_sqlite_path(path: &Path) -> bool`（复用 `sniff_database_format` 逻辑）：本地路径且扩展名 `.sqlite`/`.sqlite3`，或 `.db`/`.duckdb` 且文件头为 `SQLite format 3\0`。GUI 复选框显示判定直接调用它，避免重复实现嗅探。

### 4.2 懒加载路径

1. 确保 `sqlite_scanner` 扩展已加载（`LOAD`，失败则 `INSTALL` + `LOAD`）。
2. 用 rusqlite 只读枚举用户表（轻量，不读数据）。
3. 每表建一个 DuckDB 视图：`CREATE VIEW "name" AS SELECT * FROM sqlite_scan('path', 'table')`（路径用 `sql_string_literal`，表名用标识符转义），查询时按需读文件。
4. 类型对齐（见 4.5）：建视图后 `DESCRIBE`，与采样推断对比，差异列重建视图加 `CAST`。

视图命名、名称清洗、冲突后缀规则不变，两种路径产出的视图名完全一致。

### 4.3 扩展加载与状态

`EngineInner` 新增 `sqlite_scanner_loaded` 状态（与 `httpfs_loaded` 同模式）：

- 懒加载挂载前：先尝试 `LOAD`；失败则 `INSTALL` + `LOAD`；再失败视为不可用。
- 记住不可用：`EngineInner` 新增 `sqlite_scanner_unavailable` 标记；一旦确认不可用，本次会话后续懒加载挂载直接回退物化，不再重复尝试 `INSTALL`（避免离线时每次等待网络失败）。
- `rebuild` 重放：新连接重置 `sqlite_scanner_loaded`；若存在懒加载挂载或此前已加载过，则重新加载扩展。若 `sqlite_scanner_unavailable` 为真，rebuild 不重试 `INSTALL`，直接按回退路径物化。

### 4.4 回退策略

- 扩展不可用（离线且未缓存、`ALLOW_DIR` 锁定、安装被限制等）时：该次挂载**自动回退物化**，挂载成功、查询可用，与现状一致；记录日志。
- 挂载结果通过 `MountInfo.lazy_fallback = true` 标记回退。GUI 在**用户主动添加/编辑**挂载成功时提示"懒加载不可用，已使用物化模式"；启动恢复与 rebuild 时的回退只记日志，不弹提示。CLI/MCP 仅记录日志。
- 回退不改变视图名（与懒加载路径一致）。

### 4.5 类型映射

实测结论：`sqlite_scan` 对 `INTEGER/REAL/TEXT/BLOB` 的映射与现有物化一致（BIGINT/DOUBLE/VARCHAR/BLOB）；差异在**无声明类型、混合类型、全 NULL 的列**——`sqlite_scan` 推断为 `BLOB`，现有物化推断为 `VARCHAR`。

处理方式（方案 B）：

- 挂载时用 rusqlite 只读采样（首 100 行 `SELECT * LIMIT 100`），复用现有 `infer_column_types`（`crates/core/src/sqlite.rs:112`）得到期望类型；采样全 NULL 或混合类型 → `VARCHAR`（与现有映射一致）。
- 建视图后 `DESCRIBE` 取实际列类型，与采样推断对比；对"实际为 `BLOB` 而期望为 `VARCHAR`"的列，重建视图包 `CAST(col AS VARCHAR)`。
- 两路径 `describe` 与查询结果一致；采样有极小概率漏掉后段混合值。

### 4.6 rebuild 重放

- 懒加载挂载：重新确保扩展 + 重建视图（unavailable 时按回退物化）。
- 物化挂载：重新物化（现状）。

### 4.7 数据源配置窗口

在"添加/编辑数据源"弹窗的**文件标签页**（`render_file_tab`）新增：

- 一个"懒加载"复选框 + 下方一行简短说明（i18n 中英文）。
- **仅当路径判定为本地 SQLite 文件时显示，非 SQLite 隐藏**。判定调用 `Engine::is_local_sqlite_path`（见 4.1）：扩展名 `.sqlite`/`.sqlite3` → SQLite；`.db`/`.duckdb` → 读前 16 字节文件头（`SQLite format 3\0` → SQLite，`DUCK` → DuckDB）；其它扩展名或远端路径 → 非 SQLite；文件不存在/不可读的 `.db` 视为未知（隐藏）。路径输入已有 Change 订阅触发重渲染，可随输入动态显示/隐藏。
- 新添加时默认勾选；编辑已有数据源时按记录值预填。
- 提交：添加/编辑都把选项传给引擎与存储；编辑时卸载旧挂载并按新选项重新挂载，立即生效。
- **编辑失败时回滚**：卸载旧挂载 → 按新选项挂载；新挂载失败则用旧记录（路径/别名/选项）重新挂载并保留旧配置。若回滚也失败，返回错误、配置不变（旧挂载缺失，界面显示错误）。
- S3 标签页不显示（远端 SQLite 本来不支持）。

### 4.8 持久化

`data_sources.toml` 的 `[[mounts]]` 记录新增 `lazy_load` 字段，写法：

```rust
#[serde(default = "default_true", skip_serializing_if = "is_true")]
pub lazy_load: bool,
```

默认 `true` 不写盘，`false` 显式写出；旧配置无该字段按开启处理。启动恢复挂载时读取并传给引擎。

## 5. 依赖关系

数据源弹窗（文件标签页）→ `AddDialog.lazy_load`（显示判定用 `Engine::is_local_sqlite_path`）→ `add_mount`/`edit_mount` → `MountRecord.lazy_load`（`data_sources.toml`）+ `MountOptions` → `sqlite_scanner` 扩展 / rusqlite 回退。

## 6. 核心数据流

**添加（懒加载勾选）**：填路径 → 显示复选框 → 提交 → 引擎确保扩展（LOAD/INSTALL）→ 枚举表 → 建视图 → 类型对齐 → 写 `data_sources.toml`（含 `lazy_load = true`）。

**添加（回退）**：确保扩展失败 → 走物化路径 → `MountInfo.lazy_fallback = true` → 写配置 → 视图名一致。

**编辑**：预填记录值 → 保存 → 卸载旧挂载 → 按新选项重新挂载 → 写配置；新挂载失败则恢复旧挂载与旧配置。

**查询**：DuckDB 通过视图调用 `sqlite_scan` 按需读文件。

**启动恢复 / rebuild**：按记录的 `lazy_load` 重放挂载。

## 7. 不做什么

- 不做自定义表函数（纯离线流式读行）方案。
- 不做按表延迟物化（首次查询某表才物化）。
- 不做全局懒加载开关（不写 `duckanything.toml`，不放 Agent 设置弹窗）。
- 不随二进制分发扩展文件，不做离线扩展打包。
- 不改 SQLite 视图命名/清洗规则。
- 不改 CLI/MCP 的参数入口（默认开启）。
- 不改导出通道。

## 8. 验收标准

- 数据源弹窗文件标签页：SQLite 路径显示"懒加载"复选框 + 说明（中英文），非 SQLite 路径不显示；新添加默认勾选，编辑时预填。
- 懒加载开启：挂载大 SQLite 文件后内存不随文件大小增长；查询结果与物化一致。
- 编辑切换开关：保存后立即生效；重启后保持；新挂载失败时旧挂载与旧配置恢复。
- 离线且无扩展缓存：自动回退物化，挂载与查询成功，界面提示“懒加载不可用，已使用物化模式”。
- 开关关闭：走物化路径。
- rebuild 后懒加载挂载仍可查询。
- 现有测试全绿；新增测试见 §9。

## 9. 测试清单

- 类型映射一致性：无类型列、混合类型列、全 NULL 列的 `describe` 与查询结果在懒加载与物化两条路径一致。
- 回退：扩展不可用（`ALLOW_DIR` 锁定或标记不可用）时挂载成功、`lazy_fallback = true`、查询可用；后续挂载不重复尝试安装。
- rebuild：懒加载挂载 rebuild 后可查询；unavailable 时 rebuild 走物化。
- `is_local_sqlite_path`：`.sqlite`/`.sqlite3`、`.db` 嗅探 SQLite/DuckDB、其它扩展名、远端路径、缺失文件。
- GUI：复选框显示/隐藏逻辑（纯函数）、`lazy_load` 持久化读写（默认 true 不写盘、false 写出）、编辑失败回滚。
- 只读保证：懒加载挂载并查询后源文件内容与 mtime 不变。
