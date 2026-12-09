use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};

const SEARCH_URL: &str = "https://music.163.com/api/search/get/web";
const REFERER: &str = "https://music.163.com/";
const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
const MISS_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/* 网易云给没有头像的艺人用的默认图，不能当真人照片 */
const DEFAULT_AVATAR: &str = "5639395138885805.jpg";

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::builder()
            .timeout(Duration::from_secs(8))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
            .build()
    })
}

const MAX_CONCURRENT_FETCHES: usize = 3;

struct FetchLimiter {
    state: Mutex<(usize, HashSet<String>)>,
    cvar: Condvar,
}

impl FetchLimiter {
    fn global() -> &'static Self {
        static LIMITER: OnceLock<FetchLimiter> = OnceLock::new();
        LIMITER.get_or_init(|| FetchLimiter {
            state: Mutex::new((0, HashSet::new())),
            cvar: Condvar::new(),
        })
    }

    fn acquire(&self, key: &str) -> Option<FetchGuard> {
        let mut guard = self.state.lock().ok()?;
        while guard.0 >= MAX_CONCURRENT_FETCHES || guard.1.contains(key) {
            guard = self.cvar.wait(guard).ok()?;
        }
        guard.0 += 1;
        guard.1.insert(key.to_string());
        Some(FetchGuard { key: key.to_string() })
    }
}

struct FetchGuard {
    key: String,
}

impl Drop for FetchGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = FetchLimiter::global().state.lock() {
            guard.0 = guard.0.saturating_sub(1);
            guard.1.remove(&self.key);
            FetchLimiter::global().cvar.notify_all();
        }
    }
}

/* 歌手头像：先看本地缓存，没有就查网易云并下载；查不到写一个 miss 标记，7 天内不再重试 */
pub fn image_for(raw_name: &str, dir: &Path) -> Option<PathBuf> {
    let name = clean_artist_name(raw_name);
    if name.is_empty() {
        return None;
    }

    let stem = cache_stem(&name);
    if let Some(path) = cached_image(dir, &stem) {
        return Some(path);
    }

    let miss = dir.join(format!("{stem}.miss"));
    if is_fresh_miss(&miss) {
        return None;
    }

    let _permit = FetchLimiter::global().acquire(&stem)?;

    // 等锁期间可能已被并发请求写入缓存，再检查一次
    if let Some(path) = cached_image(dir, &stem) {
        return Some(path);
    }
    if is_fresh_miss(&miss) {
        return None;
    }

    match fetch_image(&name, dir, &stem) {
        Fetch::Found(path) => {
            let _ = fs::remove_file(&miss);
            Some(path)
        }
        Fetch::Missing => {
            let _ = fs::write(&miss, b"");
            None
        }
        // 网络抖动不写 miss，下次启动还会再试
        Fetch::Failed => None,
    }
}

enum Fetch {
    Found(PathBuf),
    Missing,
    Failed,
}

/* 去掉 "(1685-1750)" 这类括号内容和 " - 合作者" 后缀，再拿去搜索 */
pub fn clean_artist_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0usize;

    for ch in raw.chars() {
        match ch {
            '(' | '（' | '[' | '【' => depth += 1,
            ')' | '）' | ']' | '】' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }

    let first = out.split(" - ").next().unwrap_or(&out);
    first
        .trim()
        .trim_end_matches(|ch: char| matches!(ch, '-' | ',' | ';' | '|'))
        .trim()
        .to_string()
}

fn normalize_name(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

fn cache_stem(name: &str) -> String {
    let mut hasher = DefaultHasher::new();
    normalize_name(name).hash(&mut hasher);
    format!("artist-{:016x}", hasher.finish())
}

fn cached_image(dir: &Path, stem: &str) -> Option<PathBuf> {
    ["png", "jpg", "webp"]
        .iter()
        .map(|ext| dir.join(format!("{stem}.{ext}")))
        .find(|path| path.is_file())
}

fn is_fresh_miss(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|age| age < MISS_TTL)
        .unwrap_or(false)
}

fn fetch_image(name: &str, dir: &Path, stem: &str) -> Fetch {
    let query = utf8_percent_encode(name, NON_ALPHANUMERIC).to_string();
    let url = format!("{SEARCH_URL}?s={query}&type=100&offset=0&total=true&limit=5");

    let body = match agent().get(&url).set("Referer", REFERER).call() {
        Ok(response) => match response.into_string() {
            Ok(body) => body,
            Err(_) => return Fetch::Failed,
        },
        Err(_) => return Fetch::Failed,
    };

    let json: serde_json::Value = match serde_json::from_str(&body) {
        Ok(json) => json,
        Err(_) => return Fetch::Failed,
    };

    let Some(picture) = pick_picture(&json, name) else {
        return Fetch::Missing;
    };
    let picture_url = thumbnail_url(&picture);

    let response = match agent().get(&picture_url).set("Referer", REFERER).call() {
        Ok(response) => response,
        Err(_) => return Fetch::Failed,
    };

    let mut bytes = Vec::new();
    if response
        .into_reader()
        .take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Fetch::Failed;
    }

    if bytes.is_empty() || bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Fetch::Failed;
    }

    let Some(ext) = image_ext(&bytes) else {
        return Fetch::Missing;
    };
    let path = dir.join(format!("{stem}.{ext}"));
    if crate::scan::write_file_atomic(&path, &bytes).is_err() {
        return Fetch::Failed;
    }
    Fetch::Found(path)
}

/* 在搜索结果里优先找同名艺人；名字互相包含时退而求其次 */
fn pick_picture(json: &serde_json::Value, query: &str) -> Option<String> {
    let target = normalize_name(query);
    if target.is_empty() {
        return None;
    }

    let artists = json.get("result")?.get("artists")?.as_array()?;
    let mut fallback = None;

    for artist in artists {
        let name = artist.get("name").and_then(|value| value.as_str()).unwrap_or("");
        let Some(picture) = ["picUrl", "img1v1Url"]
            .iter()
            .filter_map(|key| artist.get(*key).and_then(|value| value.as_str()))
            .find(|url| !url.is_empty() && !url.contains(DEFAULT_AVATAR))
        else {
            continue;
        };

        let normalized = normalize_name(name);
        if normalized == target {
            return Some(picture.to_string());
        }
        if fallback.is_none()
            && !normalized.is_empty()
            && (normalized.contains(&target) || target.contains(&normalized))
        {
            fallback = Some(picture.to_string());
        }
    }

    fallback
}

fn thumbnail_url(url: &str) -> String {
    let url = match url.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => url.to_string(),
    };
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}param=400y400")
}

fn image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_classical_artist_tag() {
        assert_eq!(
            clean_artist_name("Johann Sebastian Bach (1685-1750) - Giuliano Carmignola -"),
            "Johann Sebastian Bach"
        );
    }

    #[test]
    fn keeps_plain_names() {
        assert_eq!(clean_artist_name("Pink Floyd"), "Pink Floyd");
        assert_eq!(clean_artist_name("AC/DC"), "AC/DC");
    }
}
