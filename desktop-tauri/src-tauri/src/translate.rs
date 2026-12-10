use std::sync::OnceLock;
use std::time::Duration;

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};

const MYMEMORY_URL: &str = "https://api.mymemory.translated.net/get";
const GOOGLE_GTX_URL: &str = "https://translate.googleapis.com/translate_a/single";
const MAX_BATCH_CHARS: usize = 400;

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::builder()
            .timeout(Duration::from_secs(8))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
            .build()
    })
}

fn translate_batch_mymemory(batch: &[String]) -> Option<Vec<String>> {
    let joined = batch.join("\n");
    let encoded = utf8_percent_encode(&joined, NON_ALPHANUMERIC).to_string();
    let url = format!("{MYMEMORY_URL}?q={encoded}&langpair=en|zh-CN");

    let body = agent().get(&url).call().ok()?.into_string().ok()?;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;

    if json
        .get("quotaFinished")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return None;
    }

    let status = json
        .get("responseStatus")
        .and_then(|v| v.as_u64())
        .unwrap_or(200);
    if status != 200 {
        return None;
    }

    let translated = json
        .get("responseData")
        .and_then(|v| v.get("translatedText"))
        .and_then(|v| v.as_str())?
        .trim();
    if translated.is_empty() {
        return None;
    }

    let parts: Vec<String> = translated
        .lines()
        .map(|s| s.trim().to_string())
        .collect();
    if parts.len() == batch.len() {
        Some(parts)
    } else {
        None
    }
}

fn translate_batch_google(batch: &[String]) -> Option<Vec<String>> {
    let joined = batch.join("\n");
    let encoded = utf8_percent_encode(&joined, NON_ALPHANUMERIC).to_string();
    let url = format!("{GOOGLE_GTX_URL}?client=gtx&sl=auto&tl=zh-CN&dt=t&q={encoded}");

    let body = agent().get(&url).call().ok()?.into_string().ok()?;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    let segments = json.get(0)?.as_array()?;

    let mut full = String::new();
    for seg in segments {
        if let Some(piece) = seg.get(0).and_then(|v| v.as_str()) {
            full.push_str(piece);
        }
    }
    let parts: Vec<String> = full.lines().map(|s| s.trim().to_string()).collect();
    if parts.len() == batch.len() {
        Some(parts)
    } else {
        None
    }
}

fn translate_chunk(batch: &[String]) -> Vec<String> {
    if batch.is_empty() {
        return Vec::new();
    }
    if let Some(res) = translate_batch_mymemory(batch).or_else(|| translate_batch_google(batch)) {
        return res;
    }
    // 如果批量返回行数没对齐，二分拆小再试一次，保证每句精确对应不串行
    if batch.len() > 1 {
        let mid = batch.len() / 2;
        let mut left = translate_chunk(&batch[..mid]);
        let right = translate_chunk(&batch[mid..]);
        left.extend(right);
        return left;
    }
    vec![String::new()]
}

/* 批量将英文歌词翻译为中文，自动按字符长度分批并保证严格按行对齐 */
pub fn translate_lines_to_zh(lines: &[String]) -> Result<Vec<String>, String> {
    if lines.is_empty() {
        return Ok(Vec::new());
    }

    let mut result: Vec<String> = Vec::with_capacity(lines.len());
    let mut batch: Vec<String> = Vec::new();
    let mut batch_len: usize = 0;

    for line in lines {
        let trimmed = line.trim().to_string();
        let add_len = trimmed.len() + 1;
        if !batch.is_empty() && (batch_len + add_len > MAX_BATCH_CHARS || batch.len() >= 12) {
            result.extend(translate_chunk(&batch));
            batch.clear();
            batch_len = 0;
        }
        batch_len += add_len;
        batch.push(trimmed);
    }

    if !batch.is_empty() {
        result.extend(translate_chunk(&batch));
    }

    if result.iter().all(|s| s.is_empty()) {
        return Err("在线翻译服务暂时不可用，请稍后重试".to_string());
    }

    Ok(result)
}
