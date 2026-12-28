# DuckAnything · Windows x64

## 打开桌面程序

将 ZIP 完整解压到一个文件夹，双击 `duckanything-gui.exe`。请保留同一目录中的 `duckanything.exe`，命令行和 MCP 的标准输入输出模式需要它。同目录的 `sqlite_scanner.duckdb_extension` 用于离线按需读取 SQLite 文件。

桌面程序使用 Direct3D 11。如果 Windows 提示缺少 `MSVCP140.dll`、`VCRUNTIME140.dll` 或 `VCRUNTIME140_1.dll`，请安装微软提供的 [Visual C++ x64 运行库](https://learn.microsoft.com/zh-cn/cpp/windows/latest-supported-vc-redist?view=msvc-170#latest-supported-redistributable-version)，再重新启动程序。

1. 从侧栏选择「添加数据源」，打开一个 CSV、JSON、Parquet、SQLite 或 DuckDB 文件。
2. 点击数据集，将示例 SQL 填入编辑器。按 **Ctrl+Enter** 执行。如果焦点在「询问 Agent」输入框，相同快捷键用于提交问题。
3. 双击结果行查看详情。导出时可用文件选择器指定完整路径。只输入文件名时，结果默认保存在 `%TEMP%\duckanything`，也可以用环境变量 `DUCKANYTHING_EXPORT_DIR` 指定目录。
4. 按 **Ctrl+W** 关闭窗口，或按 **Ctrl+Q** 退出程序。关闭窗口也会停止内置 MCP 服务。

## 在 PowerShell 中查询

在解压目录打开 PowerShell。下面的示例假设文件名是 `sales.csv`，查询时使用去掉扩展名的视图名。

```powershell
.\duckanything.exe --version
.\duckanything.exe describe "D:\销售 数据\sales.csv"
.\duckanything.exe query "D:\销售 数据\sales.csv" "SELECT * FROM sales LIMIT 10"
```

如果文件名包含中文等非 ASCII 字符，请先运行 `describe` 确认视图名。数据库文件可包含多张表，每张表都有独立视图。

## MCP 和配置

- 使用桌面端的「MCP 服务」面板启动 HTTP 服务，客户端可立即访问当前已挂载的数据源。
- 使用标准输入输出模式时，客户端命令填写 `duckanything.exe` 的完整路径，参数填写 `serve`。可直接复制面板生成的 JSON。移动程序目录后需要更新客户端保存的路径。
- 数据源和 MCP 设置保存在 `%USERPROFILE%\.config\duckanything\data_sources.toml`。界面语言和 Agent 设置保存在同目录的 `duckanything.toml`。更换程序目录会继续使用当前用户的配置。
- 本地配置可能包含明文的 S3 密钥和 Agent API Key。分享配置或 MCP 片段前先移除凭据。
- 首次访问 S3 或 MinIO 时可能需要联网加载 DuckDB 的 `httpfs` 扩展。SQLite 扫描扩展不可用时，程序会尝试将数据加载到内存。
