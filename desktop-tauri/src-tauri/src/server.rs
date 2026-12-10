use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;

use image::imageops::FilterType;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::artists;
use crate::bass;
use crate::scan;

static COVERS_DIR: OnceLock<PathBuf> = OnceLock::new();
static DEV_ORIGIN: OnceLock<String> = OnceLock::new();
static LIBRARY_ROOTS: Mutex<LibraryRoots> = Mutex::new(LibraryRoots {
    storage: None,
    active: None,
    pending: None,
});
static PCM_INFO_CACHE: OnceLock<Mutex<HashMap<String, (u32, u16)>>> = OnceLock::new();

fn pcm_info_cache() -> &'static Mutex<HashMap<String, (u32, u16)>> {
    PCM_INFO_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone, Deserialize, Serialize)]
struct LibraryRoot {
    display: String,
    canonical: PathBuf,
}

struct LibraryRoots {
    storage: Option<PathBuf>,
    active: Option<LibraryRoot>,
    pending: Option<LibraryRoot>,
}

pub struct NativeLibraryScan {
    selection: LibraryRoot,
    new_selection: bool,
}

impl NativeLibraryScan {
    pub fn root(&self) -> &Path {
        &self.selection.canonical
    }
}

fn library_roots() -> Result<std::sync::MutexGuard<'static, LibraryRoots>, String> {
    LIBRARY_ROOTS
        .lock()
        .map_err(|_| "无法访问曲库授权状态".to_string())
}

fn library_root_on_disk(file: &Path) -> io::Result<Option<LibraryRoot>> {
    let mut file = match File::open(file) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    (&mut file).take(128 * 1024).read_to_end(&mut bytes)?;
    let root: LibraryRoot = serde_json::from_slice(&bytes)?;
    if !Path::new(&root.display).is_absolute() || !root.canonical.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "无效的曲库路径"));
    }
    Ok(Some(root))
}

pub fn restore_library_selection(app_data: &Path) -> Result<(), String> {
    let storage = app_data.join("native-library-root-v1.json");
    let saved = library_root_on_disk(&storage);
    let mut roots = library_roots()?;
    roots.storage = Some(storage);
    roots.active = None;
    roots.pending = None;
    // Keep the native grant if a previously selected drive is temporarily offline.
    // Unlike web storage, this file is written only after a native picker selection.
    roots.active = saved.map_err(|err| err.to_string())?;
    Ok(())
}

fn existing_directory(path: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    if !fs::metadata(&canonical)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "不是文件夹"));
    }
    Ok(canonical)
}

fn library_dir_error(err: io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => "找不到曲库文件夹，请确认磁盘或网络共享已连接".to_string(),
        io::ErrorKind::PermissionDenied => "当前没有读取曲库文件夹的权限".to_string(),
        _ => format!("无法打开曲库文件夹：{err}"),
    }
}

pub fn record_picker_selection(path: PathBuf) -> Result<String, String> {
    if !path.is_absolute() {
        return Err("系统没有返回完整的曲库路径".to_string());
    }
    let display = path
        .to_str()
        .ok_or("曲库路径包含无法显示的字符")?
        .to_owned();
    let canonical = existing_directory(&path).map_err(library_dir_error)?;
    library_roots()?.pending = Some(LibraryRoot {
        display: display.clone(),
        canonical,
    });
    Ok(display)
}

pub fn selected_library_root() -> Option<String> {
    library_roots()
        .ok()?
        .active
        .as_ref()
        .map(|root| root.display.clone())
}

pub fn verify_library_root(path: &str) -> Result<(), String> {
    if selected_library_root().as_deref() == Some(path) {
        Ok(())
    } else {
        Err("请先使用系统文件夹选择器授权曲库".to_string())
    }
}

fn validate_selection(selection: &LibraryRoot) -> Result<(), String> {
    let current = existing_directory(Path::new(&selection.display)).map_err(library_dir_error)?;
    if current == selection.canonical {
        Ok(())
    } else {
        Err("上次选中的曲库已指向其他位置，请重新选择文件夹".to_string())
    }
}

