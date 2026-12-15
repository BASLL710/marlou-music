use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

use image::imageops::FilterType;
use percent_encoding::percent_decode_str;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::artists;
use crate::bass;
use crate::scan;

static COVERS_DIR: OnceLock<PathBuf> = OnceLock::new();
static THUMBS_DIR: OnceLock<PathBuf> = OnceLock::new();
static ALLOWED_ROOT: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static PCM_INFO_CACHE: OnceLock<Mutex<HashMap<String, (u32, u16)>>> = OnceLock::new();
static THUMB_MEM_CACHE: OnceLock<Mutex<HashMap<String, Arc<(&'static str, Vec<u8>)>>>> = OnceLock::new();

fn thumb_mem_cache() -> &'static Mutex<HashMap<String, Arc<(&'static str, Vec<u8>)>>> {
    THUMB_MEM_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pcm_info_cache() -> &'static Mutex<HashMap<String, (u32, u16)>> {
    PCM_INFO_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn allowed_root_lock() -> &'static Mutex<Option<PathBuf>> {
    ALLOWED_ROOT.get_or_init(|| Mutex::new(None))
}

pub fn set_allowed_root(dir: PathBuf) {
    let canonical = fs::canonicalize(&dir).unwrap_or(dir);
    if let Ok(mut guard) = allowed_root_lock().lock() {
        *guard = Some(canonical);
    }
}

pub fn set_covers_dir(dir: PathBuf) {
    let thumbs = dir.join("thumbs");
    let _ = fs::create_dir_all(&thumbs);
    let _ = THUMBS_DIR.set(thumbs);
    let _ = COVERS_DIR.set(dir);
}

fn is_allowed_origin(origin: &str) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    o == "http://tauri.localhost"
        || o == "https://tauri.localhost"
        || o == "tauri://localhost"
        || o.starts_with("http://127.0.0.1:")
        || o == "http://127.0.0.1"
        || o.starts_with("http://localhost:")
        || o == "http://localhost"
}

fn append_cors_headers(request: &Request, headers: &mut Vec<Header>) {
    // 必须返回 Vary: Origin，防止 WebView2 把无 Origin 的普通 <img> 缓存错用到 fetch/canvas 的 CORS 请求上
    headers.push(Header::from_bytes(&b"Vary"[..], &b"Origin"[..]).unwrap());
    match header_string(request, "Origin") {
        Some(origin) if is_allowed_origin(&origin) => {
            if let Ok(h) = Header::from_bytes(&b"Access-Control-Allow-Origin"[..], origin.as_bytes()) {
                headers.push(h);
            }
        }
        None => {
            headers.push(
                Header::from_bytes(&b"Access-Control-Allow-Origin"[..], &b"http://tauri.localhost"[..]).unwrap(),
            );
        }
        Some(_) => {}
    }
}

fn is_allowed_media_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "mp3"
            | "flac"
            | "wav"
            | "m4a"
            | "aac"
            | "ogg"
            | "oga"
            | "opus"
            | "ape"
            | "dsf"
            | "dff"
            | "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "bmp"
    )
}

/* 限制 /media 和 /pcm 仅可访问允许的媒体格式，且必须位于已选音乐库目录树内（防路径穿越与任意文件读取） */
fn resolve_allowed_media(path: &Path) -> Option<PathBuf> {
    if !is_allowed_media_ext(path) {
        return None;
    }
    let canonical = fs::canonicalize(path).ok()?;
    if let Ok(guard) = allowed_root_lock().lock() {
        if let Some(root) = guard.as_ref() {
            if !canonical.starts_with(root) {
                return None;
            }
        }
    }
    Some(canonical)
}

