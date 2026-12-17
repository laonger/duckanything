# DuckAnything 工作计划：workspace 拆分 + gpui-kit GUI

依据：`docs/design/gui-design.md`（定稿）。日期：2026-12-16。

## 概述

将单 crate 仓库拆为 workspace（`crates/{core,mcp,cli}`），扩展 Engine 接口
（`unmount_file`、显式 `S3Config`），新建 GUI crate（bin `DuckAnything`，gpui-kit 1.0.0）
实现文件管理（含 S3 标签页添加）+ SQL 查询 + 分页。v1 不做：导出界面、多窗口、
Linux/Windows 验证、secret 加密存储、MCP 鉴权/多实例管理。

## 步骤 1：workspace 拆分（纯移动，不改逻辑）

### 1a：建 workspace + core crate

#### 🔴 红 — 测试
本步验证手段 = 移动后全量测试通过（无新测试）：
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | `cargo test -p duckanything-core` | 现 src/core 全部单测随模块迁移后原样通过 |
| 2 | `cargo build -p duckanything-core` | lib 编译通过 |

#### 🟢 绿 — 实现
1. 根 `Cargo.toml` → `[workspace]`（`members = ["crates/*"]`, `resolver = "2"`），
   共享元数据放 `[workspace.package]`。
2. `git mv src/core crates/core/src`；`core/mod.rs` 改名 `lib.rs`。
3. 包 `duckanything-core`；依赖按实际 `use` 裁剪：duckdb（bundled/json/parquet）、
   rusqlite（bundled）、thiserror、tracing、tracing-subscriber、serde、serde_json；
   dev-dep tempfile。
4. 内部 `crate::core::` → `crate::`。

#### 🧪 测试 → 🔍 类型检查
`cargo test -p duckanything-core && cargo build -p duckanything-core`

#### 📦 提交
`refactor(core): extract duckanything-core into workspace crate`

### 1b：mcp crate

#### 🔴 红 — 测试
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | `cargo test -p duckanything-mcp` | MCP handler/engine 边界测试随模块迁移通过 |

#### 🟢 绿 — 实现
1. `git mv src/mcp crates/mcp/src`；`mod.rs` → `lib.rs`。
2. 包 `duckanything-mcp`，依赖 `duckanything-core`（path）+ rust-mcp-sdk
   （default-features=false, features=["server","stdio","macros"] 原样）+
   rust-mcp-axum + axum + tokio + async-trait + serde_json + tracing；dev-dep tempfile。
3. 对 core 的引用 `crate::core::` → `duckanything_core::`。

#### 🧪 测试 → 🔍 类型检查
`cargo test -p duckanything-mcp`

#### 📦 提交
`refactor(mcp): extract duckanything-mcp into workspace crate`

### 1c：cli crate

#### 🔴 红 — 测试
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | `cargo build`（workspace） | 产出 `duckanything` 二进制（bin 名不变） |
| 2 | 手动冒烟 | `cargo run -p duckanything -- describe/query/export` 与拆分前一致 |

#### 🟢 绿 — 实现
1. `git mv src/main.rs src/cli.rs → crates/cli/src/`；包名 `duckanything`，
   `[[bin]] name = "duckanything"`。
2. `core::`/`mcp::` → `duckanything_core::`/`duckanything_mcp::`；依赖 core + mcp + clap。
3. 删除空 `src/`；README 构建说明同步（W4 末统一改文档，此处仅 Cargo 层）。

#### 🧪 测试 → 🔍 类型检查
`cargo test && cargo build && cargo run -p duckanything -- describe <fixture>`

#### 📦 提交
`refactor(cli): extract duckanything cli binary into workspace crate`

---

## 步骤 2：Engine 接口扩展（crates/core）

### 2a：`Engine::unmount_file(view_name)`

#### 🔴 红 — 测试
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | unmount_csv_view | 挂载 csv → unmount → `list_views` 为空，查询该视图报错 |
| 2 | unmount_sqlite_derived_views | 挂载 sqlite（多表）→ unmount → 全部 `<prefix>_<table>` 派生视图消失 |
| 3 | unmount_unknown_view_errors | 不存在的视图 → 明确错误（NotFound 类） |
| 4 | unmount_persists_across_rebuild | unmount 后触发 rebuild → 挂载不复活（状态记录已删） |
| 5 | unmount_then_remount | unmount 后重新 mount 同路径 → 正常可用 |

#### 🟢 绿 — 实现
挂载状态删除该视图记录（SQLite 含派生视图组）+ `DROP VIEW`（含派生）；
与 `rebuild()` 的状态持久化格式兼容。

#### 🧪 测试 → 🔍 类型检查
`cargo test -p duckanything-core unmount`

#### 📦 提交
`feat(core): add Engine::unmount_file for per-view unmount`

### 2b：显式 `S3Config`