pub fn begin_library_scan(display: &str) -> Result<NativeLibraryScan, String> {
    let job = {
        let mut roots = library_roots()?;
        if roots
            .pending
            .as_ref()
            .is_some_and(|root| root.display == display)
        {
            NativeLibraryScan {
                selection: roots.pending.take().unwrap(),
                new_selection: true,
            }
        } else if let Some(selection) = roots.active.as_ref().filter(|root| root.display == display)
        {
            NativeLibraryScan {
                selection: selection.clone(),
                new_selection: false,
            }
        } else {
            return Err("请先使用系统文件夹选择器授权曲库".to_string());
        }
    };
    validate_selection(&job.selection)?;
    Ok(job)
}

pub fn finish_library_scan(job: NativeLibraryScan) -> Result<(), String> {
    validate_selection(&job.selection)?;
    if job.new_selection {
        let mut roots = library_roots()?;
        let storage = roots.storage.as_ref().ok_or("无法打开曲库授权设置目录")?;
        let bytes = serde_json::to_vec(&job.selection).map_err(|err| err.to_string())?;
        scan::replace_file_atomic(storage, &bytes)
            .map_err(|err| format!("无法保存新曲库的授权，已保留之前的曲库：{err}"))?;
        roots.active = Some(job.selection);
    }
    Ok(())
}

pub fn set_covers_dir(dir: PathBuf) {
    let _ = COVERS_DIR.set(dir);
}

fn is_allowed_origin(origin: &str) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    o == "http://tauri.localhost"
        || o == "https://tauri.localhost"
        || o == "tauri://localhost"
        || DEV_ORIGIN.get().is_some_and(|origin| origin == &o)
}

fn append_cors_headers(request: &Request, headers: &mut Vec<Header>) {
    // 必须返回 Vary: Origin，防止 WebView2 把无 Origin 的普通 <img> 缓存错用到 fetch/canvas 的 CORS 请求上
    headers.push(Header::from_bytes(&b"Vary"[..], &b"Origin"[..]).unwrap());
    match header_string(request, "Origin") {
        Some(origin) if is_allowed_origin(&origin) => {
            if let Ok(h) =
                Header::from_bytes(&b"Access-Control-Allow-Origin"[..], origin.as_bytes())
            {
                headers.push(h);
            }
        }
        None => {
            headers.push(
                Header::from_bytes(
                    &b"Access-Control-Allow-Origin"[..],
                    &b"http://tauri.localhost"[..],
                )
                .unwrap(),
            );
        }
        Some(_) => {}
    }
}

fn active_root() -> Option<LibraryRoot> {
    library_roots().ok()?.active.clone()
}

pub fn inspect_file_within(root: &Path, path: &Path) -> io::Result<(PathBuf, fs::Metadata)> {
    if !path.is_absolute()
        || !path.starts_with(root)
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        // Relative or out-of-scope paths are never resolved for media requests.
        // A native display path (e.g. C:\Music) is normalized by its caller first.
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "文件不在指定目录内",
        ));
    }
    let canonical = fs::canonicalize(path)?;
    if !canonical.starts_with(root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "文件不在指定目录内",
        ));
    }
    let metadata = fs::metadata(&canonical)?;
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "不是普通文件"));
    }
    Ok((canonical, metadata))
}

pub fn resolve_file_within(root: &Path, path: &Path) -> io::Result<PathBuf> {
    inspect_file_within(root, path).map(|(canonical, _)| canonical)
}

fn resolve_library_file(path: &Path, audio_only: bool, root: &LibraryRoot) -> Option<PathBuf> {
    let canonical_input = if path.starts_with(&root.canonical) {
        path.to_path_buf()
    } else {
        let relative = path.strip_prefix(Path::new(&root.display)).ok()?;
        root.canonical.join(relative)
    };
    let file = resolve_file_within(&root.canonical, &canonical_input).ok()?;
    if scan::is_audio(&file) || (!audio_only && scan::is_image(&file)) {
        Some(file)
    } else {
        None
    }
}

