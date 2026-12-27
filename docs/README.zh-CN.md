<p align="center"><img src="../assets/duckanything_small.png" width="128" alt="DuckAnything 图标"></p>

<h1 align="center">DuckAnything</h1>

**[English](../README.md)** | 中文

一个桌面数据查询工具：把本地文件（CSV / JSON / Parquet / SQLite / DuckDB 数据库）和 S3 / MinIO 上的对象挂载为数据源，直接用 SQL 查询，无需写任何代码。

<p align="center"><img src="../assets/screenshot.png" width="824" alt="DuckAnything 界面截图"></p>

## 功能总览

- **多格式数据源**：添加本地文件即可查询，支持 CSV、JSON、Parquet、SQLite（`.sqlite` / `.sqlite3`）、DuckDB 数据库（`.db` / `.duckdb`）。SQLite 和 DuckDB 数据库里的每张表都会作为独立数据集出现。
- **S3 / MinIO 远程数据**：直接连接 S3 或 MinIO（支持多个不同地址、不同凭据的连接），浏览 bucket 与目录，双击文件即可自动生成查询并执行，无需先下载到本地。
- **SQL 编辑器**：内置编辑器，`Ctrl+Enter`（Windows）或 `⌘⏎`（macOS） 一键运行；结果以表格展示，每页 100 行自动分页翻页。
- **跨源 JOIN**：所有已挂载的数据源在同一个查询环境里，可以像普通表一样互相 JOIN，本地文件和远程对象混查也没问题。
- **记录详情**：双击结果表的任意一行，右侧弹出该行的逐列详情；支持拖选复制、按列名或值搜索过滤。
- **数据导出**：查询结果可导出为 CSV / JSON / Parquet / DuckDB 数据库 / Markdown 表格。
- **MCP 服务**：一键启动内置 MCP 服务，让 Claude Desktop、Cursor 等 AI 客户端直接查询你挂载的所有数据源——在 GUI 里增删数据源，AI 侧立即生效，无需重启。
- **状态自动恢复**：数据源列表、S3 连接、MCP 设置都会持久化，重启后自动恢复挂载。

## 安装

**Windows x64**　解压 ZIP，双击 `duckanything-gui.exe`。请将 `duckanything.exe` 保留在同一目录。详见 [Windows 使用说明](Windows.zh-CN.md)。

从源码打包时，请准备 Windows x64 MSVC 版 Rust（已验证 1.101.0）、Visual Studio C++ 生成工具和带 `fxc.exe` 的 Windows SDK。在仓库根目录用 PowerShell 7 或更高版本运行 `.\script\bundle-windows.ps1`，生成的 ZIP 位于 Cargo 的 release 目录。脚本会校验 SQLite 扩展的 SHA-256，若本地没有匹配版本，将从 DuckDB 官方仓库下载。

**下载（macOS，Apple Silicon）**：从最新 Release 直接下载 `DuckAnything.app`：

```sh
curl -LO https://github.com/laonger/duckanything/releases/latest/download/DuckAnything-aarch64-macos.zip
unzip DuckAnything-aarch64-macos.zip
```

下载后如被 Gatekeeper 拦截（应用未经公证），右键 `DuckAnything.app` →「打开」即可。

**从源码构建**：需要 Rust 工具链（rustup）。

```sh
git clone <repo-url>
cd DuckAnything
cargo build --workspace --release
```

构建产物中的 `duckanything-gui` 即桌面应用；macOS 下也可用 `script/bundle-mac.sh` 打包成 `DuckAnything.app`。

## 快速上手

```sh
duckanything-gui
```

1. 点击侧栏「添加数据源」，选择一个本地文件（或切到 S3 标签页填写 MinIO/S3 连接信息），添加后它会出现在左侧 Datasets 列表。
2. 点击列表中的数据集，编辑器会自动填入模板 SQL，按 `Ctrl+Enter`（Windows）或 `⌘⏎`（macOS） 运行。
3. 双击结果中的某一行查看逐列详情；点击列头即可拖选复制值。
4. 连接了 S3 / MinIO 后，侧栏会出现对应连接的入口，点击即可浏览 bucket 里的文件；在文件上右键可直接「添加到数据源」。

## 数据源管理

- 侧栏 Datasets 列表展示所有已挂载的数据源，每项支持编辑（换文件、改别名）与移除；删除后编辑器里引用它的查询会自动清空，避免误跑报错。
- S3 连接在侧栏独立成行，可随时编辑连接参数或删除；删除连接会连带移除它名下的所有远程数据源。
- 远程文件支持 CSV、JSON、Parquet 格式；数据库类文件（SQLite / DuckDB）仅支持本地。

## MCP 服务

侧栏底部「MCP 服务」按钮打开面板：填好地址和端口，点「启动」即可。启动后面板会显示服务端点，以及一段可直接粘贴到 MCP 客户端配置里的 JSON 片段。

MCP 服务与 GUI 共享同一份数据源：你在界面上挂载、删除的数据源，AI 客户端通过工具查询时看到的就是最新状态。AI 可以列出数据源及其视图和列信息、查看表结构、执行只读 SQL、列出 S3/MinIO 上的文件。 独立运行的 `duckanything serve` 命令（stdio 或 HTTP）启动时也会从 `data_sources.toml` 恢复同一份已保存的数据源与 S3 连接。

## 配置文件

所有设置保存在 `~/.config/duckanything/data_sources.toml`：数据源列表（含别名）、S3 连接、MCP 服务设置与侧栏折叠状态。

> **注意**：S3 的 secret key 以明文保存在该配置文件中。

## 界面语言

界面语言自动跟随系统：系统语言为 `zh*` 时显示中文，否则显示英文。

如需手动指定，在 `~/.config/duckanything/duckanything.toml` 的 `[ui]` 段设置 `language`：

```toml
[ui]
language = "zh-CN"   # 或 "en"
```

`zh`、`zh-CN`、`zh_CN`、`en`、`en-US` 等常见写法均可（会自动归一化）；非法值会被忽略，回退为系统语言。
