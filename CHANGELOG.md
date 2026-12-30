# Changelog

## v0.1.0 (2026-12-30)

- 完成基于 `jackotom/hongguo-drama` 的纯 Rust + Tauri 2 Windows 桌面端首版重构，移除个人账号及非核心外部依赖模块。
- 实现红果 / 西饭 / 河马多源检索、新剧日历与完整分集拉取、spadeA 流式解密与下一集预缓存无感连播。
- 实现官方时间轴弹幕与本集评论、观看记录 SQLite 持久化与剧集续季查找。
- 实现离线批量下载管理、FFmpeg 整剧合并、Windows 系统托盘、Win32 全局老板键/鼠标穿透热键、DPAPI 代理凭据加密及 GitHub Releases 一键自更新。
