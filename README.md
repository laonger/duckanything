<p align="center"><img src="assets/duckanything_small.png" width="128" alt="DuckAnything icon"></p>

<h1 align="center">DuckAnything</h1>

**[中文](docs/README.zh-CN.md)**

A desktop data query tool: mount local files (CSV / JSON / Parquet / SQLite / DuckDB databases) and objects on S3 / MinIO as data sources, then query them directly with SQL — no code required.

<p align="center"><img src="assets/screenshot_en.png" width="824" alt="DuckAnything screenshot"></p>

## Features

- **Multi-format data sources**: add a local file and query it right away — CSV, JSON, Parquet, SQLite (`.sqlite` / `.sqlite3`), and DuckDB databases (`.db` / `.duckdb`) are supported. Every table inside a SQLite or DuckDB database shows up as its own dataset.
- **S3 / MinIO remote data**: connect directly to S3 or MinIO (multiple connections with different endpoints and credentials are supported), browse buckets and directories, and double-click a file to auto-generate and run a query — no need to download it first.
- **SQL editor**: built-in editor with `Ctrl+Enter` (Windows) or `⌘⏎` (macOS) to run; results are shown as a table with automatic pagination of 100 rows per page.
- **Cross-source JOIN**: all mounted data sources live in the same query environment and can be JOINed like ordinary tables — mixing local files and remote objects works fine.
- **Record details**: double-click any row in the result table to open a per-column detail panel on the right; supports drag-select copy and filtering by column name or value.
- **Data export**: query results can be exported as CSV / JSON / Parquet / DuckDB database / Markdown tables.
- **MCP service**: start the built-in MCP service with one click and let AI clients such as Claude Desktop or Cursor query all of your mounted data sources — add or remove sources in the GUI and the change takes effect on the AI side immediately, no restart needed.
- **Automatic state restore**: the data source list, S3 connections, and MCP settings are all persisted and remounted automatically after a restart.

## Installation

**Windows x64** — Extract the ZIP and open `duckanything-gui.exe`. Keep `duckanything.exe` beside it for CLI and MCP clients. See the [Windows guide (Chinese)](docs/Windows.zh-CN.md).

To build the ZIP from this checkout, use PowerShell 7 or later with a Windows x64 MSVC Rust toolchain (tested with Rust 1.101.0), Visual Studio C++ Build Tools, and a Windows SDK with `fxc.exe`. Run `.\script\bundle-windows.ps1` from the repository root. The ZIP goes into Cargo’s release directory. Packaging checks the SQLite extension SHA-256 and downloads the matching build from DuckDB if it is not cached locally.

**Download (macOS, Apple Silicon)**: grab `DuckAnything.app` from the latest Release:

```sh
curl -LO https://github.com/laonger/duckanything/releases/latest/download/DuckAnything-aarch64-macos.zip
unzip DuckAnything-aarch64-macos.zip
```

If Gatekeeper blocks the app after download (it is unsigned), right-click `DuckAnything.app` → "Open".

**Build from source**: requires the Rust toolchain (rustup).

```sh
git clone <repo-url>
cd DuckAnything
cargo build --workspace --release
```

`duckanything-gui` in the build output is the desktop app; on macOS you can also use `script/bundle-mac.sh` to package it as `DuckAnything.app`.

## Quick Start

```sh
duckanything-gui
```

1. Click "Add Source" in the sidebar and pick a local file (or switch to the S3 tab and fill in your MinIO/S3 connection details). It will appear in the Datasets list on the left.
2. Click a dataset in the list and the editor fills in a template SQL query; press `Ctrl+Enter` (Windows) or `⌘⏎` (macOS) to run it.
3. Double-click a row in the results to see per-column details; click a column header to drag-select and copy values.
4. Once connected to S3 / MinIO, an entry for the connection appears in the sidebar — click it to browse the files in the bucket; right-click a file to "Add to data sources" directly.

## Managing Data Sources

- The Datasets list in the sidebar shows all mounted data sources; each entry can be edited (swap the file, change the alias) or removed. Queries in the editor that reference a removed source are cleared automatically to avoid running broken SQL.
- S3 connections get their own row in the sidebar and can be edited or removed at any time; removing a connection also removes all remote data sources under it.
- Remote files support CSV, JSON, and Parquet; database files (SQLite / DuckDB) are local-only.

## MCP Service

The "MCP Service" button at the bottom of the sidebar opens the panel: fill in the address and port, then click "Start". Once running, the panel shows the service endpoint plus a JSON snippet you can paste straight into your MCP client configuration.

The MCP service shares the same data sources as the GUI: whatever you mount or remove in the UI is what AI clients see when they query through the tools. AI can list data sources with their views and columns, inspect table schemas, run read-only SQL, and list files in remote S3/MinIO buckets. The standalone `duckanything serve` command (stdio or HTTP) restores the same persisted data sources and S3 connections from `data_sources.toml` on startup.

## Configuration

All settings are stored in `~/.config/duckanything/data_sources.toml`: the data source list (with aliases), S3 connections, MCP service settings, and the sidebar collapse state.

> **Note**: S3 secret keys are stored in plain text in that configuration file.

## UI Language

The interface follows your system language automatically: Chinese on `zh*` locales, English otherwise.

To override it, set `language` in the `[ui]` section of `~/.config/duckanything/duckanything.toml`:

```toml
[ui]
language = "zh-CN"   # or "en"
```

Common tags such as `zh`, `zh-CN`, `zh_CN`, `en`, and `en-US` are accepted (normalized automatically); an invalid value is ignored and the system language is used instead.