pub fn resolve_track(path: &Path) -> Option<PathBuf> {
    resolve_library_file(path, true, &active_root()?)
}

pub fn resolve_track_and_lyrics(path: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let root = active_root()?;
    let track = resolve_library_file(path, true, &root)?;
    let lyric = resolve_file_within(&root.canonical, &track.with_extension("lrc"))
        .ok()
        .filter(|candidate| {
            candidate
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lrc"))
        });
    Some((track, lyric))
}

// Some BASS plugins require conventional Windows paths. Never rewrite a path
// if Win32 would resolve the result to a different file; keep UNC paths valid.
pub fn decoder_path(path: &Path) -> Result<String, String> {
    let native = path.to_str().ok_or("音乐文件路径包含无法显示的字符")?;
    #[cfg(windows)]
    if let Some(short) = native.strip_prefix(r"\\?\") {
        let simple = match short.strip_prefix("UNC\\") {
            Some(unc) => format!(r"\\{unc}"),
            None => short.to_string(),
        };
        let simple_path = Path::new(&simple);
        if simple_path.is_absolute() && fs::canonicalize(simple_path).ok().as_deref() == Some(path)
        {
            return Ok(simple);
        }
    }
    Ok(native.to_string())
}

#[derive(Clone, Serialize)]
pub struct MediaServerInfo {
    pub port: u16,
    pub token: String,
}

fn matches_capability(expected: &str, received: &str) -> bool {
    expected.len() == received.len()
        && expected
            .bytes()
            .zip(received.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

pub fn start(dev_origin: Option<String>) -> io::Result<MediaServerInfo> {
    if let Some(origin) = dev_origin {
        let _ = DEV_ORIGIN.set(origin);
    }
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|err| io::Error::other(err.to_string()))?;
    let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let server = Server::http("127.0.0.1:0").map_err(io::Error::other)?;
    let port = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| io::Error::other("无法取得媒体服务端口"))?
        .port();

    eprintln!("[server] listening on 127.0.0.1:{port}");

    let capability = token.clone();
    thread::spawn(move || {
        for request in server.incoming_requests() {
            let authorized = query_param(request.url(), "token")
                .is_some_and(|candidate| matches_capability(&capability, &candidate));
            let origin = header_string(&request, "Origin");
            if !authorized
                || origin
                    .as_deref()
                    .is_some_and(|value| !is_allowed_origin(value))
            {
                let _ = request.respond(Response::empty(StatusCode(403)));
                continue;
            }
            if !matches!(request.method(), Method::Get | Method::Head) {
                let _ = request.respond(Response::empty(StatusCode(405)));
                continue;
            }
            // 每个请求单独开线程：APE/DSD 的 PCM 流会长时间占用连接，
            // 不能把封面和别的播放请求一起堵住
            thread::spawn(move || {
                if let Err(err) = handle(request) {
                    eprintln!("[server] {err}");
                }
            });
        }
    });

    Ok(MediaServerInfo { port, token })
}

fn handle(request: Request) -> io::Result<()> {
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("").to_string();

    match path.as_str() {
        "/media" => serve_file(request, &url),
        "/cover" => serve_cover(request, &url),
        "/artist" => serve_artist(request, &url),
        "/pcm" => serve_pcm(request, &url),
        _ => request.respond(Response::empty(StatusCode(404))),
    }
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split('?').nth(1)?;
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        if parts.next() == Some(key) {
            let value = parts.next().unwrap_or("");
            return Some(percent_decode_str(value).decode_utf8_lossy().to_string());
        }
    }
    None
}

fn header_string(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|header| header.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|header| header.value.as_str().to_string())
}

