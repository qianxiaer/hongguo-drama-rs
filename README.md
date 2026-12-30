# 红果短剧 Rust / Tauri 2 桌面端 (`hongguo-drama-rs`)

基于 [jackotom/hongguo-drama](https://github.com/jackotom/hongguo-drama)（GPL-3.0）的纯 Rust + Tauri 2 桌面端重构版本：保留并精简 React 前端交互体验，全面以纯 Rust 后端替代 Node / Python / Unicorn 运行时，去除个人账号、海外源、NAS 与 DLNA 投屏模块，专注多源检索、本地代理流式播放、加密分集解密、离线下载与整剧合并。

## 主要特性

- **纯 Rust 后端内核**：使用 Tauri 2 + Tokio + Reqwest + Axum + SQLite（WAL 自愈），零 Node/Python 运行时依赖。
- **多片源与完整分集**：内置红果短剧（App + 官网）、西饭短剧、河马短剧；支持新剧推荐/日历/预约、热播榜单、链接解析、追剧观看记录与相邻季查找。
- **在线流畅连播与解密代理**：内置本地 Axum 流媒体代理（Range 206 切片、spadeA 在线解密、下一集真后台预缓存 LRU、零拷贝切片）。
- **官方时间轴弹幕与本集评论**：纯 Rust 实现签名请求与分页解析，支持官网评论兜底。
- **离线下载与 FFmpeg 合并**：支持多任务并发调度、断点/暂停/恢复、Windows DPAPI 代理密码保护、无损拼接与 H.264 兼容合并。
- **Windows 桌面增强**：无边框窗口、系统托盘常驻、Win32 全局快捷键（老板键与鼠标穿透）、防休眠、窗口透明度、界面缩放与视频截图。
- **云端双产物发版与自更新**：通过 GitHub Actions 自动产出单文件便携版（`*-portable.exe`）与 NSIS 安装包（`*-setup.exe`）及 `SHA256SUMS.txt` 校验，支持应用内一键检查并重启更新。

## 开发与构建

```bash
# 安装前端依赖
npm install

# 运行桌面开发模式
npm run tauri dev

# 运行 Rust 单元测试
cd src-tauri && cargo test

# 构建前端静态资源
npm run build
```

## 开源许可与致谢

- 本项目遵循 [GPL-3.0](./LICENSE) 开源许可。
- 衍生与算法参考上游项目：[jackotom/hongguo-drama](https://github.com/jackotom/hongguo-drama)、[dawei233/hongguo-drama](https://github.com/dawei233/hongguo-drama)，详细第三方声明见 [THIRD-PARTY-NOTICES.md](./THIRD-PARTY-NOTICES.md)。
