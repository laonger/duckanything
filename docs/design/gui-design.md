# DuckAnything GUI 设计文档

状态：定稿（所有待定问题已决策，见 §5）
日期：2026-12-16

## 1. 目标

为 DuckAnything 提供桌面 GUI：管理已挂载文件（添加/编辑/移除）、输入 SQL 查询并查看结果。
技术栈：Rust + gpui-kit 1.0.0（longbridge 出品，整合 GPUI + GPUI Component + 默认资源）。

非目标（v1）：
- 导出界面（export_data）——可后续迭代
- MCP 鉴权/token 配置、多实例管理（v1 的「MCP 服务」面板见 §4.4，仅限本机拉起子进程）
- 多窗口 / Dock 布局
- 已定（v1 范围内）：S3/MinIO 远程配置编辑界面——**并入「添加数据源」对话框的
  S3 标签页**（endpoint/access key/secret key/region/use_ssl/url_style），存
  `~/.config/duckanything/data_sources.toml`，连接配置变更后
  `Engine::new_with_s3` 重建并恢复挂载（见 §4.0 / §4.3）

## 2. 现状与约束

- `duckanything` 现为纯二进制 crate（`src/main.rs` + `src/core` + `src/mcp`），无 lib target。
  GUI 复用 `Engine` 的前提是 workspace 拆分（§3）：core 拆为 lib crate `duckanything-core`，
  模块均已 pub，拆分是纯移动不改逻辑。
- `Engine` 是同步的（`Arc<Mutex<Inner>>`，查询走 worker 线程 + 超时 + rebuild）。
  GPUI 主线程不能被阻塞 → 所有 Engine 调用必须经 `cx.background_executor().spawn()`（线程池）执行，
  结果回投 UI。
- Engine 的挂载记录仅存内存（`engine.rs` 的 `mounted: Vec<MountedFile>`，
  `rebuild()` 只在同进程内重放）——**没有跨进程持久化**。GUI 必须自己保存
  挂载列表并在启动时恢复（见 §4.5）。
- gpui-kit 组件覆盖：`Editor`（多行编辑、语法高亮）、`DataTable`（虚拟滚动表格）、
  `Sidebar`、`Resizable`、`Dialog`、`Input`、`Select`、`Notification`、`StatusBar`。
- 平台：GPUI 对 macOS 支持最成熟（本机为 macOS，无风险）；Linux/Windows 实验性，不在 v1 验证范围。

## 3. 架构

仓库改为 Cargo workspace，`src/` 按功能拆分为独立 crates（`crates/` 目录）：

```
Cargo.toml                 ← [workspace] members = ["crates/*"]
crates/core/               ← lib "duckanything-core"：engine, error, format,
                             security, export, sqlite, s3, logging（现 src/core/*）
crates/mcp/                ← lib "duckanything-mcp"：server, tools, http_compat
                             （现 src/mcp/*，依赖 core）
crates/cli/                ← bin "duckanything"：main.rs, cli.rs（依赖 core + mcp）
crates/gui/                ← bin "duckanything-gui"：新 GUI（依赖 core）
```

- CLI 二进制名保持 `duckanything`，命令行用法零影响；GUI 二进制名 `duckanything-gui`
  （应用显示名/窗口标题仍为 DuckAnything）。注意 macOS 文件系统大小写不敏感，
  `DuckAnything` 与 `duckanything` 在同一 target 目录是同一个文件，两个二进制会互相
  覆盖（实测硬链接同 inode）——因此直接采用设计预留的回退名 `duckanything-gui`。
- 依赖方向：`cli → mcp → core`，`gui → core`；MCP/CLI 与 GUI 互不依赖。
- 拆分是纯移动 + Cargo.toml 改写，不改任何逻辑代码。

### 线程模型

- `Engine` 用 `Arc<Engine>` 放入 App 状态；所有调用（mount/query/list_views/list_remote_files）
  包在 `cx.background_executor().spawn(async move { ... })` 中。
- Engine 内部已有超时与 worker 隔离，UI 侧无需再加超时；查询挂死时 Engine 自动 rebuild，
  UI 只需展示错误。
