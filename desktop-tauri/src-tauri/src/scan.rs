use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use id3::TagLike;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::read_from_path;
use lofty::tag::{Accessor, ItemKey};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::{bass, server};

static COVERS_DIR: OnceLock<PathBuf> = OnceLock::new();
static INDEX_PATH: OnceLock<PathBuf> = OnceLock::new();
static LIVE_INDEX: Mutex<Option<Arc<MetadataIndex>>> = Mutex::new(None);

pub fn set_covers_dir(dir: PathBuf) {
    let _ = COVERS_DIR.set(dir);
}

pub fn set_index_path(path: PathBuf) {
    let _ = INDEX_PATH.set(path);
}

const AUDIO_EXTS: [&str; 11] = [
    "mp3", "flac", "wav", "m4a", "aac", "ogg", "oga", "opus", "ape", "dsf", "dff",
];
const UNSUPPORTED_AUDIO_EXTS: [&str; 6] = ["wma", "aiff", "aif", "wv", "tta", "mka"];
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
const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SIDECAR_BYTES: usize = 2 * 1024 * 1024;

/* 原子写入：多线程扫描同专辑封面时先写临时文件再 rename，避免竞争写坏图片 */
fn atomic_write<F>(target: &Path, replace: bool, write: F) -> io::Result<()>
where
    F: FnOnce(&mut fs::File) -> io::Result<()>,
{
    if !replace && target.is_file() {
        return Ok(());
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp = target.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let wrote = write(&mut file).and_then(|_| if replace { file.sync_all() } else { Ok(()) });
    drop(file); // Windows cannot rename this temp file while its handle is open.
    let result = wrote.and_then(|_| fs::rename(&tmp, target));
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        if replace || !target.is_file() {
            return Err(err);
        }
    }
    Ok(())
}

pub fn write_file_atomic(target: &Path, data: &[u8]) -> io::Result<()> {
    atomic_write(target, false, |file| file.write_all(data))
}

