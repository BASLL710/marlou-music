# 吗喽音乐 · Tauri 版

用系统自带的 WebView2 替代 Electron，安装包大小以 CI 构建产物为准。APE/DSD 用 BASS + 插件解码，不依赖 ffmpeg。

## 结构

```
desktop-tauri/
  bass/x64/             bass.dll / bassape.dll / bassdsd.dll（打包时带进安装包）
  src-tauri/
    Cargo.toml
    tauri.conf.json     窗口（无边框）、打包配置、前端指向 ../../music-player
    capabilities/
    icons/icon.ico
    src/
      main.rs           窗口命令、选文件夹、扫描入口
      scan.rs           遍历目录 + lofty 读标签 + CUE 解析 + 文件夹封面
      server.rs         本地 HTTP：/media（Range 流）、/cover、/artist、/pcm（实时解码 WAV）
      bass.rs           BASS FFI：加载插件、APE/DSD 解码成 PCM
      artists.rs        在线歌手头像：查网易云、下载并缓存到 covers/
```

## 开发

```
cd desktop-tauri/src-tauri
npx --yes @tauri-apps/cli@2.13.0 dev --host 127.0.0.1
```

首次需要：Rustup（本目录固定 Rust 1.95.0）、VS 生成工具（C++）、Node.js 22。

## 打包

```
cargo test --locked
npx --yes @tauri-apps/cli@2.13.0 build --bundles nsis -- --locked
```

产物在 `src-tauri/target/release/bundle/nsis/`。

## 前端对接

`music-player/js/app.js` 已经识别 Tauri 环境（`setupTauriShell`）：

- `window.__TAURI__` 存在时进入桌面模式
- 选文件夹：`invoke('pick_folder')` → `invoke('scan_library', { root })`，扫描进度走 `scan-progress` 事件
- 音频地址：`http://127.0.0.1:<port>/media?path=…`，APE/DSD 用 `/pcm?path=…&dur=…`
- 封面：`/cover?key=…` 或 `/media?path=…`
- 歌手头像：`/artist?name=…`，后端查网易云并缓存到 app data 的 `covers/`；查不到的写 miss 标记，7 天内不再重试
- 窗口按钮：`invoke('window_min' / 'window_toggle_max' / 'window_close')`
- 拖拽区域：`.sidebar-brand / .topbar-heading / .np-left` 带 `data-tauri-drag-region`

本地 HTTP 服务每个请求单独开线程，PCM 流不会堵住封面和其它播放请求；
`/media` 和 `/pcm` 都支持 Range，拖动进度条可以直接跳转。

## 授权提醒

见 [第三方组件与联网功能](THIRD_PARTY.md)。