fn parse_range(value: &str, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let spec = value.trim().strip_prefix("bytes=")?;
    let (start_text, end_text) = spec.split_once('-')?;
    let last = size - 1;

    let (start, end) = if start_text.trim().is_empty() {
        // bytes=-N：最后 N 个字节
        let suffix = end_text.trim().parse::<u64>().ok()?;
        if suffix == 0 {
            return None;
        }
        (size.saturating_sub(suffix), last)
    } else {
        let start = start_text.trim().parse::<u64>().ok()?;
        let end = if end_text.trim().is_empty() {
            last
        } else {
            end_text.trim().parse::<u64>().ok()?.min(last)
        };
        (start, end)
    };

    if start > end || start > last {
        None
    } else {
        Some((start, end))
    }
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "ape" => "audio/x-ape",
        "dsf" => "audio/x-dsf",
        "dff" => "audio/x-dff",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => "application/octet-stream",
    }
}

struct RangeReader {
    file: File,
    remaining: u64,
}

impl Read for RangeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let max = buf.len().min(self.remaining as usize);
        let read = self.file.read(&mut buf[..max])?;
        self.remaining = self.remaining.saturating_sub(read as u64);
        Ok(read)
    }
}

fn parse_thumb_width(url: &str) -> Option<u32> {
    query_param(url, "w")
        .and_then(|v| v.parse::<u32>().ok())
        .map(|w| w.clamp(64, 1200))
}

fn thumb_cache_path(source: &Path, width: u32) -> Option<PathBuf> {
    let covers_root = COVERS_DIR.get()?;
    let dir = covers_root.join("thumbs");
    fs::create_dir_all(&dir).ok()?;
    let dir = fs::canonicalize(dir).ok()?;
    if !dir.starts_with(covers_root) {
        return None;
    }
    let meta = fs::metadata(source).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let created = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());

    let mut hasher = DefaultHasher::new();
    source.to_string_lossy().hash(&mut hasher);
    meta.len().hash(&mut hasher);
    mtime.hash(&mut hasher);
    created.hash(&mut hasher);
    width.hash(&mut hasher);
    Some(dir.join(format!("{:016x}_{width}.jpg", hasher.finish())))
}

/* 生成或读取封面缩略图：避免把 3~10MB 超高分辨率原图直接塞给 200px 卡片导致 WebView2 显存爆表卡死 */
fn serve_resized_image(request: Request, source: &Path, width: u32) -> io::Result<()> {
    let cache_path = thumb_cache_path(source, width);
    if let Some(ref cp) = cache_path {
        if let Some(cached) = COVERS_DIR
            .get()
            .and_then(|root| resolve_file_within(root, cp).ok())
            .and_then(|file| fs::read(file).ok())
        {
            let len = cached.len();
            let mut headers = vec![
                Header::from_bytes(&b"Content-Type"[..], &b"image/jpeg"[..]).unwrap(),
                Header::from_bytes(
                    &b"Cache-Control"[..],
                    &b"public, max-age=604800, immutable"[..],
                )
                .unwrap(),
            ];
            append_cors_headers(&request, &mut headers);
            return request.respond(Response::new(
                StatusCode(200),
                headers,
                io::Cursor::new(cached),
                Some(len),
                None,
            ));
        }
    }

    let raw = match fs::read(source) {
        Ok(data) => data,
        Err(_) => return request.respond(Response::empty(StatusCode(404))),
    };

    // 已经很小的图直接返回，省去解码重编码
    if raw.len() <= 120 * 1024 {
        let len = raw.len();
        let mut headers = vec![
            Header::from_bytes(&b"Content-Type"[..], mime_for(source).as_bytes()).unwrap(),
            Header::from_bytes(
                &b"Cache-Control"[..],
                &b"public, max-age=604800, immutable"[..],
            )
            .unwrap(),
        ];
        append_cors_headers(&request, &mut headers);
        return request.respond(Response::new(
            StatusCode(200),
            headers,
            io::Cursor::new(raw),
            Some(len),
            None,
        ));
    }

    let resized_bytes = image::load_from_memory(&raw).ok().and_then(|img| {
        let thumb = if img.width() > width || img.height() > width {
            img.resize(width, width, FilterType::Triangle)
        } else {
            img
        };
        let mut out = Vec::with_capacity(32 * 1024);
        let rgb = thumb.to_rgb8();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
        enc.encode_image(&rgb).ok()?;
        Some(out)
    });

    if let Some(bytes) = resized_bytes {
        if let Some(ref cp) = cache_path {
            let _ = scan::write_file_atomic(cp, &bytes);
        }
        let len = bytes.len();
        let mut headers = vec![
            Header::from_bytes(&b"Content-Type"[..], &b"image/jpeg"[..]).unwrap(),
            Header::from_bytes(
                &b"Cache-Control"[..],
                &b"public, max-age=604800, immutable"[..],
            )
            .unwrap(),
        ];
        append_cors_headers(&request, &mut headers);
        return request.respond(Response::new(
            StatusCode(200),
            headers,
            io::Cursor::new(bytes),
            Some(len),
            None,
        ));
    }

    // 解码失败兜底返回原图
    let len = raw.len();
    let mut headers = vec![
        Header::from_bytes(&b"Content-Type"[..], mime_for(source).as_bytes()).unwrap(),
        Header::from_bytes(&b"Cache-Control"[..], &b"public, max-age=86400"[..]).unwrap(),
    ];
    append_cors_headers(&request, &mut headers);
    request.respond(Response::new(
        StatusCode(200),
        headers,
        io::Cursor::new(raw),
        Some(len),
        None,
    ))
}

