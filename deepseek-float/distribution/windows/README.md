# Windows AI 悬浮助手 v0.1.0-beta.3

Windows x64 绿色版：解压完整 ZIP，运行 deepseek-float.exe。请保留同目录的许可证、通知及源码材料。退出时使用系统托盘右键菜单的“退出助手”，关闭设置页不会退出程序。

需要本机 WebView2 Runtime 和 Microsoft Visual C++ x64 Runtime；本包不捆绑这些运行时。
- WebView2：https://developer.microsoft.com/microsoft-edge/webview2/
- Visual C++：https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist

升级前正常退出旧实例。程序会使用当前用户的正式配置、收藏和 WebView2 登录数据；不要删除 AppData 来升级或排障。AI 请求会发送给所配置的服务商，请避免提交敏感内容。

本版为 Beta 预发布，版本变化及已知问题见 RELEASE_NOTES.md。Issue #2 保持开放：https://github.com/bookguifan/windows-ai-float-assistant/issues/2

下载同一版本的 SHA256SUMS 可核对 ZIP 和解压后的 EXE。包内 HASH.txt 记录 EXE 的 SHA256，CHECKSUMS.csv 覆盖除自身外的包内文件。EXE 未签名。

可通过划词工具条直接收藏原文，也可在收藏夹手动新增、编辑条目或展开长文。自动复制回退默认关闭。授权后，HTML、RTF、图片、文件等复杂剪贴板内容可能被覆盖且无法恢复。

项目许可见 LICENSE；第三方许可及适用范围见 THIRD_PARTY_NOTICES.md、components.csv、external-components.csv。必要原文在 licenses/、native/、toolchain/，对应源码归档和获取说明在 sources/、SOURCES.md、mpl-correspondence/。这些材料应随程序保留。