- 结果回传：GPUI 的 Entity 更新在主线程，spawn 回调里直接 `entity.update(cx, ...)`。

## 4. 界面

### 4.0 线框图（ASCII）

**主窗口**（单窗口三区：Sidebar + 主区上下分割）：

```
┌──────────────────────────────────────────────────────────────────────────────┐
│ DuckAnything                                                          ─ □ ✕ │
├────────────┬────────────┬────────────────────────────────────────────────────┤
│ 文件     ◂ │ MinIO 文件  │ ┌───────────────────────────────────────────────┐ │
│ ┌────────┐ │ [bucket/da…]│ │ SQL Editor（多行，语法高亮）                  │ │
│ │ sales  │ │ orders.csv  │ │                                               │ │
│ │ [CSV]✎🗑│ │ users.parq… │ │ > SELECT * FROM sales                         │ │
│ │ /Users…│ │ logs/       │ │                                               │ │
│ ├────────┤ │             │ └───────────────────────────────────────────────┘ │
│ │ shop_i…│ │ [ 刷新 ]    │ │ [Run ▸ ⌘⏎]   [格式: table ▾]                 │ │
│ │[SQLite]✎🗑│ 双击插入路径 │ ├───────────────────────────────────────────────┤ │
│ ├────────┤ │             │ │ 结果 DataTable（动态列，虚拟滚动）             │ │
│ │ orders…│ │             │ │ ┌────┬─────────┬─────────┬──────────┐        │ │
│ │[Parq]✎🗑│ │             │ │ │ id │ name    │ amount  │ date     │        │ │
│ └────────┘ │             │ │ │ 1  │ Alice   │ 120.00  │ 2026-…   │        │ │
│            │             │ │ │ 2  │ Bob     │  80.50  │ 2026-…   │        │ │
│ [ + 添加 ] │             │ │ └────┴─────────┴─────────┴──────────┘        │ │
│ [MCP 服务] │             │ │ ◀ 上一页 │ 第 1 / 3 页 │ 下一页 ▶            │ │
│            │             │ ├───────────────────────────────────────────────┤ │
│            │             │ │ 状态栏: 100 行 · 12 ms · 第 1/3 页            │ │
└────────────┴────────────┴────────────────────────────────────────────────────┘
```

- 左区 Sidebar（窄，固定 ~180px，**可折叠**）：顶部 ◂ 折叠按钮；折叠后整栏收起、
  仅留 ▸ 展开按钮，折叠状态存入 data_sources.toml。`Engine::list_views()` 列表，每项 =
  视图名 + 格式徽标 + ✎/🗑 悬浮操作；来源路径**截断显示**（`/Users/me/sales.csv`
  → `/Users/m…`），鼠标悬浮 tooltip 显示完整路径；底部「添加」「MCP 服务」。
- 中栏 MinIO 文件浏览器（SQL 编辑器左侧，可折叠，未配置 S3 时隐藏）：
  顶部前缀输入框（`bucket/data`，支持通配）+ 刷新按钮，调 `list_remote_files`
  列举服务器对象；目录（`/` 结尾）点击进入/返回上级；**双击文件在 SQL 光标处
  插入该文件路径**（如 `'s3://bucket/data/orders.csv'`）。
- 右上 SQL Editor：gpui-kit `Editor` 多行输入；下方工具行 Run（**⌘⏎** 快捷键，
  执行中 loading 防重复）+ 输出格式选择（v1 固定 table，仅占位）。
- 右下结果区：`DataTable` 动态列；分页条（每页 100 行，翻页改写 SQL 重查）；
  错误时此区显示 Notification（超时/只读校验/SQL 错误）。
- 底部状态栏：行数 · 耗时 · 当前页/总页数。

**「添加数据源」对话框**（编辑时预填当前值，标题为「编辑数据源」）。
两个标签页：「文件」（本地 / https）与「S3」（MinIO/S3 远程）：

