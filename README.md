# DuckAnything

使用 Rust 实现的 DuckDB 数据查询工具：把本地 CSV / JSON / Parquet 文件挂载为只读 DuckDB 视图，然后用 SQL 查询。

提供两种使用方式：

- **CLI**：单条命令直接查询文件，适合临时分析、脚本管道
- **MCP Server**：以 stdio MCP 服务运行，供 Claude Desktop / Cursor 等 MCP 客户端调用，让 AI 直接查询本地数据

查询结果还能导出为 `csv` / `json` / `parquet` / `duckdb` / `markdown` 五种格式（CLI 的 `export` 子命令与 MCP 的 `export_data` 工具）。

## 安装

需要 Rust 工具链（rustup）。

```sh
git clone <repo-url>
cd DuckAnything
cargo build --release
# 二进制位于 target/release/duckanything（若设置了 CARGO_TARGET_DIR 则在 $CARGO_TARGET_DIR/release/）
```

## 快速上手（CLI）

```sh
# 查看文件 schema（视图名 = 文件名去扩展名）
duckanything describe sales.csv

# 运行 SQL —— 表名直接用文件名 stem
duckanything query sales.csv "SELECT region, sum(amount) AS total FROM sales GROUP BY region"

# 切换输出格式：table（默认）/ json / markdown / csv
duckanything query sales.csv "SELECT * FROM sales LIMIT 10" --format json
duckanything query sales.csv "SELECT * FROM sales LIMIT 10" --format csv
```

示例输出：

```
$ duckanything describe demo.csv
view: demo
region	VARCHAR	east,west,east
amount	BIGINT	10,20,30

$ duckanything query demo.csv "SELECT region, sum(amount) AS total FROM demo GROUP BY region ORDER BY total DESC"
region total
------ -----
east   40
west   20
```

说明：

- 支持 `.csv` / `.json` / `.parquet` 三种扩展名，其他格式会报错并列出支持的格式
- 文件以**只读**方式挂载，SQL 仅允许 `SELECT` / `WITH` / `FROM`，写入与 DDL 会被拒绝
- 视图名即文件名去扩展名（`/tmp/sales.csv` → `FROM sales`），挂载多个文件时用各自的名字查询

## 远程文件（S3 / MinIO）

`query` / `describe` / MCP 的 `load_file` 支持直接挂载 `s3://`、`http(s)://` 远程文件（通过 DuckDB 的 httpfs 扩展；首次访问远程路径时 DuckDB 会自动下载并缓存该扩展，需要网络），无需先下载到本地。连接参数通过环境变量配置，全部未设置时行为与纯本地模式完全一致：

```sh
export DUCKANYTHING_S3_ENDPOINT='127.0.0.1:9000'   # MinIO 地址（host:port）
export DUCKANYTHING_S3_ACCESS_KEY_ID='minioadmin'
export DUCKANYTHING_S3_SECRET_ACCESS_KEY='minioadmin'
export DUCKANYTHING_S3_REGION='us-east-1'          # 默认 us-east-1
export DUCKANYTHING_S3_USE_SSL='false'             # MinIO 本地通常关闭 TLS
export DUCKANYTHING_S3_URL_STYLE='path'            # MinIO 需要 path-style（默认）

duckanything query s3://mybucket/data.csv "SELECT region, sum(amount) FROM data GROUP BY region"
```

说明：

- 视图名取对象键的文件名 stem（`s3://bucket/data.csv` → `FROM data`），`alias` 用法不变
- httpfs 扩展在**第一次挂载远程路径时才加载**：`INSTALL` 需联网下载一次（DuckDB 校验扩展签名并缓存在 `~/.duckdb/extensions/`），之后 `LOAD` 离线可用；纯本地使用永远不会触发网络请求
- 远程路径不支持 SQLite 挂载（SQLite 表提取需要本地文件）；导出目标也仍限本地目录

## 导出查询结果（export）

`export` 子命令把只读 SQL 的结果写出到文件：

```
duckanything export <FILE> <SQL> <TARGET> [--format FMT] [--overwrite] [--table-name NAME] [--max-rows N] [--timeout SECS]
```

| 格式 | 目标扩展名 | 行为 |
|------|-----------|------|
| `csv` | `.csv` | `COPY (...) TO`，带表头 |
| `json` | `.json` | `COPY (...) TO`，ARRAY 形态 |
| `parquet` | `.parquet` | `COPY (...) TO` |
| `duckdb` | `.duckdb` / `.db` | 挂载目标库并 `CREATE OR REPLACE TABLE`（表名由 `--table-name` 指定，默认 `data`） |
| `markdown` | `.md` / `.markdown` | GFM 表格，超过 `--max-rows` 截断（默认 100） |

`--format` 缺省时按 `TARGET` 的扩展名推断（`.db` 视为 duckdb，`.md`/`.markdown` 视为 markdown）。成功时输出一行摘要，包含导出行数、字节数、目标路径与格式。

```sh
# 默认允许写入 <系统临时目录>/duckanything/（自动创建）
duckanything export sales.csv "SELECT * FROM sales" "$TMPDIR/duckanything/out.csv"

# 指定白名单目录（目录必须已存在）
DUCKANYTHING_EXPORT_DIR=./exports \
  duckanything export sales.csv "SELECT * FROM sales WHERE region = 'east'" \
  ./exports/east.csv --format csv

# 导出为 DuckDB 库；已存在的目标需要 --overwrite
duckanything export sales.csv "SELECT * FROM sales" \
  ./exports/warehouse.duckdb --table-name sales --overwrite
```