fn serve_file(request: Request, url: &str) -> io::Result<()> {
    let path = match query_param(url, "path") {
        Some(value) => value,
        None => return request.respond(Response::empty(StatusCode(404))),
    };

    let file_path =
        match active_root().and_then(|root| resolve_library_file(Path::new(&path), false, &root)) {
            Some(p) => p,
            None => return request.respond(Response::empty(StatusCode(403))),
        };
    if let Some(width) = parse_thumb_width(url) {
        if mime_for(&file_path).starts_with("image/") {
            return serve_resized_image(request, &file_path, width);
        }
    }
    let meta = match fs::metadata(&file_path) {
        Ok(meta) => meta,
        Err(_) => return request.respond(Response::empty(StatusCode(404))),
    };
    let size = meta.len();
    let is_head = matches!(request.method(), Method::Head);

    let mime = mime_for(&file_path);
    if size == 0 {
        let mut headers = vec![
            Header::from_bytes(&b"Content-Type"[..], mime.as_bytes()).unwrap(),
            Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..]).unwrap(),
        ];
        append_cors_headers(&request, &mut headers);
        return request.respond(Response::new(
            StatusCode(200),
            headers,
            io::empty(),
            Some(0),
            None,
        ));
    }

    let range_header = header_string(&request, "Range");
    let (start, end, partial) = match range_header.as_deref() {
        Some(value) => match parse_range(value, size) {
            Some((start, end)) => (start, end, true),
            None => {
                let headers = vec![Header::from_bytes(
                    &b"Content-Range"[..],
                    format!("bytes */{size}").as_bytes(),
                )
                .unwrap()];
                return request.respond(Response::new(
                    StatusCode(416),
                    headers,
                    io::empty(),
                    Some(0),
                    None,
                ));
            }
        },
        None => (0, size - 1, false),
    };

    let length = end.saturating_sub(start) + 1;
    let mut headers = vec![
        Header::from_bytes(&b"Content-Type"[..], mime.as_bytes()).unwrap(),
        Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..]).unwrap(),
    ];
    append_cors_headers(&request, &mut headers);
    if mime.starts_with("image/") {
        headers.push(
            Header::from_bytes(&b"Cache-Control"[..], &b"public, max-age=86400"[..]).unwrap(),
        );
    }
    if partial {
        headers.push(
            Header::from_bytes(
                &b"Content-Range"[..],
                format!("bytes {start}-{end}/{size}").as_bytes(),
            )
            .unwrap(),
        );
    }

    let status = if partial {
        StatusCode(206)
    } else {
        StatusCode(200)
    };
    if is_head {
        return request.respond(Response::new(
            status,
            headers,
            io::empty(),
            Some(length as usize),
            None,
        ));
    }

    let mut file = match File::open(&file_path) {
        Ok(file) => file,
        Err(_) => return request.respond(Response::empty(StatusCode(404))),
    };
    file.seek(SeekFrom::Start(start))?;

    let reader = RangeReader {
        file,
        remaining: length,
    };

    request.respond(Response::new(
        status,
        headers,
        reader,
        Some(length as usize),
        None,
    ))
}

