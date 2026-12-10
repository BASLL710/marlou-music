#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod artists;
mod bass;
mod exclusive;
mod scan;
mod server;
mod translate;

use tauri::{Emitter, Manager, State, WebviewWindow};

struct AppState {
    port: u16,
}

#[tauri::command]
fn server_port(state: State<'_, AppState>) -> u16 {
    state.port
}

#[tauri::command]
async fn pick_folder() -> Option<String> {
    tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("选择音乐文件夹")
            .pick_folder()
            .map(|path| path.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
async fn read_track_lyrics(path: String) -> String {
    tauri::async_runtime::spawn_blocking(move || scan::read_lyrics_for_file(&path))
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn translate_lyrics(lines: Vec<String>) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || translate::translate_lines_to_zh(&lines))
        .await
        .map_err(|_| "翻译任务异常".to_string())?
}

#[tauri::command]
fn set_library_root(root: String) {
    if !root.is_empty() {
        server::set_allowed_root(std::path::PathBuf::from(root));
    }
}

#[tauri::command]
async fn scan_library(app: tauri::AppHandle, root: String) -> Vec<scan::Track> {
    server::set_allowed_root(std::path::PathBuf::from(&root));
    tauri::async_runtime::spawn_blocking(move || {
        scan::scan_with_progress(&root, |done, total| {
            let _ = app.emit("scan-progress", serde_json::json!({ "done": done, "total": total }));
        })
    })
    .await
    .unwrap_or_default()
}

#[tauri::command]
fn window_min(win: WebviewWindow) {
    let _ = win.minimize();
}

#[tauri::command]
fn window_toggle_max(win: WebviewWindow) -> bool {
    if win.is_maximized().unwrap_or(false) {
        let _ = win.unmaximize();
        false
    } else {
        let _ = win.maximize();
        true
    }
}

#[tauri::command]
fn window_is_maximized(win: WebviewWindow) -> bool {
    win.is_maximized().unwrap_or(false)
}

#[tauri::command]
fn window_start_dragging(win: WebviewWindow) {
    let _ = win.start_dragging();
}

#[tauri::command]
async fn exclusive_load(
    path: String,
    start_secs: f64,
    autoplay: bool,
) -> Result<exclusive::ExclusiveLoadInfo, String> {
    tauri::async_runtime::spawn_blocking(move || exclusive::load(path, start_secs, autoplay))
        .await
        .map_err(|_| "独占音频任务异常".to_string())?
}

#[tauri::command]
async fn exclusive_play() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(exclusive::play)
        .await
        .map_err(|_| "独占音频任务异常".to_string())?
}

#[tauri::command]
fn exclusive_pause() {
    exclusive::pause();
}

#[tauri::command]
fn exclusive_seek(secs: f64) {
    exclusive::seek(secs);
}

#[tauri::command]
fn exclusive_set_volume(volume: f32, muted: bool) {
    exclusive::set_volume(volume, muted);
}

#[tauri::command]
fn exclusive_stop() {
    exclusive::stop();
}

#[tauri::command]
fn exclusive_state() -> exclusive::ExclusiveStateSnapshot {
    exclusive::state()
}

#[tauri::command]
fn exclusive_set_options(gapless: bool, soft_fade: bool) {
    exclusive::set_options(gapless, soft_fade);
}

#[tauri::command]
fn exclusive_preload_next(path: Option<String>) {
    exclusive::preload_next(path);
}

#[tauri::command]
fn window_close(win: WebviewWindow) {
    exclusive::stop();
    let _ = win.close();
}

fn main() {
    let port = server::start();

    tauri::Builder::default()
        .manage(AppState { port })
        .invoke_handler(tauri::generate_handler![
            server_port,
            pick_folder,
            set_library_root,
            scan_library,
            read_track_lyrics,
            translate_lyrics,
            exclusive_load,
            exclusive_play,
            exclusive_pause,
            exclusive_seek,
            exclusive_set_volume,
            exclusive_stop,
            exclusive_state,
            exclusive_set_options,
            exclusive_preload_next,
            window_min,
            window_toggle_max,
            window_is_maximized,
            window_start_dragging,
            window_close
        ])
        .setup(|app| {
            exclusive::init(app.handle().clone());

            let resource_dir = app.path().resource_dir().ok();
            let covers_dir = app.path().app_data_dir().ok().map(|dir| dir.join("covers"));

            // 打包后从资源目录加载 BASS；开发时用项目里的 bass/x64
            let dev_bass = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../bass/x64");
            if let Some(dir) = resource_dir {
                let bundled = dir.join("bass");
                if bundled.exists() {
                    bass::init(&bundled);
                } else {
                    bass::init(&dev_bass);
                }
            } else {
                bass::init(&dev_bass);
            }

            if let Some(dir) = covers_dir {
                let _ = std::fs::create_dir_all(&dir);
                server::set_covers_dir(dir.clone());
                scan::set_covers_dir(dir);
            }

            Ok(())
        })
        .on_window_event(|_window, event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed) {
                exclusive::stop();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
