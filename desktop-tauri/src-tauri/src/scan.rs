use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use id3::TagLike;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::read_from_path;
use lofty::tag::{Accessor, ItemKey};
use rayon::prelude::*;
use serde::Serialize;
use walkdir::WalkDir;

use crate::bass;

static COVERS_DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn set_covers_dir(dir: PathBuf) {
    let _ = COVERS_DIR.set(dir);
}

const AUDIO_EXTS: [&str; 11] = [
    "mp3", "flac", "wav", "m4a", "aac", "ogg", "oga", "opus", "ape", "dsf", "dff",
];
const IMAGE_EXTS: [&str; 5] = ["jpg", "jpeg", "png", "webp", "bmp"];
const COVER_BASE_NAMES: [&str; 6] = ["cover", "folder", "front", "album", "albumart", "artwork"];
const SKIP_DIRS: [&str; 6] = [
    "$recycle.bin",
    "system volume information",
    "#recycle",
    "@eadir",
    "lost+found",
    "node_modules",
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/* 原子写入：多线程扫描同专辑封面时先写临时文件再 rename，避免竞争写坏图片 */
pub fn write_file_atomic(target: &Path, data: &[u8]) -> std::io::Result<()> {
    if target.exists() {
        return Ok(());
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let tmp = target.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));
    fs::write(&tmp, data)?;
    match fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            if target.exists() { Ok(()) } else { Err(err) }
        }
    }
}

fn should_skip_dir(entry: &walkdir::DirEntry, root: &Path) -> bool {
    if entry.path() == root || !entry.file_type().is_dir() {
        return false;
    }
    let name = entry
        .file_name()
        .to_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    name.starts_with('.') || SKIP_DIRS.contains(&name.as_str())
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub path: String,
    pub native_path: String,
    pub name: String,
    pub dir_path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub year: String,
    pub track_no: u32,
    pub disc_no: u32,
    pub composer: String,
    pub duration: f64,
    pub format: String,
    pub sample_rate: u32,
    pub bits_per_sample: u32,
    pub channels: u32,
    pub cover_key: Option<String>,
    pub cover_path: Option<String>,
    pub lyrics: String,
    pub embedded_lyrics: String,
    pub needs_convert: bool,
}

#[derive(Default, Clone)]
struct FileMeta {
    title: String,
    artist: String,
    album: String,
    album_artist: String,
    year: String,
    track_no: u32,
    disc_no: u32,
    composer: String,
    duration: f64,
    sample_rate: u32,
    bits_per_sample: u32,
    channels: u32,
    cover_key: Option<String>,
    embedded_lyrics: String,
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn is_audio(path: &Path) -> bool {
    AUDIO_EXTS.contains(&ext_lower(path).as_str())
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let left: Vec<char> = a.to_lowercase().chars().collect();
    let right: Vec<char> = b.to_lowercase().chars().collect();
    let mut li = 0;
    let mut ri = 0;

    while li < left.len() && ri < right.len() {
        if left[li].is_ascii_digit() && right[ri].is_ascii_digit() {
            let mut l_end = li;
            while l_end < left.len() && left[l_end].is_ascii_digit() { l_end += 1; }
            let mut r_end = ri;
            while r_end < right.len() && right[r_end].is_ascii_digit() { r_end += 1; }

            let l_num: u64 = left[li..l_end].iter().collect::<String>().parse().unwrap_or(0);
            let r_num: u64 = right[ri..r_end].iter().collect::<String>().parse().unwrap_or(0);
            if l_num != r_num {
                return l_num.cmp(&r_num);
            }
            li = l_end;
            ri = r_end;
        } else {
            if left[li] != right[ri] {
                return left[li].cmp(&right[ri]);
            }
            li += 1;
            ri += 1;
        }
    }

    left.len().cmp(&right.len())
}

fn find_folder_cover(dir: &Path, cache: &mut HashMap<PathBuf, Option<PathBuf>>) -> Option<PathBuf> {
    if let Some(cached) = cache.get(dir) {
        return cached.clone();
    }

    let mut images: Vec<PathBuf> = Vec::new();
    let mut preferred: Option<PathBuf> = None;

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = ext_lower(&path);
            if !IMAGE_EXTS.contains(&ext.as_str()) {
                continue;
            }
            let base = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if COVER_BASE_NAMES.contains(&base.as_str()) && preferred.is_none() {
                preferred = Some(path.clone());
            }
            images.push(path);
        }
    }

    let found = preferred.or_else(|| images.into_iter().next());
    cache.insert(dir.to_path_buf(), found.clone());
    found
}

