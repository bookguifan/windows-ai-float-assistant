# Windows AI Float Assistant v0.1.0-beta.3

Windows x64 绿色版，适合希望在桌面上收集原文、整理笔记和继续追问的用户。

## 本版变化

- **直接收藏原文**。选中文字后点工具条的“收藏”，无需发送给 AI。设置中可分别隐藏“复制”和“收藏”，下次划词生效。
- **整理收藏**。在收藏夹点“手动新增”可写多行笔记，支持 Markdown 阅读。可编辑已有条目的标题和正文，保留原类型、来源和创建时间。编辑期间条目若被更新或删除，保存时会提示冲突。
- **阅读长答案**。默认显示四行摘要，点“展开全文”查看完整内容。支持放大窗口、搜索和按类型筛选，复制和导出仍保留全文。
- **改进回答回读**。减少连续提问时混入旧回答、联网检索结束后仍显示读取中的情况。改进分段回答的合并，减少长对话中对历史消息的重复解析。

## 下载与升级

1. 下载 `windows-ai-float-assistant-v0.1.0-beta.3-windows-x64.zip` 和 `SHA256SUMS`。在下载目录运行以下 PowerShell 命令，将结果与同名文件的摘要比对。

   ```powershell
   Get-FileHash .\windows-ai-float-assistant-v0.1.0-beta.3-windows-x64.zip -Algorithm SHA256
   ```

2. 升级前建议导出配置和收藏备份，再从系统托盘选择“退出助手”。将整个 ZIP 解压到新目录，保留同目录的许可、通知及源码材料。
3. 运行 `deepseek-float.exe`。需要 WebView2 和 Visual C++ x64 运行库。程序沿用本机配置、收藏和登录数据。旧收藏和 v1 备份仍可读取，新备份使用 v2。关闭窗口后助手仍可驻留托盘。

## 风险与已知限制

- 自动复制回退默认关闭，开启或更换快捷键须在本次运行中确认风险。每次只尝试所选的 Ctrl+Insert 或 Ctrl+C。纯文本仅尽力恢复，**HTML、RTF、图片、文件等复杂格式不会备份或恢复，原内容可能被覆盖**。处理敏感内容时请关闭回退。
- 划词能力取决于目标控件。AI 请求会发送至所选服务商，网站改版、网络及登录状态可能影响发送和回答读取。除 DeepSeek 外的站点主要通过模拟页面验证，多屏不同 DPI 尚未完成实机验证。
- 这是未签名的预发布版本。[偶发启动异常退出 #2](https://github.com/bookguifan/windows-ai-float-assistant/issues/2) 仍在排查。

遇到问题请[提交 Issue](https://github.com/bookguifan/windows-ai-float-assistant/issues/new)，附上 Windows 版本、应用或站点名称及复现步骤。请隐去账号、私密文本和剪贴板内容。