#### 🔴 红 — 测试
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | new_with_s3_none_rejects_s3 | `new_with_s3(None)` 挂载 `s3://` → 「未配置 S3」错误，不触网 |
| 2 | explicit_config_used_over_env | 显式配置优先于环境变量（构造 + apply 断言，不触网） |
| 3 | env_fallback_regression | 不传显式配置时 `Engine::new` 行为与现在一致（回归） |
| 4 | list_remote_files_explicit_https_e2e | 显式配置 + `https://` 远程挂载（`#[ignore]` 网络门控） |

#### 🟢 绿 — 实现
`S3Config` 增加显式构造（pub 字段或 `new(...)`）；`Engine::new_with_s3(Option<S3Config>)`；
`ensure_remote_ready` 改用 Engine 内已存配置，不再每次读 env。

#### 🧪 测试 → 🔍 类型检查
`cargo test -p duckanything-core s3`

#### 📦 提交
`feat(core): allow explicit S3Config injection (Engine::new_with_s3)`

---

## 步骤 3：GUI 骨架（crates/gui）

### 3a：最小可启动窗口

#### 🔴 红 — 测试
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | `cargo build -p duckanything-gui` | bin `DuckAnything` 编译产出（大小写冲突则回退 `duckanything-gui`） |
| 2 | 手动冒烟 | `cargo run -p duckanything-gui` 启动空窗口不崩溃 |

#### 🟢 绿 — 实现
1. 包 `duckanything-gui`，`[[bin]] name = "DuckAnything"`；依赖 gpui-kit 1.0.0 +
   duckanything-core。
2. `main.rs`：`gpui_kit::application()` + `open_window` + `Root`，标题 "DuckAnything"。
3. 三区占位：Sidebar（空列表 + 禁用「添加」）/ SQL Editor 占位 / 结果区占位 /
   StatusBar 占位，`Resizable` 分割。
4. App Entity：`Arc<Engine>`（`Engine::new()`）+ 挂载列表 + 结果状态；
   Engine 调用全部经 `cx.background_executor().spawn()`。

#### 🧪 测试 → 🔍 类型检查
`cargo test && cargo build`

#### 📦 提交
`feat(gui): scaffold DuckAnything window with three-pane layout`

---

## 步骤 4：GUI 功能

### 4a：文件面板（Sidebar） ✅ 已完成

#### 🔴 红 — 测试
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | dialog_field_validation | 路径非空校验；`s3://`/`https://` 远程路径识别；`s3://` 自动切 S3 标签（纯函数） |
| 2 | add_edit_remove_flow | tempfile + core：mount → 编辑（unmount+mount 新别名）→ unmount 状态正确 |
| 3 | s3_form_to_config | S3 标签表单字段 ↔ `Option<S3Config>` 互转（空 endpoint → None；region 可空） |
| 4 | s3_add_reuses_or_rebuilds | 连接配置与当前一致 → 仅 mount；首次/有变 → 写盘 + `new_with_s3` 重建 + 重放恢复 + mount（core 层） |
| 5 | insert_template_sql | 点击条目生成 `SELECT * FROM <view> LIMIT 100` |
| 6 | sidebar_collapse_toggle | 折叠/展开切换；折叠后仅留展开按钮，状态可持久化 |
| 7 | mounts_persist_round_trip | 添加/编辑/移除后 `[[mounts]]`（path+alias，保序）即时写盘 round-trip |
| 8 | startup_restore_replays_mounts | 启动按 data_sources.toml 顺序逐个 mount 恢复；失败项保留记录并标灰 |

#### 🟢 绿 — 实现
启动后台 `list_views()` 填充列表；「添加数据源」Dialog（**文件 / S3 两标签页**）：
「文件」= 路径 + 可选别名 + 文件选择器；「S3」= 对象路径 + 别名 + 连接配置区
（endpoint/access key/secret key/region/use_ssl/url_style，已配置时预填）。
文件标签输入 `s3://` → 自动切 S3 标签预填（走添加流程，不报错）。
S3 保存：连接配置与当前一致 → 直接 mount；首次/有变 → 写 data_sources.toml +
`new_with_s3` 重建（重放恢复）→ mount。每项编辑/移除；点击插入模板 SQL；
失败 Notification；侧边栏可折叠（折叠状态存 data_sources.toml）。
挂载列表持久化（§4.5）：`[[mounts]]` 段随添加/编辑/移除即时写盘；
启动时 `new_with_s3` + 按序重放恢复，失败项保留标灰。

#### 🧪 测试 → 🔍 类型检查
`cargo test -p duckanything-gui`

#### 📦 提交
`feat(gui): data source panel with tabbed file/s3 add dialog`

### 4b：查询面板 + 分页 ✅ 已完成

#### 🔴 红 — 测试
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | paginate_rewrites_limit_offset | `LIMIT/OFFSET` 改写：简单查询、子查询、末尾分号、尾注释 |
| 2 | count_query_wraps_sql | `SELECT count(*) FROM (<sql>)` 包装正确 |
| 3 | pagination_state_machine | 首页禁用上一页、末页禁用下一页、翻页重置 |
| 4 | end_to_end_paged_query | tempfile csv 挂载 → 分页查询各页行数正确（core 层） |