#[cfg(windows)]
fn decode_windows_codepage(bytes: &[u8], codepage: u32) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;
    extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            dw_flags: u32,
            lp_multi_byte_str: *const u8,
            cb_multi_byte: i32,
            lp_wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }
    let len = i32::try_from(bytes.len()).ok()?;
    let needed = unsafe {
        MultiByteToWideChar(
            codepage,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            len,
            std::ptr::null_mut(),
            0,
        )
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; needed as usize];
    let written = unsafe {
        MultiByteToWideChar(
            codepage,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            len,
            wide.as_mut_ptr(),
            needed,
        )
    };
    if written <= 0 {
        return None;
    }
    String::from_utf16(&wide[..written as usize]).ok()
}

/* 自动识别 UTF-8 / UTF-16 BOM / GB18030 / GBK，解决国内 .lrc 歌词和 .cue 乱码 */
fn decode_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).to_string();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    #[cfg(windows)]
    {
        // 54936 = GB18030, 936 = GBK
        if let Some(text) = decode_windows_codepage(bytes, 54936)
            .or_else(|| decode_windows_codepage(bytes, 936))
        {
            return text;
        }
    }
    String::from_utf8_lossy(bytes).to_string()
}

fn unquote(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

struct CueTrack {
    no: u32,
    title: String,
    performer: String,
}

struct Cue {
    title: String,
    performer: String,
    date: String,
    tracks: Vec<CueTrack>,
}

fn parse_cue(text: &str) -> Cue {
    let mut cue = Cue {
        title: String::new(),
        performer: String::new(),
        date: String::new(),
        tracks: Vec::new(),
    };

    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        let upper = line.to_ascii_uppercase();
        if let Some(rest) = upper.strip_prefix("TRACK ") {
            let no = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
            cue.tracks.push(CueTrack { no, title: String::new(), performer: String::new() });
            continue;
        }

        if upper.starts_with("TITLE ") {
            let value = unquote(&line[6..]);
            match cue.tracks.last_mut() {
                Some(track) => track.title = value,
                None => cue.title = value,
            }
            continue;
        }

        if upper.starts_with("PERFORMER ") {
            let value = unquote(&line[10..]);
            match cue.tracks.last_mut() {
                Some(track) => track.performer = value,
                None => cue.performer = value,
            }
            continue;
        }

        if upper.starts_with("REM DATE ") {
            cue.date = unquote(line[9..].trim());
        }
    }

    cue
}

fn find_folder_cue<'a>(dir: &Path, cache: &'a mut HashMap<PathBuf, Option<Cue>>) -> Option<&'a Cue> {
    if !cache.contains_key(dir) {
        let mut found = None;
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && ext_lower(&path) == "cue" {
                    if let Ok(bytes) = fs::read(&path) {
                        found = Some(parse_cue(&decode_text(&bytes)));
                    }
                    break;
                }
            }
        }
        cache.insert(dir.to_path_buf(), found);
    }
    cache.get(dir).and_then(|value| value.as_ref())
}

/* DSF / DFF 里的 ID3v2（lofty 0.20 不支持这两种容器，自己找标签块）。
   按偏移量流式读取，避免把几百 MB 的 DSD 文件整个读进内存。 */