pub fn start() -> u16 {
    let server = Server::http("127.0.0.1:0").expect("媒体服务器启动失败");
    let port = server
        .server_addr()
        .to_ip()
        .map(|addr| addr.port())
        .unwrap_or(0);

    eprintln!("[server] listening on 127.0.0.1:{port}");

    thread::spawn(move || {
        for request in server.incoming_requests() {
            // 每个请求单独开线程：APE/DSD 的 PCM 流会长时间占用连接，
            // 不能把封面和别的播放请求一起堵住
            thread::spawn(move || {
                if let Err(err) = handle(request) {
                    eprintln!("[server] {err}");
                }
            });
        }
    });

    port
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
    let dir = THUMBS_DIR.get()?;
    let meta = fs::metadata(source).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut hasher = DefaultHasher::new();
    source.to_string_lossy().hash(&mut hasher);
    meta.len().hash(&mut hasher);
    mtime.hash(&mut hasher);
    width.hash(&mut hasher);
    Some(dir.join(format!("{:016x}_{width}.jpg", hasher.finish())))
}

const MAX_CONCURRENT_RESIZES: usize = 4;

struct ResizeLimiter {
    state: Mutex<(usize, HashSet<String>)>,
    cvar: Condvar,
}

impl ResizeLimiter {
    fn global() -> &'static Self {
        static LIMITER: OnceLock<ResizeLimiter> = OnceLock::new();
        LIMITER.get_or_init(|| ResizeLimiter {
            state: Mutex::new((0, HashSet::new())),
            cvar: Condvar::new(),
        })
    }

    fn acquire(&self, key: &str) -> Option<ResizeGuard> {
        let mut guard = self.state.lock().ok()?;
        while guard.0 >= MAX_CONCURRENT_RESIZES || guard.1.contains(key) {
            guard = self.cvar.wait(guard).ok()?;
        }
        guard.0 += 1;
        guard.1.insert(key.to_string());
        Some(ResizeGuard { key: key.to_string() })
    }
}

struct ResizeGuard {
    key: String,
}

impl Drop for ResizeGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = ResizeLimiter::global().state.lock() {
            guard.0 = guard.0.saturating_sub(1);
            guard.1.remove(&self.key);
            ResizeLimiter::global().cvar.notify_all();
        }
    }
}

fn respond_cached_thumb(request: Request, mime: &'static str, bytes: &[u8]) -> io::Result<()> {
    let len = bytes.len();
    let mut headers = vec![
        Header::from_bytes(&b"Content-Type"[..], mime.as_bytes()).unwrap(),
        Header::from_bytes(&b"Cache-Control"[..], &b"public, max-age=604800, immutable"[..]).unwrap(),
    ];
    append_cors_headers(&request, &mut headers);
    request.respond(Response::new(
        StatusCode(200),
        headers,
        io::Cursor::new(bytes.to_vec()),
        Some(len),
        None,
    ))
}

fn put_thumb_mem(key: String, mime: &'static str, data: Vec<u8>) -> Arc<(&'static str, Vec<u8>)> {
    let entry = Arc::new((mime, data));
    if let Ok(mut map) = thumb_mem_cache().lock() {
        if map.len() >= 320 {
            map.clear();
        }
        map.insert(key, Arc::clone(&entry));
    }
    entry
}