```
┌────────────────── 添加数据源 ───────────────────┐
│  ┌──────────┬──────────┐                        │
│  │ 文件     │ S3       │   ← 标签页             │
│  └──────────┴──────────┘                        │
│ ─────────────── 「文件」标签 ─────────────────── │
│                                                 │
│ 路径*                                           │
│ ┌────────────────────────────┐ ┌──────┐         │
│ │ /Users/me/data/sales.csv   │ │浏览… │         │
│ └────────────────────────────┘ └──────┘         │
│ 支持本地路径、https://…（s3:// 请用 S3 标签）    │
│                                                 │
│ 别名（可选）                                    │
│ ┌────────────────────────────────────┐          │
│ │ sales                              │          │
│ └────────────────────────────────────┘          │
│ SQLite 将生成视图: shop_items, shop_…           │
│                                                 │
│                     [ 取消 ]  [ 挂载 ]          │
└─────────────────────────────────────────────────┘
```

```
┌────────────────── 添加数据源 ───────────────────┐
│  ┌──────────┬──────────┐                        │
│  │ 文件     │ S3       │   ← 标签页             │
│  └──────────┴──────────┘                        │
│ ──────────────── 「S3」标签 ──────────────────── │
│                                                 │
│ 对象路径*                                       │
│ ┌────────────────────────────────────┐          │
│ │ s3://bucket/data/orders.csv        │          │
│ └────────────────────────────────────┘          │
│ 别名（可选）                                    │
│ ┌────────────────────────────────────┐          │
│ │ orders                             │          │
│ └────────────────────────────────────┘          │
│ ── 连接配置（已配置时预填，可修改）──           │
│                                                 │
│ Endpoint*                                       │
│ ┌────────────────────────────────────┐          │
│ │ http://127.0.0.1:9000              │          │
│ └────────────────────────────────────┘          │
│                                                 │
│ Access Key ID                                   │
│ ┌────────────────────────────────────┐          │
│ │ minioadmin                         │          │
│ └────────────────────────────────────┘          │
│                                                 │
│ Secret Access Key                               │
│ ┌────────────────────────────────────┐          │
│ │ ••••••••••••                       │          │
│ └────────────────────────────────────┘          │
│                                                 │
│ Region（可选，默认 us-east-1）                  │
│ ┌────────────────────────────────────┐          │
│ │ us-east-1                          │          │
│ └────────────────────────────────────┘          │
│                                                 │
│ [ ] 使用 SSL (https)                            │
│ [x] Path-style 寻址（MinIO 推荐）               │
│                                                 │
│ 连接配置变更将重建连接并恢复已有挂载；          │
│ 配置保存在 ~/.config/duckanything/              │
│ data_sources.toml                               │
│                                                 │
│                     [ 取消 ]  [ 挂载 ]          │
└─────────────────────────────────────────────────┘
```

- **「文件」标签**：路径必填，本地文件带「浏览…」选择器；`https://` 直接输入；
  若输入 `s3://` 路径则自动切到 S3 标签并预填（S3 走添加流程，不报错）。
- **「S3」标签**：对象路径（`s3://bucket/key`）+ 别名 + 连接配置区
  （endpoint/access key/secret key/region/use_ssl/url_style）。
  - 未配置过 S3 → 连接区为空表单，endpoint 必填；
  - 已配置 → 预填当前值，可修改；Region 可清空（留空不设置）。
- **保存逻辑**（S3 标签）：
  - 连接配置与当前 Engine 相同 → 直接 `mount_file(s3://…, alias)`；
  - 首次配置或连接信息有变 → 写 data_sources.toml + `Engine::new_with_s3`
    重建（挂载列表按 §4.5 从 data_sources.toml 重放恢复）→ 挂载新路径；
  - Endpoint 清空且无其他挂载中的 S3 路径 = 清除远程配置（回退仅本地/环境变量）。
- **编辑入口**：已挂载条目的 ✎ 打开同一对话框（S3 条目进 S3 标签）；
  连接配置的后续修改也在这里完成（不再有独立的 ⚙ S3 设置对话框）。