fn read_id3_tag<R: Read + Seek>(reader: &mut R) -> Option<id3::Tag> {
    let mut header = [0u8; 10];
    reader.read_exact(&mut header).ok()?;
    if &header[0..3] != b"ID3" {
        return None;
    }
    let size = ((header[6] as usize & 0x7f) << 21)
        | ((header[7] as usize & 0x7f) << 14)
        | ((header[8] as usize & 0x7f) << 7)
        | (header[9] as usize & 0x7f);
    if size > 16 * 1024 * 1024 {
        return None;
    }

    let mut data = vec![0u8; 10 + size];
    data[..10].copy_from_slice(&header);
    reader.read_exact(&mut data[10..]).ok()?;
    id3::Tag::read_from2(std::io::Cursor::new(data)).ok()
}

fn read_dsd_id3(path: &Path) -> Option<id3::Tag> {
    let ext = ext_lower(path);
    if ext != "dsf" && ext != "dff" {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;

    match ext.as_str() {
        "dsf" => {
            let mut header = [0u8; 28];
            file.read_exact(&mut header).ok()?;
            if &header[0..4] != b"DSD " {
                return None;
            }
            let offset = u64::from_le_bytes(header[20..28].try_into().ok()?);
            if offset < 28 {
                return None;
            }
            file.seek(SeekFrom::Start(offset)).ok()?;
            read_id3_tag(&mut file)
        }
        "dff" => {
            let file_len = file.metadata().ok()?.len();
            let mut header = [0u8; 12];
            file.read_exact(&mut header).ok()?;
            if &header[0..4] != b"FRM8" {
                return None;
            }
            let mut pos = 12u64;
            for _ in 0..4096 {
                if pos + 12 > file_len {
                    return None;
                }
                let mut chunk = [0u8; 12];
                file.read_exact(&mut chunk).ok()?;
                let size = u64::from_be_bytes(chunk[4..12].try_into().ok()?);
                if &chunk[0..4] == b"ID3 " {
                    return read_id3_tag(&mut file);
                }
                let next_pos = pos.checked_add(12)?.checked_add(size)?.checked_add(size & 1)?;
                if next_pos <= pos || next_pos > file_len {
                    return None;
                }
                pos = next_pos;
                file.seek(SeekFrom::Start(pos)).ok()?;
            }
            None
        }
        _ => None,
    }
}

/* 去掉文件夹名前面的日期，例如 "1973.03.01 - The Dark Side Of ..." */
fn strip_date_prefix(name: &str) -> String {
    let trimmed = name.trim();
    if let Some((head, tail)) = trimmed.split_once(" - ") {
        let head = head.trim();
        let digits = head.chars().filter(|ch| ch.is_ascii_digit()).count();
        let has_date_sep = head.contains('.') || head.contains('-') || head.contains('/');
        if digits >= 4 && has_date_sep && !tail.trim().is_empty() {
            return tail.trim().to_string();
        }
    }
    trimmed.to_string()
}

/* 文件名开头的曲目号，用于 CUE 按编号匹配 */
fn leading_number(name: &str) -> Option<u32> {
    let mut digits = String::new();
    for ch in name.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            break;
        } else if ch.is_whitespace() || ch == '-' || ch == '_' || ch == '.' {
            continue;
        } else {
            return None;
        }
    }
    if digits.is_empty() { None } else { digits.parse().ok() }
}

fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/* 读单个文件的标签（并行执行，不碰共享状态；封面写入是幂等的） */
fn read_meta(file: &Path) -> FileMeta {
    let mut meta = FileMeta::default();

    if let Ok(tagged) = read_from_path(file) {
        let properties = tagged.properties();
        meta.duration = properties.duration().as_secs_f64();
        meta.sample_rate = properties.sample_rate().unwrap_or(0);
        meta.bits_per_sample = properties.bit_depth().map(|v| v as u32).unwrap_or(0);
        meta.channels = properties.channels().map(|v| v as u32).unwrap_or(0);

        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            meta.title = tag.title().map(|v| v.to_string()).unwrap_or_default();
            meta.artist = tag.artist().map(|v| v.to_string()).unwrap_or_default();
            meta.album = tag.album().map(|v| v.to_string()).unwrap_or_default();
            meta.album_artist = tag.get_string(&ItemKey::AlbumArtist).unwrap_or("").to_string();
            meta.year = tag.year().map(|v| v.to_string()).unwrap_or_default();
            meta.track_no = tag.track().unwrap_or(0);
            meta.disc_no = tag.disk().unwrap_or(0);
            meta.composer = tag.get_string(&ItemKey::Composer).unwrap_or("").to_string();

            if let Some(picture) = tag.pictures().first() {
                if let Some(dir) = COVERS_DIR.get() {
                    let data = picture.data();
                    let ext = match picture.mime_type() {
                        Some(mime) if mime.as_str().contains("png") => "png",
                        _ => "jpg",
                    };
                    let key = format!("{}.{}", hash_bytes(data), ext);
                    let path = dir.join(&key);
                    let _ = write_file_atomic(&path, data);
                    meta.cover_key = Some(key);
                }
            }
        }
    }

    // DSF / DFF：从容器里找 ID3v2
    if meta.title.is_empty() || meta.artist.is_empty() || meta.album.is_empty() {
        if let Some(tag) = read_dsd_id3(file) {
            if meta.title.is_empty() {
                meta.title = tag.title().unwrap_or("").to_string();
            }
            if meta.artist.is_empty() {
                meta.artist = tag.artist().unwrap_or("").to_string();
            }
            if meta.album.is_empty() {
                meta.album = tag.album().unwrap_or("").to_string();
            }
            if meta.album_artist.is_empty() {
                meta.album_artist = tag.album_artist().unwrap_or("").to_string();
            }
            if meta.year.is_empty() {
                meta.year = tag.year().map(|value| value.to_string()).unwrap_or_default();
            }
            if meta.track_no == 0 {
                meta.track_no = tag.track().unwrap_or(0);
            }
            if meta.cover_key.is_none() {
                if let Some(picture) = tag.pictures().next() {
                    if let Some(dir) = COVERS_DIR.get() {
                        let ext = if picture.mime_type == "image/png" { "png" } else { "jpg" };
                        let key = format!("{}.{}", hash_bytes(&picture.data), ext);
                        let path = dir.join(&key);
                        let _ = write_file_atomic(&path, &picture.data);
                        meta.cover_key = Some(key);
                    }
                }
            }
        }
    }

    // 标签里没有时长时，用 BASS 读一次（APE/DSD 常见）
    if meta.duration <= 0.0 {
        let probed = bass::duration(&file.to_string_lossy());
        if probed > 0.0 {
            meta.duration = probed;
        }
    }

    meta
}

/* 播放时按需读取单首歌曲的同名 .lrc 或内嵌歌词，避免扫描阶段把所有歌词塞进 IPC */
pub fn read_lyrics_for_file(path: &str) -> String {
    let file = Path::new(path);
    if !file.is_file() {
        return String::new();
    }

    let lrc_path = file.with_extension("lrc");
    if let Ok(bytes) = fs::read(&lrc_path) {
        let text = decode_text(&bytes);
        if !text.trim().is_empty() {
            return text;
        }
    }

    if let Ok(tagged) = read_from_path(file) {
        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            let embedded = tag.get_string(&ItemKey::Lyrics).unwrap_or("").to_string();
            if !embedded.trim().is_empty() {
                return embedded;
            }
        }
    }

    String::new()
}

