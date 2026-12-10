# 吗喽音乐

本地音乐播放器。界面是纯网页，桌面版用 Tauri 2 + 系统 WebView2 打包，APE / DSD 由 BASS 解码。音乐文件只在本地读取，不会上传。

## 目录

- `music-player/` — 网页版，可直接用 Edge / Chrome 打开，通过 File System Access API 选择音乐文件夹
- `desktop-tauri/` — Windows 桌面版，Tauri 2 + BASS，支持 APE / DSD / CUE

## 功能

- 递归扫描文件夹，读取 MP3 / FLAC / M4A / WAV / OGG / OPUS 标签；桌面版额外支持 APE / DSF / DFF
- 专辑、歌手、歌曲视图，内嵌封面 / 文件夹封面 / CUE 分轨
- 播放队列、全屏播放页、同步歌词（本地 `.lrc` / 内嵌 / lrclib 在线）
- 歌手封面流：封面实时转成黑白简笔画（纯本地计算）
- 桌面版歌手头像：在线获取乐队 / 歌手照片，只发送歌手名；可在「音乐库」里关闭
- 记住上次的文件夹、音量、在线歌词和在线头像开关

## 运行网页版

双击 `music-player/start.cmd`，会用 Edge 打开 `http://localhost:4783`。

也可以手动启动：

```powershell
cd music-player
python -m http.server 4783 --bind 127.0.0.1
```

浏览器必须用 Edge 或 Chrome（需要文件夹访问接口）。

## 构建桌面版

前置：Rustup（仓库固定 Rust 1.95.0）、VS 生成工具（C++）、Node.js 22。

```powershell
cd desktop-tauri/src-tauri
npx --yes @tauri-apps/cli@2.13.0 dev --host 127.0.0.1
npx --yes @tauri-apps/cli@2.13.0 build --bundles nsis -- --locked
```

安装包输出到 `desktop-tauri/src-tauri/target/release/bundle/nsis/`。BASS 的 x64 DLL 和官方压缩包已经放在 `desktop-tauri/bass/`，打包时会作为资源带进安装包。

## 说明

- 在线歌词走 lrclib.net；在线歌手头像走网易云音乐，只发送歌手名。两者都可以在侧栏「音乐库」里关闭。
- BASS 个人使用免费，商业分发需要向 un4seen 购买授权。仓库里的 BASS 文件来自官方 2.4 包。
- 仓库包含合成的演示音频，不包含用户音乐文件。第三方组件与联网说明见 [桌面版第三方说明](desktop-tauri/THIRD_PARTY.md)。