`--max-rows` 与 `--timeout` 分别覆盖 markdown 截断行数和本次导出的超时时间。

导出限制：

- 只接受只读 SQL（`SELECT` / `WITH` / `FROM`），非只读 SQL 与多语句 SQL 会被拒绝
- 目标路径必须位于导出目录内：`DUCKANYTHING_EXPORT_DIR` 指定的目录（必须已存在），未设置时默认为 `<系统临时目录>/duckanything/`（自动创建）
- 目标文件已存在时默认拒绝，需显式 `--overwrite`；已挂载的数据源文件永远不允许覆盖
- 目标文件的父目录必须已存在
- `--table-name` 只对 `duckdb` 格式有效
- 超时、SQL 错误或执行失败时会删除半写的目标文件

## MCP Server 模式

```sh
duckanything serve                    # 仅 stdio（默认，行为不变）
duckanything serve --http             # 同时启用 HTTP：Streamable HTTP + SSE
duckanything serve --http --host 0.0.0.0 --port 8080
```

通过 stdio 通信，客户端配置示例（以 Claude Desktop 为例）：

```json
{
  "mcpServers": {
    "duckanything": {
      "command": "/path/to/duckanything",
      "args": ["serve"]
    }
  }
}
```

### HTTP 传输（`--http`）

`serve --http` 同时暴露两个端点（默认绑定 `127.0.0.1:8080`）：

| 端点 | 协议 | 客户端配置 `url` |
|------|------|------------------|
| `http://127.0.0.1:8080/mcp` | Streamable HTTP（新客户端） | `"url": "http://127.0.0.1:8080/mcp"` |
| `http://127.0.0.1:8080/sse` | SSE（旧客户端） | `"url": "http://127.0.0.1:8080/sse"` |

客户端配置示例：

```json
{
  "mcpServers": {
    "duckanything": {
      "url": "http://127.0.0.1:8080/mcp",
      "transport": "streamable-http"
    }
  }
}
```

curl 冒烟示例（Streamable HTTP，无需 `Mcp-Method` 头）：

```sh
curl -s -X POST http://127.0.0.1:8080/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}'
```

> **注意**：HTTP 请求同样受 2026-07-28 协议约束，`params._meta` 必须携带 `io.modelcontextprotocol/` 前缀键，否则返回 `-32601`。SDK 要求每个请求带 SEP-2243 头（`Mcp-Method`，`tools/call`/`prompts/get` 还需 `Mcp-Name`）；server 会从请求 body 自动补齐缺失的头，所以裸 curl 也能用。显式带头同样支持，但必须与 body 一致（不一致返回 `-32020`）。`POST /mcp` 直接返回普通 JSON（非 SSE 流）。

暴露给 MCP 客户端的五个工具：

| 工具 | 说明 |
|------|------|
| `load_file` | 挂载本地数据文件（CSV/JSON/Parquet）为只读视图 |
| `describe` | 查看已挂载视图的列名、DuckDB 类型及每列最多三个样本值 |
| `run_sql` | 对已挂载视图执行只读 SQL（SELECT/WITH/FROM） |
| `list_files` | 无参数：列出当前已挂载的文件及其视图名；传 `path`（如 `s3://bucket/prefix/`，支持 `*` 通配符）：通过 httpfs 列举 S3/MinIO 中匹配的对象路径，`limit` 限制返回条数（默认 1000） |
| `export_data` | 将只读 SQL 结果导出为 csv/json/parquet/duckdb/markdown 文件 |

`export_data` 参数：

| 参数 | 必填 | 说明 |
|------|------|------|
| `sql` | 是 | 只读 SQL（SELECT/WITH/FROM） |
| `target` | 是 | 目标文件路径，必须位于导出目录内 |
| `format` | 否 | `csv` / `json` / `parquet` / `duckdb` / `markdown`，缺省按 `target` 扩展名推断（`.db`→duckdb，`.md`/`.markdown`→markdown） |
| `overwrite` | 否 | 允许覆盖已存在的目标文件，默认 `false` |
| `table_name` | 否 | 仅 duckdb 格式：目标表名，默认 `data` |
| `max_rows` | 否 | 仅 markdown 格式：最大行数，缺省取服务端 `max_rows`（100） |
| `timeout_secs` | 否 | 覆盖本次导出的超时时间 |

成功时返回 JSON：`{"rows_exported": N, "bytes_written": B, "format": "...", "path": "..."}`。导出目标受 `DUCKANYTHING_EXPORT_DIR` 限制（未设置时为 `<系统临时目录>/duckanything/`，自动创建），详见上文「导出查询结果（export）」。

典型流程：AI 先调 `load_file` 挂载文件 → `describe` 看结构 → `run_sql` 查询 →（可选）`export_data` 导出结果。

> **注意（协议版本兼容性）**：当前基于 rust-mcp-sdk 2.0（MCP 协议 2026-07-28），与旧版协议有两处不兼容，不满足时请求会返回 `-32601 "No handler is implemented for custom requests."`（服务器本身没有问题）：
>
> 1. `initialize` 握手已被 `server/discover` 取代，发送 `initialize` 的旧版客户端会握手失败；
> 2. **所有**请求（含 `tools/call`）的 `params._meta` 必须携带带 `io.modelcontextprotocol/` 前缀的键：`io.modelcontextprotocol/clientCapabilities` 与 `io.modelcontextprotocol/protocolVersion`，缺失同样报 -32601。
>
> 旧版 MCP 客户端需升级到支持 2026-07-28 协议的版本。

## 开发

```sh
cargo test          # 运行全部单元测试
cargo run -- query demo.csv "SELECT 1"   # 本地调试 CLI
```