pub fn replace_file_atomic(target: &Path, data: &[u8]) -> io::Result<()> {
    fs::create_dir_all(
        target
            .parent()
            .ok_or_else(|| io::Error::other("没有设置文件夹"))?,
    )?;
    atomic_write(target, true, |file| file.write_all(data))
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
    pub cover_revision: Option<String>,
    pub lyrics: String,
    pub embedded_lyrics: String,
    pub needs_convert: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanResult {
    pub tracks: Vec<Track>,
    pub report: ScanReport,
    #[serde(skip)]
    updated_index: Option<MetadataIndex>,
}

impl ScanResult {
    pub fn save_index(&mut self) {
        let Some(index) = self.updated_index.take() else {
            return;
        };
        if let Some(path) = INDEX_PATH.get() {
            let _ = atomic_write(path, true, |file| {
                let mut writer = BufWriter::new(file);
                serde_json::to_writer(&mut writer, &index)?;
                writer.flush()
            });
        }
        if let Ok(mut live) = LIVE_INDEX.lock() {
            *live = Some(Arc::new(index));
        }
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanReport {
    pub total_files: usize,
    pub supported: usize,
    pub unsupported: usize,
    pub failed: usize,
    pub metadata_fallbacks: usize,
    pub cached_files: usize,
    pub by_ext: Vec<(String, usize)>,
    pub samples: Vec<ScanSample>,
    pub skipped_dirs: Vec<SkippedDir>,
}

#[derive(Serialize)]
pub struct ScanSample {
    path: String,
    ext: String,
}

#[derive(Serialize)]
pub struct SkippedDir {
    path: String,
    reason: &'static str,
}

#[derive(Default, Clone, Serialize, Deserialize)]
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
    metadata_fallback: bool,
    needs_cover_retry: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    bytes: u64,
    modified_nanos: u128,
    created_nanos: Option<u128>,
}

impl FileStamp {
    fn from_metadata(meta: &fs::Metadata) -> Option<Self> {
        Some(Self {
            bytes: meta.len(),
            modified_nanos: meta
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_nanos(),
            created_nanos: meta
                .created()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|age| age.as_nanos()),
        })
    }

    fn revision(self) -> String {
        format!(
            "{:x}-{:x}-{:x}",
            self.bytes,
            self.modified_nanos,
            self.created_nanos.unwrap_or(0)
        )
    }
}

#[derive(Serialize, Deserialize)]
struct CachedMeta {
    stamp: FileStamp,
    meta: FileMeta,
}

#[derive(Serialize, Deserialize)]
struct MetadataIndex {
    root: PathBuf,
    files: HashMap<String, CachedMeta>,
}

fn read_index(path: &Path, root: &Path) -> Option<MetadataIndex> {
    let file = fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_INDEX_BYTES {
        return None;
    }
    let index: MetadataIndex =
        serde_json::from_reader(BufReader::new(file).take(MAX_INDEX_BYTES)).ok()?;
    (index.root == root).then_some(index)
}

fn previous_index(root: &Path) -> Option<Arc<MetadataIndex>> {
    if let Some(index) = LIVE_INDEX
        .lock()
        .ok()?
        .as_ref()
        .filter(|value| value.root == root)
    {
        return Some(Arc::clone(index));
    }
    let disk = Arc::new(read_index(INDEX_PATH.get()?, root)?);
    *LIVE_INDEX.lock().ok()? = Some(Arc::clone(&disk));
    Some(disk)
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub fn is_audio(path: &Path) -> bool {
    AUDIO_EXTS.contains(&ext_lower(path).as_str())
}

pub fn is_image(path: &Path) -> bool {
    IMAGE_EXTS.contains(&ext_lower(path).as_str())
}

pub fn is_cover_key(key: &str) -> bool {
    let Some((hash, ext)) = key.split_once('.') else {
        return false;
    };
    hash.len() == 16
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        && IMAGE_EXTS.contains(&ext)
}

pub fn embedded_cover_cache(root: &Path, create: bool) -> Option<PathBuf> {
    let covers = COVERS_DIR.get()?;
    let mut hasher = DefaultHasher::new();
    root.hash(&mut hasher);
    let dir = covers.join(format!("library-{:016x}", hasher.finish()));
    if create {
        fs::create_dir_all(&dir).ok()?;
    }
    (fs::canonicalize(&dir).ok()? == dir).then_some(dir)
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let left: Vec<char> = a.to_lowercase().chars().collect();
    let right: Vec<char> = b.to_lowercase().chars().collect();
    let mut li = 0;
    let mut ri = 0;

    while li < left.len() && ri < right.len() {
        if left[li].is_ascii_digit() && right[ri].is_ascii_digit() {
            let mut l_end = li;
            while l_end < left.len() && left[l_end].is_ascii_digit() {
                l_end += 1;
            }
            let mut r_end = ri;
            while r_end < right.len() && right[r_end].is_ascii_digit() {
                r_end += 1;
            }

            let l_num: u64 = left[li..l_end]
                .iter()
                .collect::<String>()
                .parse()
                .unwrap_or(0);
            let r_num: u64 = right[ri..r_end]
                .iter()
                .collect::<String>()
                .parse()
                .unwrap_or(0);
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

fn cover_priority(path: &Path) -> usize {
    let stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    COVER_BASE_NAMES
        .iter()
        .position(|option| stem.eq_ignore_ascii_case(option))
        .unwrap_or(COVER_BASE_NAMES.len())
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
        if let Some(text) =
            decode_windows_codepage(bytes, 54936).or_else(|| decode_windows_codepage(bytes, 936))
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
    file: Option<String>,
}

struct Cue {
    title: String,
    performer: String,
    date: String,
    tracks: Vec<CueTrack>,
    has_files: bool,
}

fn parse_cue(text: &str) -> Cue {
    let mut cue = Cue {
        title: String::new(),
        performer: String::new(),
        date: String::new(),
        tracks: Vec::new(),
        has_files: false,
    };
    let mut current_file = None;

    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        let upper = line.to_ascii_uppercase();
        if upper.starts_with("FILE ") {
            cue.has_files = true;
            let value = line[5..].trim();
            let name = value
                .strip_prefix('"')
                .and_then(|value| value.rsplit_once('"').map(|pair| pair.0))
                .or_else(|| {
                    value
                        .rsplit_once(char::is_whitespace)
                        .map(|pair| pair.0.trim())
                });
            // FILE identifies an entry already in the directory listing; never open a path from a CUE.
            current_file = name
                .and_then(|name| name.rsplit(['/', '\\']).next())
                .filter(|name| !name.is_empty())
                .map(str::to_lowercase);
            continue;
        }
        if let Some(rest) = upper.strip_prefix("TRACK ") {
            let no = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            cue.tracks.push(CueTrack {
                no,
                title: String::new(),
                performer: String::new(),
                file: current_file.clone(),
            });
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

fn read_sidecar(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_SIDECAR_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() <= MAX_SIDECAR_BYTES).then_some(bytes))
}

#[derive(Clone, Copy)]
struct CueMatch {
    cue: usize,
    track: Option<usize>,
}

#[derive(Default)]
struct CueIndex {
    cues: Vec<Cue>,
    // A basename can have a single source track, many virtual tracks, or conflicting CUE sheets.
    by_file: HashMap<String, Option<CueMatch>>,
    legacy_by_no: HashMap<u32, Option<usize>>,
}

impl CueIndex {
    fn new(cues: Vec<Cue>) -> Self {
        let mut index = Self {
            cues,
            ..Self::default()
        };
        for (cue, item) in index.cues.iter().enumerate() {
            if item.has_files {
                for (track, entry) in item.tracks.iter().enumerate() {
                    if let Some(file) = &entry.file {
                        index
                            .by_file
                            .entry(file.clone())
                            .and_modify(|matching| {
                                *matching = matching.and_then(|found| {
                                    (found.cue == cue).then_some(CueMatch { cue, track: None })
                                });
                            })
                            .or_insert(Some(CueMatch {
                                cue,
                                track: Some(track),
                            }));
                    }
                }
            } else if index.cues.len() == 1 {
                for (track, entry) in item.tracks.iter().enumerate() {
                    index
                        .legacy_by_no
                        .entry(entry.no)
                        .and_modify(|existing| *existing = None)
                        .or_insert(Some(track));
                }
            }
        }
        index
    }

    fn entries_for(
        &self,
        file: &Path,
        position: usize,
        folder_len: usize,
    ) -> (Option<&Cue>, Option<&CueTrack>) {
        if let Some(key) = file
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_lowercase)
        {
            if let Some(choice) = self.by_file.get(&key) {
                return match choice {
                    Some(found) => {
                        let cue = &self.cues[found.cue];
                        (Some(cue), found.track.and_then(|n| cue.tracks.get(n)))
                    }
                    None => (None, None),
                };
            }
        }
        match self.cues.as_slice() {
            [cue] if !cue.has_files => {
                let file_number = file
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .and_then(leading_number);
                let numbered =
                    file_number.and_then(|n| self.legacy_by_no.get(&n).copied().flatten());
                let track =
                    numbered.or_else(|| (cue.tracks.len() == folder_len).then_some(position));
                (Some(cue), track.and_then(|n| cue.tracks.get(n)))
            }
            _ => (None, None),
        }
    }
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
                let next_pos = pos
                    .checked_add(12)?
                    .checked_add(size)?
                    .checked_add(size & 1)?;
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
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn retain_embedded_cover(meta: &mut FileMeta, data: &[u8], covers: Option<&Path>) {
    // Unknown or oversized artwork should not prevent playing the track.
    if data.len() > 16 * 1024 * 1024 {
        return;
    }
    let ext = match image::guess_format(data) {
        Ok(image::ImageFormat::Png) => "png",
        Ok(image::ImageFormat::Jpeg) => "jpg",
        Ok(image::ImageFormat::WebP) => "webp",
        Ok(image::ImageFormat::Bmp) => "bmp",
        _ => return,
    };
    let Some(dir) = covers else {
        meta.needs_cover_retry = true;
        return;
    };
    let key = format!("{}.{}", hash_bytes(data), ext);
    let path = dir.join(&key);
    if write_file_atomic(&path, data).is_ok() && server::resolve_file_within(dir, &path).is_ok() {
        meta.cover_key = Some(key);
        meta.needs_cover_retry = false;
    } else {
        meta.needs_cover_retry = true;
    }
}

/* 读单个文件的标签（并行执行，不碰共享状态；封面写入是幂等的） */
fn read_meta(file: &Path, covers: Option<&Path>) -> Result<FileMeta, String> {
    let mut meta = FileMeta::default();
    let tagged = match read_from_path(file) {
        Ok(tagged) => Some(tagged),
        Err(err) => {
            if let lofty::error::ErrorKind::Io(cause) = err.kind() {
                if !matches!(
                    cause.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                ) {
                    return Err(cause.to_string());
                }
            }
            meta.metadata_fallback = true;
            None
        }
    };

    if let Some(tagged) = tagged {
        let properties = tagged.properties();
        meta.duration = properties.duration().as_secs_f64();
        meta.sample_rate = properties.sample_rate().unwrap_or(0);
        meta.bits_per_sample = properties.bit_depth().map(|v| v as u32).unwrap_or(0);
        meta.channels = properties.channels().map(|v| v as u32).unwrap_or(0);

        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            meta.title = tag.title().map(|v| v.to_string()).unwrap_or_default();
            meta.artist = tag.artist().map(|v| v.to_string()).unwrap_or_default();
            meta.album = tag.album().map(|v| v.to_string()).unwrap_or_default();
            meta.album_artist = tag
                .get_string(&ItemKey::AlbumArtist)
                .unwrap_or("")
                .to_string();
            meta.year = tag.year().map(|v| v.to_string()).unwrap_or_default();
            meta.track_no = tag.track().unwrap_or(0);
            meta.disc_no = tag.disk().unwrap_or(0);
            meta.composer = tag.get_string(&ItemKey::Composer).unwrap_or("").to_string();

            if let Some(picture) = tag.pictures().first() {
                retain_embedded_cover(&mut meta, picture.data(), covers);
            }
        }
    }

    // DSF / DFF：从容器里找 ID3v2
    if meta.title.is_empty() || meta.artist.is_empty() || meta.album.is_empty() {
        if let Some(tag) = read_dsd_id3(file) {
            meta.metadata_fallback = false;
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
                meta.year = tag
                    .year()
                    .map(|value| value.to_string())
                    .unwrap_or_default();
            }
            if meta.track_no == 0 {
                meta.track_no = tag.track().unwrap_or(0);
            }
            if meta.cover_key.is_none() {
                if let Some(picture) = tag.pictures().next() {
                    retain_embedded_cover(&mut meta, &picture.data, covers);
                }
            }
        }
    }

    // 标签里没有时长时，用 BASS 读一次（APE/DSD 常见）
    if meta.duration <= 0.0 {
        let probed = server::decoder_path(file)
            .map(|path| bass::duration(&path))
            .unwrap_or(0.0);
        if probed > 0.0 {
            meta.duration = probed;
        }
    }

    Ok(meta)
}

/* 播放时按需读取单首歌曲的同名 .lrc 或内嵌歌词，避免扫描阶段把所有歌词塞进 IPC */
pub fn read_lyrics_for_file(file: &Path, lrc_path: Option<&Path>) -> String {
    if let Some(bytes) = lrc_path.and_then(|path| read_sidecar(path).ok().flatten()) {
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

struct LibraryFile {
    path: PathBuf,
    relative: String,
    stamp: Option<FileStamp>,
}

#[derive(Default)]
struct FolderFiles {
    song_count: usize,
    cover: Option<PathBuf>,
    cues: Vec<PathBuf>,
}

struct FolderIndex {
    song_count: usize,
    next_position: usize,
    cover: Option<(String, Option<String>)>,
    cue: CueIndex,
}

fn relative_text(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}

fn scan_error(root: &Path, path: &Path, error: impl std::fmt::Display) -> String {
    let label = relative_text(root, path);
    format!(
        "扫描曲库失败（{}）：{error}。已保留之前的曲库",
        if label.is_empty() {
            "曲库文件夹"
        } else {
            &label
        }
    )
}

fn library_files(
    root: &Path,
) -> Result<(Vec<LibraryFile>, HashMap<PathBuf, FolderFiles>, ScanReport), String> {
    let metadata = fs::metadata(root).map_err(|error| scan_error(root, root, error))?;
    if !metadata.is_dir() {
        return Err(scan_error(root, root, "不是文件夹"));
    }

    let mut result = Vec::new();
    let mut folders = HashMap::<PathBuf, FolderFiles>::new();
    let mut report = ScanReport::default();
    let mut unsupported_by_ext = BTreeMap::<String, usize>::new();
    let mut entries = WalkDir::new(root)
        .follow_root_links(false)
        .follow_links(false)
        .into_iter();
    while let Some(entry) = entries.next() {
        let entry =
            entry.map_err(|error| scan_error(root, error.path().unwrap_or(root), &error))?;
        let path = entry.path();
        if entry.file_type().is_dir() {
            if path == root {
                continue;
            }
            let reason = if should_skip_dir(&entry, root) {
                Some("系统或隐藏目录")
            } else {
                let resolved =
                    fs::canonicalize(path).map_err(|error| scan_error(root, path, error))?;
                // Windows directory junctions and other redirects are not a second library.
                (resolved != path).then_some("链接目录")
            };
            if let Some(reason) = reason {
                if report.skipped_dirs.len() < 50 {
                    report.skipped_dirs.push(SkippedDir {
                        path: relative_text(root, path),
                        reason,
                    });
                }
                entries.skip_current_dir();
            }
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }

        report.total_files += 1;
        let ext = ext_lower(path);
        let folder = path.parent().unwrap_or(root);
        if AUDIO_EXTS.contains(&ext.as_str()) {
            let (file, metadata) = server::inspect_file_within(root, path)
                .map_err(|error| scan_error(root, path, error))?;
            if file.to_str().is_none() {
                report.failed += 1;
                continue;
            }
            folders.entry(folder.to_path_buf()).or_default().song_count += 1;
            result.push(LibraryFile {
                relative: relative_text(root, &file),
                stamp: FileStamp::from_metadata(&metadata),
                path: file,
            });
        } else if UNSUPPORTED_AUDIO_EXTS.contains(&ext.as_str()) {
            report.unsupported += 1;
            *unsupported_by_ext.entry(ext.clone()).or_default() += 1;
            if report.samples.len() < 100 {
                report.samples.push(ScanSample {
                    path: relative_text(root, path),
                    ext,
                });
            }
        } else if ext == "cue" {
            folders
                .entry(folder.to_path_buf())
                .or_default()
                .cues
                .push(path.to_path_buf());
        } else if IMAGE_EXTS.contains(&ext.as_str()) {
            let cover = &mut folders.entry(folder.to_path_buf()).or_default().cover;
            if cover.as_ref().map_or(true, |current| {
                (cover_priority(path), path) < (cover_priority(current), current.as_path())
            }) {
                *cover = Some(path.to_path_buf());
            }
        }
    }

    report.by_ext = unsupported_by_ext.into_iter().collect();
    report
        .by_ext
        .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    report.samples.sort_by(|a, b| a.path.cmp(&b.path));
    report.skipped_dirs.sort_by(|a, b| a.path.cmp(&b.path));
    result.sort_by(|a, b| natural_cmp(&a.relative, &b.relative).then_with(|| a.path.cmp(&b.path)));
    Ok((result, folders, report))
}

fn index_folders(
    root: &Path,
    folders: HashMap<PathBuf, FolderFiles>,
) -> Result<HashMap<PathBuf, FolderIndex>, String> {
    let mut result = HashMap::new();
    for (dir, folder) in folders {
        if folder.song_count == 0 {
            continue;
        }
        let cover = match folder.cover {
            Some(path) => {
                let (file, metadata) = server::inspect_file_within(root, &path)
                    .map_err(|error| scan_error(root, &path, error))?;
                file.to_str().filter(|_| is_image(&file)).map(|name| {
                    (
                        name.to_owned(),
                        FileStamp::from_metadata(&metadata).map(FileStamp::revision),
                    )
                })
            }
            None => None,
        };
        let mut parsed = Vec::new();
        for cue_path in folder.cues {
            let file = server::resolve_file_within(root, &cue_path)
                .map_err(|error| scan_error(root, &cue_path, error))?;
            if ext_lower(&file) != "cue" {
                continue;
            }
            if let Some(bytes) =
                read_sidecar(&file).map_err(|error| scan_error(root, &file, error))?
            {
                parsed.push(parse_cue(&decode_text(&bytes)));
            }
        }
        result.insert(
            dir,
            FolderIndex {
                song_count: folder.song_count,
                next_position: 0,
                cover,
                cue: CueIndex::new(parsed),
            },
        );
    }
    Ok(result)
}

fn cached_meta<'a>(
    file: &LibraryFile,
    index: Option<&'a MetadataIndex>,
    covers: Option<&Path>,
) -> Option<&'a FileMeta> {
    let existing = index?.files.get(&file.relative)?;
    if Some(existing.stamp) != file.stamp || existing.meta.needs_cover_retry {
        return None;
    }
    if let Some(key) = &existing.meta.cover_key {
        if !is_cover_key(key) {
            return None;
        }
        let covers = covers?;
        server::resolve_file_within(covers, &covers.join(key)).ok()?;
    }
    Some(&existing.meta)
}

fn track_from_metadata(
    root: &Path,
    file: &LibraryFile,
    meta: &FileMeta,
    folder: Option<&mut FolderIndex>,
) -> Track {
    let dir = file.path.parent().unwrap_or(root);
    let name = file
        .path
        .file_name()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let stem = file
        .path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let dir_name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("未知专辑");
    let (cue, cue_track, cover) = match folder {
        Some(folder) => {
            let position = folder.next_position;
            folder.next_position += 1;
            let (cue, track) = folder
                .cue
                .entries_for(&file.path, position, folder.song_count);
            (cue, track, folder.cover.as_ref())
        }
        None => (None, None, None),
    };

    let title = first_text([
        meta.title.as_str(),
        cue_track.map_or("", |track| &track.title),
        stem,
    ]);
    let folder_artist = dir
        .parent()
        .filter(|parent| parent.starts_with(root) && *parent != root)
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let artist = first_text([
        meta.artist.as_str(),
        cue_track.map_or("", |track| &track.performer),
        cue.map_or("", |cue| &cue.performer),
        folder_artist,
        "未知艺术家",
    ]);
    let album = first_text([
        meta.album.as_str(),
        cue.map_or("", |cue| &cue.title),
        &strip_date_prefix(dir_name),
    ]);
    let album_artist = first_text([
        meta.album_artist.as_str(),
        cue.map_or("", |cue| &cue.performer),
    ]);
    let date: String = cue
        .map_or("", |cue| cue.date.as_str())
        .chars()
        .take(4)
        .collect();
    let folder_year: String = dir_name.chars().take_while(char::is_ascii_digit).collect();
    let year = first_text([
        meta.year.as_str(),
        date.as_str(),
        if folder_year.len() == 4 {
            &folder_year
        } else {
            ""
        },
    ]);
    let track_no = if meta.track_no != 0 {
        meta.track_no
    } else {
        cue_track
            .map(|track| track.no)
            .filter(|&no| no != 0)
            .or_else(|| leading_number(stem))
            .unwrap_or(0)
    };

    let ext = ext_lower(&file.path);
    let folder_cover = cover.filter(|_| meta.cover_key.is_none());
    Track {
        path: file.relative.clone(),
        native_path: file.path.to_string_lossy().into_owned(),
        name: name.to_owned(),
        dir_path: relative_text(root, dir),
        title,
        artist,
        album,
        album_artist,
        year,
        track_no,
        disc_no: meta.disc_no,
        composer: meta.composer.clone(),
        duration: meta.duration,
        format: ext.to_ascii_uppercase(),
        sample_rate: meta.sample_rate,
        bits_per_sample: meta.bits_per_sample,
        channels: meta.channels,
        cover_key: meta.cover_key.clone(),
        cover_path: folder_cover.map(|(path, _)| path.clone()),
        cover_revision: folder_cover.and_then(|(_, revision)| revision.clone()),
        lyrics: String::new(),
        embedded_lyrics: String::new(),
        needs_convert: matches!(ext.as_str(), "ape" | "dsf" | "dff"),
    }
}

fn first_text<const N: usize>(options: [&str; N]) -> String {
    options
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .unwrap_or("")
        .to_owned()
}

fn scan_with_index<F>(
    root: &Path,
    previous: Option<&MetadataIndex>,
    progress: F,
) -> Result<ScanResult, String>
where
    F: Fn(usize, usize) + Sync,
{
    let (files, folders, mut report) = library_files(root)?;
    let mut folders = index_folders(root, folders)?;
    let covers = embedded_cover_cache(root, true);
    let total = files.len();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).clamp(1, 6))
        .unwrap_or(2);

    let counter = AtomicUsize::new(0);
    let last_emit = Mutex::new((Instant::now() - Duration::from_secs(1), 0));
    let metadata_for = |file: &LibraryFile| -> Result<std::borrow::Cow<'_, FileMeta>, String> {
        let cached = cached_meta(file, previous, covers.as_deref());
        let data = match cached {
            Some(meta) => std::borrow::Cow::Borrowed(meta),
            None => std::borrow::Cow::Owned(
                read_meta(&file.path, covers.as_deref())
                    .map_err(|err| scan_error(root, &file.path, err))?,
            ),
        };
        // A concurrent copy/tag write can change the file during parsing. Retry as a new scan
        // instead of persisting a mixed snapshot or a fingerprint for different metadata.
        let after =
            fs::symlink_metadata(&file.path).map_err(|err| scan_error(root, &file.path, err))?;
        if !after.is_file() || file.stamp != FileStamp::from_metadata(&after) {
            return Err(scan_error(
                root,
                &file.path,
                "文件在扫描时发生变化，请重新扫描",
            ));
        }
        let done = counter.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut last) = last_emit.try_lock() {
            if done < total && done > last.1 && last.0.elapsed() >= Duration::from_millis(80) {
                *last = (Instant::now(), done);
                progress(done, total);
            }
        }
        Ok(data)
    };

    let metas = if files.is_empty() {
        Vec::new()
    } else {
        match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
            Ok(pool) => pool.install(|| {
                files
                    .par_iter()
                    .map(metadata_for)
                    .collect::<Result<Vec<_>, _>>()
            })?,
            Err(_) => files
                .iter()
                .map(metadata_for)
                .collect::<Result<Vec<_>, _>>()?,
        }
    };

    report.cached_files = metas
        .iter()
        .filter(|meta| matches!(meta, std::borrow::Cow::Borrowed(_)))
        .count();
    // CUE / folder art are intentionally just-in-time. When all audio fingerprints
    // and paths match, even a useful CUE/cover refresh need not rewrite the index.
    let unchanged =
        previous.is_some_and(|older| older.files.len() == total && report.cached_files == total);
    let mut index = (!unchanged).then(|| MetadataIndex {
        root: root.to_path_buf(),
        files: HashMap::with_capacity(total),
    });
    let mut tracks = Vec::with_capacity(total);
    for (file, meta) in files.iter().zip(metas) {
        report.metadata_fallbacks += usize::from(meta.metadata_fallback);
        let dir = file.path.parent().unwrap_or(root);
        tracks.push(track_from_metadata(root, file, &meta, folders.get_mut(dir)));
        if let (Some(index), Some(stamp)) = (&mut index, file.stamp) {
            index.files.insert(
                file.relative.clone(),
                CachedMeta {
                    stamp,
                    meta: meta.into_owned(),
                },
            );
        }
    }
    report.supported = tracks.len();
    progress(total, total);
    Ok(ScanResult {
        tracks,
        report,
        updated_index: index,
    })
}