/* 生成或读取封面缩略图：内存热缓存 + 并发限流（最多 4 路同时缩放）+ 同图去重，滚动零磁盘 I/O */
fn serve_resized_image(request: Request, source: &Path, width: u32) -> io::Result<()> {
    let mem_key = format!("{}|{width}", source.to_string_lossy());
    if let Some(hit) = thumb_mem_cache().lock().ok().and_then(|m| m.get(&mem_key).cloned()) {
        return respond_cached_thumb(request, hit.0, &hit.1);
    }

    let cache_path = thumb_cache_path(source, width);
    if let Some(ref cp) = cache_path {
        if let Ok(cached) = fs::read(cp) {
            let entry = put_thumb_mem(mem_key, "image/jpeg", cached);
            return respond_cached_thumb(request, entry.0, &entry.1);
        }
    }

    let limit_key = cache_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| mem_key.clone());
    let _permit = ResizeLimiter::global().acquire(&limit_key);

    if let Some(hit) = thumb_mem_cache().lock().ok().and_then(|m| m.get(&mem_key).cloned()) {
        return respond_cached_thumb(request, hit.0, &hit.1);
    }

    // 等锁期间可能已被并发请求生成好，再查一次缓存直接返回
    if let Some(ref cp) = cache_path {
        if let Ok(cached) = fs::read(cp) {
            let entry = put_thumb_mem(mem_key, "image/jpeg", cached);
            return respond_cached_thumb(request, entry.0, &entry.1);
        }
    }

    let raw = match fs::read(source) {
        Ok(data) => data,
        Err(_) => return request.respond(Response::empty(StatusCode(404))),
    };

    // 已经很小的图直接返回，省去解码重编码
    if raw.len() <= 120 * 1024 {
        let mime = mime_for(source);
        let entry = put_thumb_mem(mem_key, mime, raw);
        return respond_cached_thumb(request, entry.0, &entry.1);
    }

    let resized_bytes = image::load_from_memory(&raw).ok().and_then(|img| {
        let thumb = if img.width() > width || img.height() > width {
            img.resize(width, width, FilterType::Triangle)
        } else {
            img
        };
        let mut out = Vec::with_capacity(28 * 1024);
        let rgb = thumb.to_rgb8();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 84);
        enc.encode_image(&rgb).ok()?;
        Some(out)
    });

    if let Some(bytes) = resized_bytes {
        if let Some(ref cp) = cache_path {
            let _ = scan::write_file_atomic(cp, &bytes);
        }
        let entry = put_thumb_mem(mem_key, "image/jpeg", bytes);
        return respond_cached_thumb(request, entry.0, &entry.1);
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

    let file_path = match resolve_allowed_media(Path::new(&path)) {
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
                let headers = vec![
                    Header::from_bytes(&b"Content-Range"[..], format!("bytes */{size}").as_bytes())
                        .unwrap(),
                ];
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

    let status = if partial { StatusCode(206) } else { StatusCode(200) };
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
    let key = match query_param(url, "key") {
        Some(value) => value,
        None => return request.respond(Response::empty(StatusCode(404))),
    };

    let dir = match COVERS_DIR.get() {
        Some(dir) => dir,
        None => return request.respond(Response::empty(StatusCode(404))),
    };

    let safe_name = Path::new(&key)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");

    if safe_name.is_empty() {
        return request.respond(Response::empty(StatusCode(404)));
    }

    let file_path = dir.join(safe_name);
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
        Header::from_bytes(&b"Cache-Control"[..], &b"public, max-age=604800, immutable"[..]).unwrap(),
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

    let file_path = match artists::image_for(&name, dir) {
        Some(path) => path,
        None => {
            let mut headers = vec![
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
    let allowed_path = match resolve_allowed_media(Path::new(&path)) {
        Some(p) => p,
        None => return request.respond(Response::empty(StatusCode(403))),
    };
    // Windows canonicalize 会带 \\?\ 前缀，部分 BASS 插件不认，校验通过后去掉该前缀再交给 BASS
    let raw_canon = allowed_path.to_string_lossy();
    let path = raw_canon.strip_prefix(r"\\?\").unwrap_or(&raw_canon).to_string();

    let mut duration = query_param(url, "dur")
        .and_then(|value| value.parse::<f64>().ok())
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

    let bytes_per_sec = rate as u64 * chans as u64 * 2;
    let data_size = (duration * bytes_per_sec as f64).round() as u64;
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
        match reusable_stream.take().or_else(|| bass::PcmStream::open(&path, 0.0)) {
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
        let wav_data_size = u32::try_from(data_size).unwrap_or(u32::MAX - 36);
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

    let status = if partial { StatusCode(206) } else { StatusCode(200) };
    request.respond(Response::new(
        status,
        headers,
        body,
        Some(length as usize),
        None,
    ))
}