fn serve_cover(request: Request, url: &str) -> io::Result<()> {
    let root = match active_root() {
        Some(root) => root,
        None => return request.respond(Response::empty(StatusCode(403))),
    };
    let key = match query_param(url, "key") {
        Some(value) => value,
        None => return request.respond(Response::empty(StatusCode(404))),
    };

    let dir = match scan::embedded_cover_cache(&root.canonical, false) {
        Some(dir) => dir,
        None => return request.respond(Response::empty(StatusCode(404))),
    };

    if !scan::is_cover_key(&key) {
        return request.respond(Response::empty(StatusCode(404)));
    }
    let file_path = match resolve_file_within(&dir, &dir.join(&key)) {
        Ok(path) if scan::is_image(&path) => path,
        _ => return request.respond(Response::empty(StatusCode(404))),
    };
    if let Some(width) = parse_thumb_width(url) {
        return serve_resized_image(request, &file_path, width);
    }

    let data = match fs::read(&file_path) {
        Ok(data) => data,
        Err(_) => return request.respond(Response::empty(StatusCode(404))),
    };
    let length = data.len();

    let mut headers = vec![
        Header::from_bytes(&b"Content-Type"[..], mime_for(&file_path).as_bytes()).unwrap(),
        Header::from_bytes(
            &b"Cache-Control"[..],
            &b"public, max-age=604800, immutable"[..],
        )
        .unwrap(),
    ];
    append_cors_headers(&request, &mut headers);

    request.respond(Response::new(
        StatusCode(200),
        headers,
        io::Cursor::new(data),
        Some(length),
        None,
    ))
}

/* 在线歌手头像：首次请求会查网易云并缓存，之后直接读本地文件 */
fn serve_artist(request: Request, url: &str) -> io::Result<()> {
    let name = match query_param(url, "name") {
        Some(value) => value,
        None => return request.respond(Response::empty(StatusCode(404))),
    };

    let dir = match COVERS_DIR.get() {
        Some(dir) => dir,
        None => return request.respond(Response::empty(StatusCode(404))),
    };

    let file_path = match artists::image_for(&name, dir)
        .and_then(|path| resolve_file_within(dir, &path).ok())
        .filter(|path| scan::is_image(path))
    {
        Some(path) => path,
        None => {
            let mut headers =
                vec![
                    Header::from_bytes(&b"Cache-Control"[..], &b"public, max-age=600"[..]).unwrap(),
                ];
            append_cors_headers(&request, &mut headers);
            return request.respond(Response::new(
                StatusCode(404),
                headers,
                io::empty(),
                Some(0),
                None,
            ));
        }
    };

    let data = match fs::read(&file_path) {
        Ok(data) => data,
        Err(_) => return request.respond(Response::empty(StatusCode(404))),
    };
    let length = data.len();

    let mut headers = vec![
        Header::from_bytes(&b"Content-Type"[..], mime_for(&file_path).as_bytes()).unwrap(),
        Header::from_bytes(&b"Cache-Control"[..], &b"public, max-age=604800"[..]).unwrap(),
    ];
    append_cors_headers(&request, &mut headers);

    request.respond(Response::new(
        StatusCode(200),
        headers,
        io::Cursor::new(data),
        Some(length),
        None,
    ))
}

fn make_wav_header(rate: u32, chans: u16, data_size: u32) -> Vec<u8> {
    let mut header = Vec::with_capacity(44);
    let byte_rate = rate * chans as u32 * 2;

    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(36 + data_size).to_le_bytes());
    header.extend_from_slice(b"WAVE");
    header.extend_from_slice(b"fmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&chans.to_le_bytes());
    header.extend_from_slice(&rate.to_le_bytes());
    header.extend_from_slice(&byte_rate.to_le_bytes());
    header.extend_from_slice(&(chans * 2).to_le_bytes());
    header.extend_from_slice(&16u16.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data_size.to_le_bytes());
    header
}