pub fn scan_with_progress<F>(root: &Path, progress: F) -> Result<ScanResult, String>
where
    F: Fn(usize, usize) + Sync,
{
    let previous = previous_index(root);
    scan_with_index(root, previous.as_deref(), progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestLibrary(PathBuf);

    impl TestLibrary {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "marlou-scan-test-{}-{}",
                std::process::id(),
                TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(fs::canonicalize(&path).unwrap())
        }
    }

    impl Drop for TestLibrary {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_wav(path: &Path, samples: u32) {
        let sample_bytes = samples * 2;
        let mut bytes = Vec::new();
        bytes.extend(b"RIFF");
        bytes.extend((36 + sample_bytes).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(8_000u32.to_le_bytes());
        bytes.extend(16_000u32.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(sample_bytes.to_le_bytes());
        bytes.resize(44 + sample_bytes as usize, 0);
        fs::write(path, bytes).unwrap();
    }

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

    #[test]
    fn distinguishes_valid_empty_from_unavailable_and_non_directory() {
        let root = TestLibrary::new();
        let empty = scan_with_index(&root.0, None, |_, _| {}).unwrap();
        assert_eq!(empty.report.total_files, 0);
        assert!(empty.tracks.is_empty());
        assert!(scan_with_index(&root.0.join("offline"), None, |_, _| {}).is_err());
        let regular_file = root.0.join("not-a-folder.txt");
        fs::write(&regular_file, "notes").unwrap();
        assert!(scan_with_index(&regular_file, None, |_, _| {}).is_err());
    }

    #[test]
    fn reuses_unchanged_metadata_without_stale_cue_or_cover_urls() {
        let workspace = TestLibrary::new();
        let root = workspace.0.join("音乐 库");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let first = root.join("01 first.wav");
        let second = root.join("02 second.wav");
        write_wav(&first, 800);
        write_wav(&second, 1600);
        let cover = root.join("cover.jpg");
        fs::write(root.join("a.jpg"), "alternate").unwrap();
        fs::write(&cover, "initial version").unwrap();
        fs::write(root.join("recording.wma"), "unchecked unsupported format").unwrap();
        fs::write(root.join("notes.txt"), "not audio").unwrap();
        fs::create_dir(root.join(".ignored")).unwrap();
        write_wav(&root.join(".ignored/test.wav"), 800);

        let cue = root.join("album.cue");
        let cue_text = "TITLE \"A Music Album\"\nFILE \"02 second.wav\" WAVE\n TRACK 01 AUDIO\n TITLE \"Second song\"\nFILE \"01 first.wav\" WAVE\n TRACK 02 AUDIO\n TITLE \"First song\"\n";
        fs::write(&cue, cue_text).unwrap();
        let original = scan_with_index(&root, None, |_, _| {}).unwrap();
        assert_eq!(original.report.total_files, 7);
        assert_eq!(original.report.supported, 2);
        assert_eq!(original.report.unsupported, 1);
        assert_eq!(original.report.by_ext, vec![("wma".to_owned(), 1)]);
        assert_eq!(original.report.samples[0].path, "recording.wma");
        assert_eq!(original.report.skipped_dirs[0].path, ".ignored");
        assert_eq!(original.report.cached_files, 0);
        assert_eq!(original.tracks[0].title, "First song");
        assert_eq!(original.tracks[0].track_no, 2);
        assert!(original.tracks[0].duration > 0.0);
        assert_eq!(original.tracks[0].cover_path.as_deref(), cover.to_str());
        let previous_cover = original.tracks[0].cover_revision.as_ref().unwrap();

        // Match the on-disk cache path used on a fresh app start.
        let index_path = workspace.0.join("index.json");
        let json = serde_json::to_vec(original.updated_index.as_ref().unwrap()).unwrap();
        replace_file_atomic(&index_path, &json).unwrap();
        let older = read_index(&index_path, &root).unwrap();

        fs::write(&cue, cue_text.replace("First song", "First song updated")).unwrap();
        fs::write(&cover, "new larger cover contents").unwrap();
        let reused = scan_with_index(&root, Some(&older), |_, _| {}).unwrap();
        assert_eq!(reused.report.cached_files, 2);
        assert_eq!(reused.tracks[0].title, "First song updated");
        assert_ne!(
            reused.tracks[0].cover_revision.as_ref().unwrap(),
            previous_cover
        );
        assert!(reused.updated_index.is_none());

        write_wav(&first, 2400);
        fs::remove_file(&second).unwrap();
        write_wav(&root.join("03 added.wav"), 800);
        let changed = scan_with_index(&root, Some(&older), |_, _| {}).unwrap();
        assert_eq!(changed.report.cached_files, 0);
        assert_eq!(changed.report.supported, 2);
        assert!(changed.tracks[0].duration > original.tracks[0].duration);
        assert_eq!(changed.tracks[1].title, "03 added");
        assert!(!changed
            .updated_index
            .unwrap()
            .files
            .contains_key("02 second.wav"));
    }

    #[test]
    fn does_not_label_a_single_album_file_as_one_of_its_virtual_tracks() {
        let cue = parse_cue("TITLE \"Whole Album\"\nFILE \"Album.flac\" WAVE\nTRACK 01 AUDIO\nTITLE \"First Song\"\nTRACK 02 AUDIO\nTITLE \"Second Song\"");
        let index = CueIndex::new(vec![cue]);
        let (album, track) = index.entries_for(Path::new("Album.flac"), 0, 1);
        assert_eq!(album.unwrap().title, "Whole Album");
        assert!(track.is_none());
    }
}