- 提交 → 后台 `mount_file(path, alias)`；编辑 = 先 unmount 旧项再挂载新值。

### 4.1 文件面板（Sidebar）

- 列出 `Engine::list_views()`：视图名、格式、来源路径（本地路径或 s3://…）。
- 底部「添加」按钮 → 打开「添加数据源」对话框（文件 / S3 双标签，见 §4.0）。
- 每项右键/悬浮操作：编辑（改 alias / 换路径重新挂载）、移除（unmount）。
- 选中某文件 → 在 SQL 编辑器插入 `SELECT * FROM <view> LIMIT 100` 模板。

### 4.2 查询面板

- `Editor` 组件做多行 SQL 输入（只读 SQL 校验由 Engine 层 `is_readonly_sql` 保证）。
- Run 按钮（**⌘⏎** 快捷键）执行；执行中按钮转 loading，防重复提交。
- 结果：`DataTable`，列名/类型来自 `QueryResult.columns`；分页展示（每页 100 行，
  翻页改写 SQL 重查，见 §5.3），状态栏显示「N 行 · X ms · 第 p/P 页」。
- 错误：Notification 组件展示（含超时、只读校验、SQL 错误信息）。

### 4.3 添加/编辑数据源（Dialog）

线框图与完整字段定义见 §4.0（「文件」/「S3」双标签）。要点：

1. 提交 → 后台 `mount_file(path, alias)`，成功后刷新文件列表；失败 Notification 报错。
2. 编辑 = 预填当前值，提交时先 `unmount_file` 旧项再挂载新值（`unmount_file` 由 W2 补齐）。
3. S3 标签的保存逻辑（直挂 / 重建恢复 / 清除远程配置）见 §4.0「保存逻辑」。

### 4.4 MCP 服务设置（Dialog）

入口：Sidebar 底部「MCP 服务」按钮。`serve` 子命令已支持
`duckanything serve --http --host <h> --port <p>`（`src/main.rs`），HTTP 模式
自带 `/mcp`（Streamable HTTP）、`/sse`、`/health` 端点（`src/mcp/server.rs:174`）。

```
┌─ MCP 服务 ─────────────────────────────────────────────┐
│                                                        │
│ ── HTTP 服务（GUI 拉起子进程）────────────────────────  │
│ Host ┌───────────────┐  Port ┌─────────┐              │
│      │ 127.0.0.1     │       │ 3000    │              │
│ 状态: ○ 已停止                        [ 启动 ]         │
│   → ● 运行中                          [ 停止 ]         │
│ 端点（运行中时显示，点击复制）：                        │
│   Streamable HTTP   http://127.0.0.1:3000/mcp          │
│   SSE               http://127.0.0.1:3000/sse          │
│   Health             http://127.0.0.1:3000/health      │
│                                                        │
│ ── stdio 注册片段（Claude Desktop 等客户端）──────────  │
│ ┌────────────────────────────────────────────────────┐ │
│ │ {                                                  │ │
│ │   "mcpServers": {                                  │ │
│ │     "duckanything": {                              │ │
│ │       "command": "/path/to/duckanything",          │ │
│ │       "args": ["serve"]                            │ │
│ │     }                                              │ │
│ │   }                                                │ │
│ │ }                                                  │ │
│ └────────────────────────────────────────────────────┘ │
│                                       [ 复制 JSON ]    │
│                                                        │
│ 日志级别  [ warn ▾ ]   ← 子进程 DUCKANYTHING_LOG       │
│                                                        │
│ 说明：启动 = 子进程 `duckanything serve --http …`；     │
│ 子进程继承 GUI 的 S3 配置（转成 DUCKANYTHING_S3_*）；   │
│ GUI 退出时自动停止子进程。                             │
│                                            [ 关闭 ]    │
└────────────────────────────────────────────────────────┘
```

要点：

1. **HTTP 启动**：`Command::new(std::env::current_exe())` +
   `["serve", "--http", "--host", host, "--port", port]`，环境变量在子进程上
   注入：GUI 的 `S3Config` → `DUCKANYTHING_S3_*`、日志级别 → `DUCKANYTHING_LOG`。
   启动后轮询 `GET /health` 直到 200（超时 ~5s 判定失败），避免端口未就绪就展示
   「运行中」。