struct PcmBody {
    header: Vec<u8>,
    header_pos: usize,
    stream: bass::PcmStream,
    remaining: u64,
}

impl Read for PcmBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }

        if self.header_pos < self.header.len() {
            let available = &self.header[self.header_pos..];
            let count = available.len().min(buf.len());
            buf[..count].copy_from_slice(&available[..count]);
            self.header_pos += count;
            self.remaining = self.remaining.saturating_sub(count as u64);
            return Ok(count);
        }

        // 按声明的长度封顶：BASS 到结尾有时还会继续吐数据
        let max = buf.len().min(self.remaining as usize);
        let read = self.stream.read(&mut buf[..max])?;
        self.remaining = self.remaining.saturating_sub(read as u64);
        Ok(read)
    }
}

fn serve_pcm(request: Request, url: &str) -> io::Result<()> {
    let path = match query_param(url, "path") {
        Some(value) => value,
        None => return request.respond(Response::empty(StatusCode(404))),
    };
    let allowed_path = match resolve_track(Path::new(&path)) {
        Some(p) => p,
        None => return request.respond(Response::empty(StatusCode(403))),
    };
    let path = match decoder_path(&allowed_path) {
        Ok(path) => path,
        Err(_) => return request.respond(Response::empty(StatusCode(404))),
    };

    let mut duration = query_param(url, "dur")
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(0.0);

    if duration <= 0.0 {
        duration = bass::duration(&path);
    }
    if duration <= 0.0 {
        return request.respond(Response::empty(StatusCode(404)));
    }

    // 缓存已探测过的采样率/声道，拖动进度条 Range 请求时不必重复打开两次 BASS 流
    let cached_info = pcm_info_cache()
        .lock()
        .ok()
        .and_then(|map| map.get(&path).copied());

    let (rate, chans, mut reusable_stream) = if let Some((r, c)) = cached_info {
        (r, c, None)
    } else {
        let probe = match bass::PcmStream::open(&path, 0.0) {
            Some(stream) => stream,
            None => return request.respond(Response::empty(StatusCode(404))),
        };
        let r = probe.freq;
        let c = probe.chans.min(2).max(1) as u16;
        if let Ok(mut map) = pcm_info_cache().lock() {
            if map.len() > 256 {
                map.clear();
            }
            map.insert(path.clone(), (r, c));
        }
        (r, c, Some(probe))
    };

    let frame_bytes = u64::from(chans) * 2;
    let bytes_per_sec = u64::from(rate) * frame_bytes;
    let data_size = ((duration * f64::from(rate)).round() as u64).saturating_mul(frame_bytes);
    let Ok(wav_data_size) = u32::try_from(data_size) else {
        return request.respond(Response::empty(StatusCode(422)));
    };
    if wav_data_size > u32::MAX - 36 {
        return request.respond(Response::empty(StatusCode(422)));
    }
    let total = 44 + data_size;

    let range_header = header_string(&request, "Range");
    let (start, end, partial) = match range_header.as_deref() {
        Some(value) => match parse_range(value, total) {
            Some((start, end)) => (start, end, true),
            None => {
                let headers = vec![Header::from_bytes(
                    &b"Content-Range"[..],
                    format!("bytes */{total}").as_bytes(),
                )
                .unwrap()];
                return request.respond(Response::new(
                    StatusCode(416),
                    headers,
                    io::empty(),
                    Some(0),
                    None,
                ));
            }
        },
        None => (0, total.saturating_sub(1), false),
    };

    let offset_seconds = if start > 44 {
        (start - 44) as f64 / bytes_per_sec as f64
    } else {
        0.0
    };

    let stream = if offset_seconds <= 0.05 {
        match reusable_stream
            .take()
            .or_else(|| bass::PcmStream::open(&path, 0.0))
        {
            Some(stream) => stream,
            None => return request.respond(Response::empty(StatusCode(404))),
        }
    } else {
        drop(reusable_stream);
        match bass::PcmStream::open(&path, offset_seconds) {
            Some(stream) => stream,
            None => return request.respond(Response::empty(StatusCode(404))),
        }
    };

    let header = if start < 44 {
        let full = make_wav_header(rate, chans, wav_data_size);
        let from = start as usize;
        let to = (44u64.min(end + 1)) as usize;
        full[from..to].to_vec()
    } else {
        Vec::new()
    };

    let length = end.saturating_sub(start) + 1;
    let mut headers = vec![
        Header::from_bytes(&b"Content-Type"[..], &b"audio/wav"[..]).unwrap(),
        Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..]).unwrap(),
    ];
    append_cors_headers(&request, &mut headers);
    if partial {
        headers.push(
            Header::from_bytes(
                &b"Content-Range"[..],
                format!("bytes {start}-{end}/{total}").as_bytes(),
            )
            .unwrap(),
        );
    }

    let body = PcmBody {
        header,
        header_pos: 0,
        stream,
        remaining: length,
    };

    let status = if partial {
        StatusCode(206)
    } else {
        StatusCode(200)
    };
    request.respond(Response::new(
        status,
        headers,
        body,
        Some(length as usize),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_only_completed_native_selections_and_handles_offline_drive() {
        let path = std::env::temp_dir().join(format!("marlou-auth-test-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let path = fs::canonicalize(path).unwrap();
        let app_data = path.join("app-data");
        let selection = path.join("Music A");
        let candidate = path.join("Music B");
        fs::create_dir(&selection).unwrap();
        fs::create_dir(&candidate).unwrap();
        restore_library_selection(&app_data).unwrap();
        assert!(selected_library_root().is_none());
        assert!(verify_library_root(selection.to_str().unwrap()).is_err());

        let selected = record_picker_selection(selection.clone()).unwrap();
        let scan = begin_library_scan(&selected).unwrap();
        assert!(selected_library_root().is_none());
        finish_library_scan(scan).unwrap();
        assert_eq!(selected_library_root().as_deref(), Some(selected.as_str()));
        verify_library_root(&selected).unwrap();

        let mp3 = selection.join("test.mp3");
        let lrc = selection.join("test.lrc");
        fs::write(&mp3, "sample audio path").unwrap();
        fs::write(&lrc, "[00:00.00]Hello").unwrap();
        let (authorized, lyric_path) = resolve_track_and_lyrics(&mp3).unwrap();
        assert_eq!(authorized, mp3);
        assert_eq!(lyric_path.as_deref(), Some(lrc.as_path()));

        let new_root = record_picker_selection(candidate.clone()).unwrap();
        let failed_scan = begin_library_scan(&new_root).unwrap();
        assert_eq!(failed_scan.root(), candidate);
        // The caller abandons it on scan failure, before the native grant commit.
        drop(failed_scan);
        restore_library_selection(&app_data).unwrap();
        assert_eq!(selected_library_root().as_deref(), Some(selected.as_str()));

        let offline = path.join("offline");
        fs::rename(&selection, &offline).unwrap();
        restore_library_selection(&app_data).unwrap();
        assert_eq!(selected_library_root().as_deref(), Some(selected.as_str()));
        assert!(begin_library_scan(&selected).is_err());
        fs::rename(&offline, &selection).unwrap();
        assert!(begin_library_scan(&selected).is_ok());

        let next = record_picker_selection(candidate).unwrap();
        finish_library_scan(begin_library_scan(&next).unwrap()).unwrap();
        restore_library_selection(&app_data).unwrap();
        assert_eq!(selected_library_root().as_deref(), Some(next.as_str()));
        restore_library_selection(&path.join("clean-app-data")).unwrap();
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn preserves_normal_media_range_positions() {
        assert_eq!(parse_range("bytes=80-99", 200), Some((80, 99)));
        assert_eq!(parse_range("bytes=180-", 200), Some((180, 199)));
        assert_eq!(parse_range("bytes=-10", 200), Some((190, 199)));
    }
}
