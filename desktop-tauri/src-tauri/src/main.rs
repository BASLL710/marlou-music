#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod artists;
mod bass;
mod exclusive;
mod scan;
mod server;

use std::path::Path;
use std::sync::Mutex;

use tauri::{Emitter, Manager, State, WebviewWindow};

// Serialize the native picker and scans without blocking the WebView's thread.
static LIBRARY_JOB: Mutex<()> = Mutex::new(());

#[tauri::command]
fn server_info(state: State<'_, server::MediaServerInfo>) -> server::MediaServerInfo {
    state.inner().clone()
}

#[tauri::command]
async fn pick_folder() -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(|| -> Result<Option<String>, String> {
        let _job = LIBRARY_JOB
            .try_lock()
            .map_err(|_| "已有曲库操作正在进行".to_string())?;
        let selection = rfd::FileDialog::new()
            .set_title("选择音乐文件夹")
            .pick_folder();
        selection.map(server::record_picker_selection).transpose()
    })
    .await
    .map_err(|_| "无法打开系统文件夹选择器".to_string())?
}

#[tauri::command]
async fn read_track_lyrics(path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (audio, lrc) = server::resolve_track_and_lyrics(Path::new(&path))
            .ok_or_else(|| "这首歌不在已授权的曲库中，或文件已不可用".to_string())?;
        Ok(scan::read_lyrics_for_file(&audio, lrc.as_deref()))
    })
    .await
    .map_err(|_| "读取歌词的任务异常".to_string())?
}

#[tauri::command]
fn get_library_root() -> Option<String> {
    server::selected_library_root()
}

#[tauri::command]
fn set_library_root(root: String) -> Result<(), String> {
    // Legacy WebView callers may verify the saved path, but cannot grant a new one.
    server::verify_library_root(&root)
}

#[tauri::command]
async fn scan_library(app: tauri::AppHandle, root: String) -> Result<scan::ScanResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _job = LIBRARY_JOB
            .try_lock()
            .map_err(|_| "已有曲库操作正在进行".to_string())?;
        let selection = server::begin_library_scan(&root)?;
        let mut result = scan::scan_with_progress(selection.root(), |done, total| {
            let _ = app.emit(
                "scan-progress",
                serde_json::json!({ "done": done, "total": total }),
            );
        })?;
        // Failed scans never change the active library or the persisted grant.
        server::finish_library_scan(selection)?;
        result.save_index();
        Ok(result)
    })
    .await
    .map_err(|_| "扫描曲库的任务异常，已保留之前的曲库".to_string())?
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
    load_id: u64,
) -> Result<exclusive::ExclusiveLoadInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let track = server::resolve_track(Path::new(&path))
            .ok_or_else(|| "这首歌不在已授权的曲库中，或文件已不可用".to_string())?;
        let path = server::decoder_path(&track)?;
        exclusive::load(path, start_secs, autoplay, load_id)
    })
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
async fn exclusive_pause() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(exclusive::pause)
        .await
        .map_err(|_| "独占音频任务异常".to_string())?
}

#[tauri::command]
async fn exclusive_seek(secs: f64) -> Result<f64, String> {
    tauri::async_runtime::spawn_blocking(move || exclusive::seek(secs))
        .await
        .map_err(|_| "独占音频任务异常".to_string())?
}

#[tauri::command]
fn exclusive_set_volume(volume: f32, muted: bool) {
    exclusive::set_volume(volume, muted);
}

#[tauri::command]
async fn exclusive_stop() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(exclusive::stop)
        .await
        .map_err(|_| "独占音频任务异常".to_string())?
}

#[tauri::command]
fn exclusive_state() -> exclusive::ExclusiveStateSnapshot {
    exclusive::state()
}

#[tauri::command]
fn window_close(win: WebviewWindow) {
    exclusive::request_stop();
    let _ = win.close();
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            server_info,
            pick_folder,
            get_library_root,
            set_library_root,
            scan_library,
            read_track_lyrics,
            exclusive_load,
            exclusive_play,
            exclusive_pause,
            exclusive_seek,
            exclusive_set_volume,
            exclusive_stop,
            exclusive_state,
            window_min,
            window_toggle_max,
            window_is_maximized,
            window_start_dragging,
            window_close
        ])
        .setup(|app| {
            let dev_origin = if tauri::is_dev() {
                app.config()
                    .build
                    .dev_url
                    .as_ref()
                    .filter(|url| {
                        matches!(url.scheme(), "http" | "https")
                            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                    })
                    .map(|url| url.origin().ascii_serialization())
            } else {
                None
            };
            app.manage(server::start(dev_origin)?);
            exclusive::init(app.handle().clone());

            let resource_dir = app.path().resource_dir().ok();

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

            if let Ok(app_data_dir) = app.path().app_data_dir() {
                if let Err(err) = server::restore_library_selection(&app_data_dir) {
                    eprintln!("[library] 无法恢复上次授权的曲库：{err}");
                }
                scan::set_index_path(app_data_dir.join("library-index-v1.json"));
                let dir = app_data_dir.join("covers");
                if let Ok(dir) =
                    std::fs::create_dir_all(&dir).and_then(|_| std::fs::canonicalize(&dir))
                {
                    server::set_covers_dir(dir.clone());
                    scan::set_covers_dir(dir);
                }
            }

            Ok(())
        })
        .on_window_event(|_window, event| {
            if matches!(
                event,
                tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed
            ) {
                exclusive::request_stop();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