2. **stdio 注册片段**：`command` = 当前二进制路径（`current_exe()`），
   JSON 由纯函数生成（serde_json），便于单测；一键复制。
3. **校验与错误**：port 1–65535、host 非空；启动失败（端口占用、二进制缺失、
   health 超时）→ Notification 显示子进程 stderr 尾部若干行。
4. **生命周期**：停止 = kill 子进程；GUI 退出时自动 kill；host/port/日志级别
   存 data_sources.toml，下次打开预填。
5. **非目标 v1**：鉴权/token 配置、多实例管理、远程客户端（非本机）连接向导。

### 4.5 挂载列表持久化（GUI 侧）

Engine 没有跨进程的挂载持久化（`mounted` 仅内存，`rebuild()` 只在同进程重放），
GUI 自己负责保存与恢复：

1. **存储**：`~/.config/duckanything/data_sources.toml`（固定路径，全平台一致，
   不随平台变化）——`[[mounts]]` 段每项 `{ path, alias }`
   （alias 可空），按添加顺序排列（`view_<N>` 兜底视图名依赖挂载顺序，
   顺序必须稳定）。与 S3 配置同文件、同一次读写。
2. **写时机**：添加 / 编辑 / 移除挂载成功后**立即**写盘（不是退出时写），
   写失败仅 Notification 提示，不影响本次会话使用。
3. **启动恢复**：`Engine::new_with_s3(存的 S3 配置)` → 后台按 data_sources.toml 顺序
   逐个 `mount_file(path, alias)`；全部完成前 Sidebar 显示「恢复中…」。
4. **失败项处理**：恢复失败的挂载（文件被移动/删除、远程不可达）**保留记录**
   并在列表中标灰 + ⚠ 徽标，启动结束 Notification 汇总失败项；用户可手动
   移除或等下次启动重试。不自动删除——临时断网不应丢配置。
5. **S3 配置变更**：在添加对话框 S3 标签页修改连接配置 → 写盘 → 重建 Engine →
   复用同一恢复函数从 data_sources.toml 重放全部挂载（保存逻辑见 §4.0）。

## 5. 待定问题（讨论清单）

1. ~~crate 结构~~ → 已定：workspace + `crates/{core,mcp,cli,gui}`
2. ~~Engine 接口缺口~~ → 已定：补 `Engine::unmount_file(view_name)`（删状态记录 + DROP VIEW）
3. ~~结果集大小~~ → 已定：结果区分页（page size + 上一页/下一页），每次翻页重新执行查询取对应行段
4. ~~远程 S3 配置~~ → 已定：**并入「添加数据源」对话框的 S3 标签页**（对象路径 + 别名 +
   endpoint/access key/secret key/region/use_ssl/url_style），不再有独立的 ⚙ S3 设置对话框；
   存 `~/.config/duckanything/data_sources.toml`；Engine 需支持显式传入 `S3Config`
   （不再只读环境变量），连接配置变更后重建 Engine 并恢复挂载
5. ~~应用名/图标~~ → 已定：GUI 应用显示名 `DuckAnything`，二进制名 `duckanything-gui`（macOS 大小写不敏感与 CLI bin 冲突，见上），CLI 保持 `duckanything`

## 6. 实现状态

v1 全部落地：数据源面板（文件 / S3 双标签添加、编辑、移除、可折叠侧栏）、SQL 编辑器与分页结果（每页 100 行，⌘⏎ 运行）、MinIO 文件浏览器、MCP 服务面板（拉起并管理 `serve --http` 子进程）、挂载与配置持久化（`~/.config/duckanything/data_sources.toml`，启动按序重放，失败项标灰 + ⚠）。

二进制采用设计预留的回退名 `duckanything-gui`，原因见 §3 架构（macOS 大小写不敏感文件系统下与 CLI 的 `duckanything` 冲突）；窗口标题仍为 DuckAnything。