#### 🟢 绿 — 实现
Editor 多行 SQL + Run（**⌘⏎** 快捷键，执行中禁用防重复）；DataTable 动态列；每页 100 行，
翻页改写 SQL 重查；总行数后台 `count(*)`；StatusBar `N 行 · X ms · 第 p/P 页`。

#### 🧪 测试 → 🔍 类型检查
`cargo test -p duckanything-gui`

#### 📦 提交
`feat(gui): sql editor with paginated result table`

### 4c：MinIO 文件浏览器面板 ✅ 已完成

#### 🔴 红 — 测试
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | browser_double_click_inserts_path | 双击文件 → SQL 编辑器光标处插入 `'s3://bucket/key'` |
| 2 | browser_prefix_nav | 前缀输入/目录点击/刷新 → `list_remote_files(prefix, limit)` |
| 3 | browser_hidden_without_s3 | 未配置 S3 时面板隐藏；配置后自动显示 |

#### 🟢 绿 — 实现
SQL 编辑器左侧可折叠面板（~200px）：前缀输入 + 刷新按钮；目录（`/` 结尾）
点击进入、返回上级；文件列表双击插入路径。列表数据走后台线程
`engine.list_remote_files(...)`，错误显示 Notification。

#### 🧪 测试 → 🔍 类型检查
`cargo test -p duckanything-gui`

#### 📦 提交
`feat(gui): minio file browser panel with path insertion`

### 4d：MCP 服务设置面板 ✅ 已完成

#### 🔴 红 — 测试
| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | stdio_snippet_json | 注册片段纯函数生成合法 JSON（command/args 正确） |
| 2 | serve_env_assembly | 子进程 env 组装：`S3Config` → `DUCKANYTHING_S3_*` + `DUCKANYTHING_LOG` |
| 3 | port_host_validation | port 1–65535、host 非空校验（纯函数） |

#### 🟢 绿 — 实现
「MCP 服务」Dialog：HTTP 区（host/port + 启动/停止 + 状态点 + 端点复制）；
stdio 区（注册 JSON 片段 + 复制）；日志级别 Select。启动 = 子进程
`current_exe() serve --http --host --port`，轮询 `/health`（~5s 超时）确认就绪；
GUI 退出自动 kill；host/port/日志级别存 data_sources.toml。启动失败 Notification
显示子进程 stderr 尾部。

#### 🧪 测试 → 🔍 类型检查
`cargo test -p duckanything-gui`

#### 📦 提交
`feat(gui): mcp server settings dialog with serve child process`

### 4e：文档与收尾 ✅ 已完成

| # | 测试用例 | 简明描述 |
|---|---------|---------|
| 1 | `cargo test`（workspace） | 全绿 |
| 2 | `cargo build` | `duckanything` + `DuckAnything` 两二进制产出 |
| 3 | GUI 手动冒烟 | 添加 csv → 查询 → 翻页 → 编辑 → 移除 → 重启恢复挂载 |

README：workspace 结构说明 + GUI 章节；设计文档已定稿，如实现与文档有偏差则同步修订。

#### 📦 提交
`docs: update readme and design doc for workspace + gui`

---

## Wave 并行策略

全部串行（每步依赖前步产物）：

```
Wave 1: 1a → 1b → 1c        （crate 拆分，1a 是 1b/1c 的依赖）
Wave 2: 2a → 2b             （core API，依赖 Wave 1）
Wave 3: 3a                  （GUI 骨架，依赖 core）
Wave 4: 4a → 4b → 4c → 4d   （GUI 功能，依赖骨架；4a/4b 理论可并行，
                              但同改 app_state.rs，串行更稳）
                              （4e = 文档收尾，无新测试）
```

## 依赖关系总览

```
1a(core) ─→ 1b(mcp) ─→ 1c(cli) ─→ 2a(unmount) ─→ 2b(s3) ─→ 3a(gui骨架) ─→ 4a ─→ 4b ─→ 4c ─→ 4d ─→ 4e
```

## 测试覆盖汇总

| Wave | 并行数 | 模块/包 | 步骤 | 新增测试用例 |
|------|--------|---------|------|--------------|
| 1 | 1（串行） | core/mcp/cli | 1a-1c | 0（回归 163 个既有测试） |
| 2 | 1（串行） | core | 2a, 2b | 5 + 4 |
| 3 | 1 | gui | 3a | 0（编译 + 手动冒烟） |
| 4 | 1（串行） | gui | 4a-4d | 8 + 4 + 3 + 3 |

## 备注

- 构建产物在 `$CARGO_TARGET_DIR/debug/`（本机 quirk），不在 `./target`。
- `DuckAnything` 与 `duckanything` 二进制仅大小写不同，macOS 大小写不敏感 FS
  可能冲突 → GUI bin 回退 `duckanything-gui`（设计文档已备案）。
- rust-mcp-sdk / rust-mcp-axum 的 features 拆分时原样照抄，不增不减。
- gpui-kit 仅 macOS 成熟；Linux/Windows 不在 v1 验证范围。
- S3 secret key 明文存 GUI 配置文件，v1 接受，README 标注。
