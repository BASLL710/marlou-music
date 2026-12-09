#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod artists;
mod bass;
mod scan;
mod server;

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
async fn scan_library(app: tauri::AppHandle, root: String) -> Vec<scan::Track> {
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
fn window_close(win: WebviewWindow) {
    let _ = win.close();
}

fn main() {
    let port = server::start();

    tauri::Builder::default()
        .manage(AppState { port })
        .invoke_handler(tauri::generate_handler![
            server_port,
            pick_folder,
            scan_library,
            read_track_lyrics,
            window_min,
            window_toggle_max,
            window_is_maximized,
            window_start_dragging,
            window_close
        ])
        .setup(|app| {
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
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