pub fn scan_with_progress<F>(root: &str, progress: F) -> Vec<Track>
where
    F: Fn(usize, usize) + Sync,
{
    let root_path = PathBuf::from(root);
    if !root_path.is_dir() {
        return Vec::new();
    }

    let mut files: Vec<PathBuf> = WalkDir::new(&root_path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !should_skip_dir(entry, &root_path))
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file() && is_audio(entry.path()))
        .map(|entry| entry.into_path())
        .collect();

    files.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    let total = files.len();
    if total == 0 {
        return Vec::new();
    }

    // 限制并行线程数：给 WebView2 和系统 UI 留出核心，扫描大曲库时界面不卡死
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).clamp(1, 6))
        .unwrap_or(2);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build();

    let counter = AtomicUsize::new(0);
    let last_emit = Mutex::new(Instant::now() - Duration::from_secs(1));
    let emit_progress = |done: usize| {
        if done == total {
            progress(done, total);
            return;
        }
        if let Ok(mut guard) = last_emit.try_lock() {
            if guard.elapsed() >= Duration::from_millis(80) {
                *guard = Instant::now();
                progress(done, total);
            }
        }
    };

    let run_scan = || {
        files
            .par_iter()
            .map(|file| {
                let meta = read_meta(file);
                let done = counter.fetch_add(1, Ordering::Relaxed) + 1;
                emit_progress(done);
                meta
            })
            .collect::<Vec<FileMeta>>()
    };

    let metas: Vec<FileMeta> = match pool {
        Ok(pool) => pool.install(run_scan),
        Err(_) => run_scan(),
    };

    let mut by_dir: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for file in &files {
        let dir = file.parent().unwrap_or(&root_path).to_path_buf();
        by_dir.entry(dir).or_default().push(file.clone());
    }
    for list in by_dir.values_mut() {
        list.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    }

    let mut cover_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut cue_cache: HashMap<PathBuf, Option<Cue>> = HashMap::new();

    let mut tracks = Vec::with_capacity(files.len());

    for (index, file) in files.iter().enumerate() {
        let meta = &metas[index];
        let dir = file.parent().unwrap_or(&root_path).to_path_buf();
        let rel = file
            .strip_prefix(&root_path)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let dir_rel = dir
            .strip_prefix(&root_path)
            .unwrap_or(&dir)
            .to_string_lossy()
            .replace('\\', "/");

        let mut title = meta.title.clone();
        let mut artist = meta.artist.clone();
        let mut album = meta.album.clone();
        let mut album_artist = meta.album_artist.clone();
        let mut year = meta.year.clone();
        let mut track_no = meta.track_no;
        let duration = meta.duration;
        let embedded_lyrics = meta.embedded_lyrics.clone();
        let cover_key = meta.cover_key.clone();

        // 同目录 .cue 补全
        let dir_files = by_dir
            .get(&dir)
            .map(|list| list.as_slice())
            .unwrap_or_else(|| std::slice::from_ref(file));
        let position = dir_files.iter().position(|item| item == file);
        let cue_track = {
            let file_number = leading_number(
                file.file_stem().and_then(|stem| stem.to_str()).unwrap_or("")
            );
            let cue = find_folder_cue(&dir, &mut cue_cache);
            let matched = match (cue, position) {
                (Some(cue), Some(index)) if cue.tracks.len() == dir_files.len() => cue.tracks.get(index),
                (Some(cue), _) => file_number.and_then(|no| cue.tracks.iter().find(|track| track.no == no)),
                _ => None,
            };
            matched.map(|track| CueTrack {
                no: track.no,
                title: track.title.clone(),
                performer: track.performer.clone(),
            })
        };

        let cue_album = cue_cache.get(&dir).and_then(|value| value.as_ref()).map(|cue| {
            (cue.title.clone(), cue.performer.clone(), cue.date.clone())
        });

        if title.is_empty() {
            if let Some(track) = &cue_track {
                title = track.title.clone();
            }
        }
        if title.is_empty() {
            title = file
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
                .to_string();
        }

        if artist.is_empty() {
            if let Some(track) = &cue_track {
                artist = track.performer.clone();
            }
        }
        if artist.is_empty() {
            if let Some((_, performer, _)) = &cue_album {
                artist = performer.clone();
            }
        }
        // 目录结构兜底：Artist/1973.03.01 - Album/01.flac
        if artist.is_empty() {
            if let Some(parent) = dir.parent() {
                if parent != root_path.as_path() {
                    if let Some(name) = parent.file_name().and_then(|value| value.to_str()) {
                        if !name.trim().is_empty() {
                            artist = name.to_string();
                        }
                    }
                }
            }
        }
        if artist.is_empty() {
            artist = "未知艺术家".to_string();
        }

        if album.is_empty() {
            if let Some((cue_title, _, _)) = &cue_album {
                album = cue_title.clone();
            }
        }
        if album.is_empty() {
            album = strip_date_prefix(
                dir.file_name().and_then(|name| name.to_str()).unwrap_or("未知专辑")
            );
        }

        if album_artist.is_empty() {
            if let Some((_, performer, _)) = &cue_album {
                album_artist = performer.clone();
            }
        }

        if year.is_empty() {
            if let Some((_, _, date)) = &cue_album {
                year = date.chars().take(4).collect();
            }
        }
        // 文件夹名以年份开头时（1973.03.01 - ...）兜底年份
        if year.is_empty() {
            let folder = dir.file_name().and_then(|name| name.to_str()).unwrap_or("");
            let digits: String = folder.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            if digits.len() == 4 {
                year = digits;
            }
        }

        if track_no == 0 {
            if let Some(track) = &cue_track {
                track_no = track.no;
            }
        }
        if track_no == 0 {
            if let Some(no) = leading_number(
                file.file_stem().and_then(|stem| stem.to_str()).unwrap_or("")
            ) {
                track_no = no;
            }
        }

        let ext = ext_lower(file);
        let needs_convert = matches!(ext.as_str(), "ape" | "dsf" | "dff");


        // 歌词改为播放时通过 read_track_lyrics 按需读取，避免扫描阶段读盘和塞爆 IPC
        let lyrics = String::new();

        let cover_path = if cover_key.is_none() {
            find_folder_cover(&dir, &mut cover_cache).map(|path| path.to_string_lossy().to_string())
        } else {
            None
        };

        tracks.push(Track {
            path: rel,
            native_path: file.to_string_lossy().to_string(),
            name: file.file_name().and_then(|name| name.to_str()).unwrap_or("").to_string(),
            dir_path: dir_rel,
            title,
            artist,
            album,
            album_artist,
            year,
            track_no,
            disc_no: meta.disc_no,
            composer: meta.composer.clone(),
            duration,
            format: ext.to_ascii_uppercase(),
            sample_rate: meta.sample_rate,
            bits_per_sample: meta.bits_per_sample,
            channels: meta.channels,
            cover_key,
            cover_path,
            lyrics,
            embedded_lyrics,
            needs_convert,
        });
    }

    tracks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf8_bom_utf16_and_gbk() {
        assert_eq!(decode_text(b"\xEF\xBB\xBFhello"), "hello");

        // UTF-16 LE BOM + "Hi"
        assert_eq!(decode_text(&[0xFF, 0xFE, b'H', 0, b'i', 0]), "Hi");

        // GBK bytes for "中文歌词"
        #[cfg(windows)]
        {
            let gbk = [0xD6, 0xD0, 0xCE, 0xC4, 0xB8, 0xE8, 0xB4, 0xCA];
            assert_eq!(decode_text(&gbk), "中文歌词");
        }
    }

    #[test]
    fn parses_case_insensitive_cue_with_bom() {
        let raw = "\u{feff}REM DATE 1999\nperformer \"Pink Floyd\"\ntitle \"The Wall\"\n  track 01 AUDIO\n    Title \"In The Flesh?\"\n    Performer \"Pink Floyd\"\n";
        let cue = parse_cue(raw);
        assert_eq!(cue.date, "1999");
        assert_eq!(cue.title, "The Wall");
        assert_eq!(cue.performer, "Pink Floyd");
        assert_eq!(cue.tracks.len(), 1);
        assert_eq!(cue.tracks[0].no, 1);
        assert_eq!(cue.tracks[0].title, "In The Flesh?");
        assert_eq!(cue.tracks[0].performer, "Pink Floyd");
    }
}
