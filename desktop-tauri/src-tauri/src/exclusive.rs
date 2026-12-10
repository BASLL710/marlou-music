use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{Decoder as SymDecoder, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};
use tauri::{AppHandle, Emitter};
use wasapi::{
    AudioClient, AudioRenderClient, Direction, Handle, SampleType, ShareMode, WaveFormat,
};

use crate::bass;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExclusiveLoadInfo {
    pub load_id: u64,
    pub current_time: f64,
    pub duration: f64,
    pub sample_rate: u32,
    pub output_rate: u32,
    pub output_bits: u16,
    // Describes sample-rate negotiation only, not DSP, quantization, or bit-perfect playback.
    pub sample_rate_matched: bool,
    pub device_name: String,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ExclusiveStateSnapshot {
    pub load_id: Option<u64>,
    pub playing: bool,
    pub current_time: f64,
    pub duration: f64,
    pub active: bool,
    pub device_name: String,
    pub output_rate: u32,
    pub output_bits: u16,
    pub sample_rate_matched: bool,
}

#[derive(Clone, Copy)]
enum PackFormat {
    F32,
    I32,
    I24In32,
    I24Packed,
    I16,
}

impl PackFormat {
    fn valid_bits(self) -> u16 {
        match self {
            PackFormat::F32 | PackFormat::I32 => 32,
            PackFormat::I24In32 | PackFormat::I24Packed => 24,
            PackFormat::I16 => 16,
        }
    }

    fn bytes_per_sample(self) -> usize {
        match self {
            PackFormat::F32 | PackFormat::I32 | PackFormat::I24In32 => 4,
            PackFormat::I24Packed => 3,
            PackFormat::I16 => 2,
        }
    }
}

/* ---------- 双引擎解码器：Symphonia 优先，APE/DSD/OPUS 走 BASS ---------- */

struct SymphoniaStream {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn SymDecoder>,
    track_id: u32,
    sample_rate: u32,
    time_base: TimeBase,
    start_ts: u64,
    expected_end_ts: Option<u64>,
    decoded_end_ts: u64,
    duration: f64,
    pending: Vec<f32>,
    pending_pos: usize,
    sample_buf: Option<SampleBuffer<f32>>,
    eof: bool,
}

impl SymphoniaStream {
    fn open(path: &str) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("无法读取音频文件：{e}"))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        let extension = Path::new(path).extension().and_then(|e| e.to_str());
        if let Some(ext) = extension {
            hint.with_extension(ext);
        }

        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &MetadataOptions::default(),
            )
            .map_err(|e| format!("无法识别音频格式：{e}"))?;

        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)
            .ok_or("文件中没有可用的音轨")?;

        let track_id = track.id;
        let sample_rate = track
            .codec_params
            .sample_rate
            .filter(|&rate| rate > 0)
            .ok_or("无法读取音频采样率")?;
        let time_base = track
            .codec_params
            .time_base
            .unwrap_or(TimeBase::new(1, sample_rate));
        let duration = track
            .codec_params
            .n_frames
            .map_or(0.0, |ts| seconds(time_base, ts));
        let start_ts = track.codec_params.start_ts;
        // WAV and native FLAC report an exact length when available. Lossy-file durations
        // (notably MP3 without a seek table) may be estimated and cannot prove truncation.
        let exact_length = extension
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wav") || ext.eq_ignore_ascii_case("flac"));
        let expected_end_ts = track
            .codec_params
            .n_frames
            .filter(|&frames| exact_length && frames > 0)
            .and_then(|frames| start_ts.checked_add(frames));

        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|e| format!("无法初始化音频解码器：{e}"))?;

        Ok(Self {
            format,
            decoder,
            track_id,
            sample_rate,
            time_base,
            start_ts,
            expected_end_ts,
            decoded_end_ts: start_ts,
            duration,
            pending: Vec::new(),
            pending_pos: 0,
            sample_buf: None,
            eof: false,
        })
    }

    // Only called on a fresh decoder. Some demuxers mutate position even when seek fails.
    fn seek_new_stream(&mut self, secs: f64) -> Result<f64, String> {
        let absolute = secs + seconds(self.time_base, self.start_ts);
        let seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::new(absolute.trunc() as u64, absolute.fract()),
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| format!("音频定位失败：{e}"))?;
        self.decoder.reset();
        self.decoded_end_ts = seeked.actual_ts;
        // Confirm we can actually read at the new packet (e.g. a truncated WAV can still
        // seek past the physical end of its file without the OS reporting an error).
        if !self.decode_next_packet()? {
            return Err("所选位置没有可解码的音频".to_string());
        }
        Ok(seconds(
            self.time_base,
            seeked.actual_ts.saturating_sub(self.start_ts),
        ))
    }

    fn decode_next_packet(&mut self) -> Result<bool, String> {
        self.pending.clear();
        self.pending_pos = 0;

        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(err) => {
                    symphonia_end(err, self.decoded_end_ts, self.expected_end_ts)?;
                    self.eof = true;
                    return Ok(false);
                }
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            let decoded = self
                .decoder
                .decode(&packet)
                .map_err(|e| format!("音频解码失败：{e}"))?;

            let frames = decoded.frames();
            if frames == 0 {
                continue;
            }

            let spec = *decoded.spec();
            if spec.rate != self.sample_rate {
                return Err("音轨中途改变了采样率，无法继续独占播放".to_string());
            }
            let ch = spec.channels.count().max(1);

            let need_realloc = match &self.sample_buf {
                Some(sb) => sb.capacity() < frames * ch,
                None => true,
            };
            if need_realloc {
                self.sample_buf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
            }

            if let Some(sb) = &mut self.sample_buf {
                match decoded {
                    AudioBufferRef::F32(b) => sb.copy_interleaved_ref(AudioBufferRef::F32(b)),
                    other => sb.copy_interleaved_ref(other),
                }
                let src = sb.samples();
                self.pending.reserve(frames * 2);
                if ch == 2 {
                    self.pending.extend_from_slice(&src[..frames * 2]);
                } else if ch == 1 {
                    for &s in &src[..frames] {
                        self.pending.push(s);
                        self.pending.push(s);
                    }
                } else {
                    for f in 0..frames {
                        let base = f * ch;
                        let mut l = 0.0f32;
                        let mut r = 0.0f32;
                        let mut lc = 0usize;
                        let mut rc = 0usize;
                        for c in 0..ch {
                            if c % 2 == 0 {
                                l += src[base + c];
                                lc += 1;
                            } else {
                                r += src[base + c];
                                rc += 1;
                            }
                        }
                        let lv = if lc > 0 { l / lc as f32 } else { 0.0 };
                        let rv = if rc > 0 { r / rc as f32 } else { lv };
                        self.pending.push(lv);
                        self.pending.push(rv);
                    }
                }
                self.decoded_end_ts = packet.ts().saturating_add(packet.dur());
                return Ok(true);
            }
        }
    }

    fn read_stereo_f32(&mut self, out: &mut [f32]) -> Result<usize, String> {
        let target_frames = out.len() / 2;
        let mut written_frames = 0;

        while written_frames < target_frames {
            let avail_samples = self.pending.len().saturating_sub(self.pending_pos);
            if avail_samples >= 2 {
                let avail_frames = avail_samples / 2;
                let take = avail_frames.min(target_frames - written_frames);
                let src_slice = &self.pending[self.pending_pos..self.pending_pos + take * 2];
                out[written_frames * 2..(written_frames + take) * 2].copy_from_slice(src_slice);
                self.pending_pos += take * 2;
                written_frames += take;
            } else if self.eof || !self.decode_next_packet()? {
                break;
            }
        }

        Ok(written_frames)
    }
}

fn seconds(base: TimeBase, ts: u64) -> f64 {
    let time = base.calc_time(ts);
    time.seconds as f64 + time.frac
}

fn symphonia_end(
    error: SymError,
    decoded_end_ts: u64,
    expected_end_ts: Option<u64>,
) -> Result<(), String> {
    match error {
        SymError::IoError(err)
            if err.kind() == std::io::ErrorKind::UnexpectedEof
                && err.to_string() == "end of stream" =>
        {
            if expected_end_ts.is_some_and(|end| decoded_end_ts < end) {
                Err("音频文件在预期结束前中断，可能未下载完整或已损坏".to_string())
            } else {
                // Symphonia's end_of_stream_error sentinel is distinct from short
                // reads such as "failed to fill whole buffer" or "buffer underrun".
                Ok(())
            }
        }
        err => Err(format!("读取音频数据失败：{err}")),
    }
}

enum AudioDecoder {
    Symphonia(SymphoniaStream),
    Bass(bass::PcmStream),
}

impl AudioDecoder {
    fn open(path: &str, start_secs: f64) -> Result<(Self, f64), String> {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let prefer_bass = matches!(ext.as_str(), "ape" | "dsf" | "dff" | "opus");
        let sym = || SymphoniaStream::open(path).map(Self::Symphonia);
        let bass = || bass::PcmStream::open_exclusive(path).map(Self::Bass);
        let opened = if prefer_bass {
            bass().or_else(|first| sym().map_err(|second| format!("{first}；{second}")))
        } else {
            sym().or_else(|first| bass().map_err(|second| format!("{first}；{second}")))
        }?;
        // Do not report that a resume succeeded just because the file opened.
        opened.at_position(start_secs)
    }

    fn sample_rate(&self) -> u32 {
        match self {
            AudioDecoder::Symphonia(s) => s.sample_rate,
            AudioDecoder::Bass(stream) => stream.freq,
        }
    }

    fn duration(&self) -> f64 {
        match self {
            AudioDecoder::Symphonia(s) => s.duration,
            AudioDecoder::Bass(stream) => stream.duration(),
        }
    }

    fn replacement_at(&self, path: &str, secs: f64) -> Result<(Self, f64), String> {
        let fresh = match self {
            Self::Symphonia(_) => Self::Symphonia(SymphoniaStream::open(path)?),
            Self::Bass(_) => Self::Bass(bass::PcmStream::open_exclusive(path)?),
        };
        if fresh.sample_rate() != self.sample_rate() {
            return Err("音频文件的采样率已改变，请重新打开此歌曲".to_string());
        }
        fresh.at_position(secs)
    }

    fn at_position(mut self, secs: f64) -> Result<(Self, f64), String> {
        let target = seek_target(secs, self.duration(), self.sample_rate())?;
        let actual = if target == 0.0 {
            0.0 // A fresh stream is already positioned at its beginning.
        } else {
            match &mut self {
                Self::Symphonia(s) => s.seek_new_stream(target)?,
                Self::Bass(stream) => stream.seek(target)?,
            }
        };
        Ok((self, actual))
    }

    fn read_stereo_f32(&mut self, out: &mut [f32]) -> Result<usize, String> {
        match self {
            AudioDecoder::Symphonia(s) => s.read_stereo_f32(out),
            AudioDecoder::Bass(stream) => stream.read_stereo_f32(out),
        }
    }
}

fn seek_target(secs: f64, duration: f64, sample_rate: u32) -> Result<f64, String> {
    if !secs.is_finite() {
        return Err("无效的播放位置".to_string());
    }
    let mut target = secs.max(0.0);
    if duration > 0.0 {
        // Many decoders cannot seek to the timestamp just *after* the last sample.
        target = target.min((duration - 1.0 / f64::from(sample_rate)).max(0.0));
    }
    if target >= f64::from(u32::MAX) {
        return Err("播放位置超出范围".to_string());
    }
    Ok(target)
}

/* ---------- 轻量高质量立体声线性重采样（仅当设备硬件不支持原始采样率时启用） ---------- */

struct LinearResampler {
    src_rate: u32,
    dst_rate: u32,
    step: f64,
    frac: f64,
    prev_l: f32,
    prev_r: f32,
    buf: Vec<f32>,
    buf_pos: usize,
    buf_frames: usize,
    eof: bool,
}

impl LinearResampler {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate,
            dst_rate,
            step: src_rate as f64 / dst_rate.max(1) as f64,
            frac: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            buf: vec![0.0; 4096 * 2],
            buf_pos: 0,
            buf_frames: 0,
            eof: false,
        }
    }

    fn reset(&mut self) {
        self.frac = 0.0;
        self.prev_l = 0.0;
        self.prev_r = 0.0;
        self.buf_pos = 0;
        self.buf_frames = 0;
        self.eof = false;
    }

    fn read_frames(
        &mut self,
        decoder: &mut AudioDecoder,
        out: &mut [f32],
    ) -> Result<usize, String> {
        if self.src_rate == self.dst_rate {
            return decoder.read_stereo_f32(out);
        }

        let target = out.len() / 2;
        let mut written = 0;

        while written < target {
            while self.frac >= 1.0 || self.buf_pos >= self.buf_frames {
                if self.buf_pos >= self.buf_frames {
                    if self.eof {
                        return Ok(written);
                    }
                    let got = decoder.read_stereo_f32(&mut self.buf)?;
                    if got == 0 {
                        self.eof = true;
                        return Ok(written);
                    }
                    self.buf_pos = 0;
                    self.buf_frames = got;
                }
                if self.frac >= 1.0 {
                    let advance = self.frac.floor() as usize;
                    let can = (self.buf_frames - self.buf_pos).min(advance);
                    let last = self.buf_pos + can - 1;
                    self.prev_l = self.buf[last * 2];
                    self.prev_r = self.buf[last * 2 + 1];
                    self.buf_pos += can;
                    self.frac -= can as f64;
                }
            }

            let cur_l = self.buf[self.buf_pos * 2];
            let cur_r = self.buf[self.buf_pos * 2 + 1];
            let t = self.frac as f32;
            out[written * 2] = self.prev_l + (cur_l - self.prev_l) * t;
            out[written * 2 + 1] = self.prev_r + (cur_r - self.prev_r) * t;
            written += 1;
            self.frac += self.step;
        }

        Ok(written)
    }
}

/* ---------- WASAPI Exclusive 会话协商与硬件写入 ---------- */

struct WasapiSession {
    client: AudioClient,
    render: AudioRenderClient,
    event: Handle,
    buffer_frames: usize,
    pack: PackFormat,
    output_rate: u32,
    device_name: String,
    started: bool,
}

impl WasapiSession {
    fn start(&mut self) -> Result<(), String> {
        // Prefill one silent buffer to avoid an audible pop on startup.
        let silence = vec![0; self.buffer_frames * 2 * self.pack.bytes_per_sample()];
        self.render
            .write_to_device(self.buffer_frames, &silence, None)
            .map_err(|e| friendly_wasapi_error("无法填充独占音频缓冲", &e))?;
        self.client
            .start_stream()
            .map_err(|e| friendly_wasapi_error("无法启动独占音频设备", &e))?;
        self.started = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), String> {
        if self.started {
            self.client
                .stop_stream()
                .map_err(|e| friendly_wasapi_error("关闭独占音频设备失败", &e))?;
            self.started = false;
        }
        Ok(())
    }

    fn flush_for_seek(&mut self) -> Result<(), String> {
        self.stop()?;
        self.client
            .reset_stream()
            .map_err(|e| friendly_wasapi_error("无法清空独占音频缓冲", &e))?;
        // Clear an auto-reset event from the old stream before starting it again.
        let _ = self.event.wait_for_event(0);
        self.start()
    }
}

impl Drop for WasapiSession {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn build_rate_candidates(src_rate: u32) -> Vec<u32> {
    let mut rates = vec![src_rate];
    for &r in &[192_000, 96_000, 88_200, 48_000, 44_100] {
        if !rates.contains(&r) {
            rates.push(r);
        }
    }
    rates
}

fn wasapi_hresult(err: &wasapi::WasapiError) -> Option<u32> {
    match err {
        wasapi::WasapiError::Windows(err) => Some(err.code().0 as u32),
        _ => None,
    }
}

fn friendly_wasapi_error(action: &str, err: &wasapi::WasapiError) -> String {
    match wasapi_hresult(err) {
        Some(0x8889_000a) => "音频设备正被占用，请关闭占用程序后重试".to_string(),
        Some(0x8889_000e) => "当前耳机未允许独占模式：请在 Windows 声音设置 → 设备属性 → 高级 中勾选「允许应用程序独占控制该设备」".to_string(),
        Some(0x8889_0004 | 0x8889_0026) => "独占音频设备已断开或切换".to_string(),
        Some(0x8889_0010) => "Windows 音频服务未运行".to_string(),
        _ => format!("{action}（{err}）"),
    }
}

fn open_exclusive_session(src_rate: u32) -> Result<WasapiSession, String> {
    let device = wasapi::get_default_device(&Direction::Render)
        .map_err(|e| format!("未找到默认音频输出设备：{e}"))?;
    let device_name = device
        .get_friendlyname()
        .unwrap_or_else(|_| "默认音频设备".to_string());

    let rates = build_rate_candidates(src_rate);
    let formats: [(usize, usize, SampleType, PackFormat); 5] = [
        (32, 32, SampleType::Float, PackFormat::F32),
        (32, 24, SampleType::Int, PackFormat::I24In32),
        (32, 32, SampleType::Int, PackFormat::I32),
        (24, 24, SampleType::Int, PackFormat::I24Packed),
        (16, 16, SampleType::Int, PackFormat::I16),
    ];

    let probe_client = device
        .get_iaudioclient()
        .map_err(|e| friendly_wasapi_error("无法访问音频设备", &e))?;

    let mut negotiated: Option<(WaveFormat, PackFormat, u32)> = None;
    'outer: for &rate in &rates {
        for &(store_bits, valid_bits, ref sample_type, pack) in &formats {
            let candidate =
                WaveFormat::new(store_bits, valid_bits, sample_type, rate as usize, 2, None);
            // The driver-quirk helper returns UnsupportedFormat for all probe failures,
            // including an unplugged, unavailable or disabled endpoint. Keep those errors.
            let accepted = match probe_client.is_supported(&candidate, &ShareMode::Exclusive) {
                Ok(_) => Some(candidate),
                Err(e)
                    if matches!(
                        wasapi_hresult(&e),
                        Some(0x8889_0004 | 0x8889_000a | 0x8889_000e | 0x8889_0010 | 0x8889_0026)
                    ) =>
                {
                    return Err(friendly_wasapi_error("无法查询独占音频格式", &e));
                }
                Err(_) => probe_client
                    .is_supported_exclusive_with_quirks(&candidate)
                    .ok(),
            };
            if let Some(accepted) = accepted {
                let output_rate = accepted.get_samplespersec();
                let pack = if matches!(pack, PackFormat::I24In32)
                    && accepted.get_validbitspersample() == 0
                {
                    // A legacy WAVEFORMATEX with 32-bit PCM has no 24-valid-bits field.
                    PackFormat::I32
                } else {
                    pack
                };
                negotiated = Some((accepted, pack, output_rate));
                break 'outer;
            }
        }
    }
    drop(probe_client);

    let (wave_fmt, pack, output_rate) = negotiated.ok_or_else(|| {
        "当前音频设备不支持 WASAPI 独占模式（请检查 Windows 声音高级设置中是否允许独占控制）"
            .to_string()
    })?;

    // 依次尝试对齐 128 字节的 ~20ms 周期与默认周期，兼容 Realtek / USB DAC 各种驱动对齐要求
    let mut last_err = None;
    for align in [Some(128u32), None] {
        let mut client = device
            .get_iaudioclient()
            .map_err(|e| friendly_wasapi_error("无法访问音频设备", &e))?;
        let (def_period, min_period) = client.get_periods().unwrap_or((200_000, 100_000));
        let desired = def_period.max(min_period).max(200_000);
        let period = client
            .calculate_aligned_period_near(desired, align, &wave_fmt)
            .unwrap_or(def_period.max(min_period));

        match client.initialize_client(
            &wave_fmt,
            period,
            &Direction::Render,
            &ShareMode::Exclusive,
            false,
        ) {
            Ok(()) => {
                let event = client
                    .set_get_eventhandle()
                    .map_err(|e| friendly_wasapi_error("无法创建独占音频事件", &e))?;
                let buffer_frames = client
                    .get_bufferframecount()
                    .map_err(|e| friendly_wasapi_error("无法查询独占音频缓冲", &e))?
                    as usize;
                if buffer_frames == 0 {
                    return Err("独占音频设备返回了空缓冲".to_string());
                }
                let render = client
                    .get_audiorenderclient()
                    .map_err(|e| friendly_wasapi_error("无法获取独占音频输出", &e))?;

                return Ok(WasapiSession {
                    client,
                    render,
                    event,
                    buffer_frames,
                    pack,
                    output_rate,
                    device_name,
                    started: false,
                });
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    Err(last_err.map_or_else(
        || "无法开启耳机独占模式".to_string(),
        |e| friendly_wasapi_error("无法开启耳机独占模式", &e),
    ))
}

fn pack_stereo_samples(src: &[f32], frames: usize, gain: f32, pack: PackFormat, out: &mut Vec<u8>) {
    let bps = pack.bytes_per_sample();
    out.clear();
    out.reserve(frames * 2 * bps);

    let unity = (gain - 1.0).abs() < 1e-6;
    for i in 0..(frames * 2) {
        let s = if unity { src[i] } else { src[i] * gain }.clamp(-1.0, 1.0);

        match pack {
            PackFormat::F32 => out.extend_from_slice(&s.to_le_bytes()),
            PackFormat::I32 => {
                let v = (s as f64 * 2_147_483_647.0).round() as i32;
                out.extend_from_slice(&v.to_le_bytes());
            }
            PackFormat::I24In32 => {
                let v24 = (s as f64 * 8_388_607.0).round() as i32;
                let shifted = v24 << 8;
                out.extend_from_slice(&shifted.to_le_bytes());
            }
            PackFormat::I24Packed => {
                let v24 = (s as f64 * 8_388_607.0).round() as i32;
                let b = v24.to_le_bytes();
                out.extend_from_slice(&b[0..3]);
            }
            PackFormat::I16 => {
                let v = (s * 32_767.0).round() as i16;
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
}

/* ---------- 独占播放常驻引擎线程与指令控制 ---------- */

enum Cmd {
    Load {
        path: String,
        start_secs: f64,
        autoplay: bool,
        load_id: u64,
        reply: mpsc::Sender<Result<ExclusiveLoadInfo, String>>,
    },
    Play {
        reply: mpsc::Sender<Result<(), String>>,
    },
    Pause {
        reply: mpsc::Sender<Result<(), String>>,
    },
    Seek {
        secs: f64,
        reply: mpsc::Sender<Result<f64, String>>,
    },
    Stop {
        reply: Option<mpsc::Sender<Result<(), String>>>,
    },
}

struct Shared {
    snapshot: Mutex<ExclusiveStateSnapshot>,
    volume_bits: AtomicU32,
    muted: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            snapshot: Mutex::new(ExclusiveStateSnapshot::default()),
            volume_bits: AtomicU32::new(0.8f32.to_bits()),
            muted: AtomicBool::new(false),
        }
    }

    fn update(&self, f: impl FnOnce(&mut ExclusiveStateSnapshot)) {
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut snapshot);
    }

    fn snapshot(&self) -> ExclusiveStateSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
        }
    }
}

struct LoadedTrack {
    path: String,
    load_id: u64,
    decoder: AudioDecoder,
    duration: f64,
    base_secs: f64,
    written_frames: u64,
    needs_reposition: bool,
    ended: bool,
}

impl LoadedTrack {
    fn open(path: String, load_id: u64, start_secs: f64) -> Result<Self, String> {
        let (decoder, position) = AudioDecoder::open(&path, start_secs)?;
        let duration = decoder.duration();
        Ok(Self {
            path,
            load_id,
            decoder,
            duration,
            base_secs: position,
            written_frames: 0,
            needs_reposition: false,
            ended: false,
        })
    }

    fn prepared_seek(&self, secs: f64) -> Result<(AudioDecoder, f64), String> {
        self.decoder.replacement_at(&self.path, secs)
    }

    fn commit_seek(&mut self, decoder: AudioDecoder, position: f64) {
        self.decoder = decoder;
        self.base_secs = position;
        self.written_frames = 0;
        self.needs_reposition = false;
        self.ended = false;
    }
}

struct RunningOutput {
    session: WasapiSession,
    resampler: LinearResampler,
    last_event: Instant,
    event_deadline: Duration,
    eof_drain_buffers: u8,
}

impl RunningOutput {
    fn start(sample_rate: u32) -> Result<Self, String> {
        let mut session = open_exclusive_session(sample_rate)?;
        session.start()?;
        let buffer_time = session.buffer_frames as f64 / f64::from(session.output_rate);
        Ok(Self {
            resampler: LinearResampler::new(sample_rate, session.output_rate),
            session,
            last_event: Instant::now(),
            event_deadline: Duration::from_secs_f64((4.0 * buffer_time + 0.5).max(2.0)),
            eof_drain_buffers: 0,
        })
    }

    fn update_snapshot(&self, snapshot: &mut ExclusiveStateSnapshot) {
        snapshot.playing = true;
        snapshot.device_name.clone_from(&self.session.device_name);
        snapshot.output_bits = self.session.pack.valid_bits();
        snapshot.output_rate = self.session.output_rate;
        snapshot.sample_rate_matched = self.resampler.src_rate == self.resampler.dst_rate;
    }

    fn flush_for_seek(&mut self) -> Result<(), String> {
        self.session.flush_for_seek()?;
        self.resampler.reset();
        self.eof_drain_buffers = 0;
        self.last_event = Instant::now();
        Ok(())
    }

    fn wait_for_buffer(&mut self) -> Result<bool, String> {
        match self.session.event.wait_for_event(40) {
            Ok(()) => {
                self.last_event = Instant::now();
                Ok(true)
            }
            Err(wasapi::WasapiError::EventTimeout) => {
                // Invalidated devices can stop signaling the event entirely. Probe the
                // client on timeout and bound silent stalls even when the probe succeeds.
                self.session
                    .client
                    .get_current_padding()
                    .map_err(|e| friendly_wasapi_error("无法读取独占音频设备状态", &e))?;
                if self.last_event.elapsed() >= self.event_deadline {
                    Err("独占音频设备未响应，请检查耳机连接后重试".to_string())
                } else {
                    Ok(false)
                }
            }
            Err(err) => Err(friendly_wasapi_error("独占音频设备事件失败", &err)),
        }
    }
}

struct Playback {
    shared: Arc<Shared>,
    init_error: Option<String>,
    track: Option<LoadedTrack>,
    output: Option<RunningOutput>,
    float_buf: Vec<f32>,
    byte_buf: Vec<u8>,
}

impl Playback {
    fn new(shared: Arc<Shared>, init_error: Option<String>) -> Self {
        Self {
            shared,
            init_error,
            track: None,
            output: None,
            float_buf: Vec::new(),
            byte_buf: Vec::new(),
        }
    }

    fn load(
        &mut self,
        path: String,
        start_secs: f64,
        autoplay: bool,
        load_id: u64,
    ) -> Result<ExclusiveLoadInfo, String> {
        self.stop()?;
        if let Some(err) = &self.init_error {
            return Err(err.clone());
        }

        let track = LoadedTrack::open(path, load_id, start_secs)?;
        let sample_rate = track.decoder.sample_rate();
        let output = if autoplay {
            Some(RunningOutput::start(sample_rate)?)
        } else {
            None
        };

        // Publish no output rate, bit depth or device until a WASAPI session
        // actually started. A paused track does not hold the device.
        let mut snapshot = ExclusiveStateSnapshot {
            load_id: Some(load_id),
            active: true,
            duration: track.duration,
            current_time: track.base_secs,
            ..ExclusiveStateSnapshot::default()
        };
        if let Some(out) = &output {
            out.update_snapshot(&mut snapshot);
        }
        let info = ExclusiveLoadInfo {
            load_id,
            current_time: snapshot.current_time,
            duration: snapshot.duration,
            sample_rate,
            output_rate: snapshot.output_rate,
            output_bits: snapshot.output_bits,
            sample_rate_matched: snapshot.sample_rate_matched,
            device_name: snapshot.device_name.clone(),
        };

        self.track = Some(track);
        self.output = output;
        self.shared.update(|state| *state = snapshot);
        Ok(info)
    }

    fn play(&mut self) -> Result<(), String> {
        if self.output.is_some() {
            return Ok(());
        }
        if let Some(err) = &self.init_error {
            return Err(err.clone());
        }
        let track = self.track.as_mut().ok_or("没有可播放的曲目")?;
        let replacement = if track.ended {
            Some(track.prepared_seek(0.0)?)
        } else if track.needs_reposition {
            Some(track.prepared_seek(self.shared.snapshot().current_time)?)
        } else {
            None
        };
        let output = RunningOutput::start(track.decoder.sample_rate())?;

        if let Some((decoder, current_time)) = replacement {
            track.commit_seek(decoder, current_time);
        }
        self.shared.update(|state| {
            state.current_time = track.base_secs;
            output.update_snapshot(state);
        });
        self.output = Some(output);
        Ok(())
    }

    fn seek(&mut self, secs: f64) -> Result<f64, String> {
        let track = self.track.as_mut().ok_or("没有可定位的曲目")?;
        // Prepare the new decoder first. Neither the current decoder, queued output,
        // play head, nor EOF counters move on a failed seek.
        let (decoder, actual) = track.prepared_seek(secs)?;
        if let Some(output) = &mut self.output {
            if let Err(err) = output.flush_for_seek() {
                self.fail_output(&err);
                return Err(err);
            }
        }
        track.commit_seek(decoder, actual);
        self.shared.update(|state| state.current_time = actual);
        Ok(actual)
    }

    fn release_output(&mut self) -> Result<(), String> {
        let result = self
            .output
            .take()
            .map_or(Ok(()), |mut output| output.session.stop());
        self.shared.update(|state| {
            state.playing = false;
            state.device_name.clear();
            state.output_rate = 0;
            state.output_bits = 0;
            state.sample_rate_matched = false;
        });
        result
    }

    fn pause(&mut self) -> Result<(), String> {
        if self.output.is_some() {
            if let Some(track) = &mut self.track {
                // The resampler may have decoded more PCM than we submitted.
                track.needs_reposition = true;
            }
        }
        self.release_output()
    }

    fn stop(&mut self) -> Result<(), String> {
        let result = self.release_output();
        self.track = None;
        self.shared
            .update(|state| *state = ExclusiveStateSnapshot::default());
        result
    }

    fn fail_output(&mut self, message: &str) {
        // A final Stop may fail after already dropping the output; either way,
        // don't reuse a decoder that could have read ahead of submitted samples.
        if let Some(track) = &mut self.track {
            track.needs_reposition = true;
        }
        let _ = self.release_output();
        let state = self.shared.snapshot();
        if let Some(load_id) = state.load_id {
            emit_event(
                "exclusive-error",
                serde_json::json!({
                    "loadId": load_id, "currentTime": state.current_time, "message": message,
                }),
            );
        }
    }

    fn finish_track(&mut self) -> Result<(), String> {
        self.release_output()?;
        if let Some(track) = &mut self.track {
            track.ended = true;
            self.shared.update(|state| {
                if track.duration > 0.0 {
                    state.current_time = track.duration;
                }
            });
            emit_event(
                "exclusive-ended",
                serde_json::json!({
                    "loadId": track.load_id, "currentTime": self.shared.snapshot().current_time,
                }),
            );
        }
        Ok(())
    }

    // true indicates that the decoder reached a normal EOF and the buffers drained.
    // A decode or device failure takes the separate Err path instead of auto-advancing.
    fn render_buffer(&mut self) -> Result<bool, String> {
        let output = self.output.as_mut().ok_or("独占音频输出未就绪")?;
        let track = self.track.as_mut().ok_or("缺少独占播放的曲目")?;
        let frames = output.session.buffer_frames;
        self.float_buf.resize(frames * 2, 0.0);
        let got = if output.eof_drain_buffers > 0 {
            0
        } else {
            output
                .resampler
                .read_frames(&mut track.decoder, &mut self.float_buf)?
        };
        self.float_buf[got * 2..].fill(0.0);

        pack_stereo_samples(
            &self.float_buf,
            frames,
            self.shared.gain(),
            output.session.pack,
            &mut self.byte_buf,
        );
        output
            .session
            .render
            .write_to_device(frames, &self.byte_buf, None)
            .map_err(|e| friendly_wasapi_error("写入独占音频设备失败", &e))?;

        if got > 0 {
            track.written_frames = track.written_frames.saturating_add(got as u64);
            let pos = track.base_secs
                + track.written_frames as f64 / f64::from(output.session.output_rate);
            let pos = if track.duration > 0.0 {
                pos.min(track.duration)
            } else {
                pos
            };
            self.shared.update(|state| state.current_time = pos);
            Ok(false)
        } else {
            // Drain two buffers so the last samples finish before advancing tracks.
            output.eof_drain_buffers += 1;
            Ok(output.eof_drain_buffers >= 2)
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Load {
                path,
                start_secs,
                autoplay,
                load_id,
                reply,
            } => {
                let _ = reply.send(self.load(path, start_secs, autoplay, load_id));
            }
            Cmd::Play { reply } => {
                let _ = reply.send(self.play());
            }
            Cmd::Pause { reply } => {
                let _ = reply.send(self.pause());
            }
            Cmd::Seek { secs, reply } => {
                let _ = reply.send(self.seek(secs));
            }
            Cmd::Stop { reply } => {
                let result = self.stop();
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
        }
    }
}

struct EngineHandle {
    tx: mpsc::Sender<Cmd>,
    shared: Arc<Shared>,
}

static ENGINE: OnceLock<Result<EngineHandle, String>> = OnceLock::new();
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

pub fn init(app: AppHandle) {
    let _ = APP_HANDLE.set(app);
    let _ = engine();
}

fn engine() -> Result<&'static EngineHandle, String> {
    ENGINE
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            let shared = Arc::new(Shared::new());
            let shared_thread = Arc::clone(&shared);
            thread::Builder::new()
                .name("wasapi-exclusive".to_string())
                .spawn(move || run_engine(rx, shared_thread))
                .map_err(|e| format!("无法启动独占音频线程：{e}"))?;
            Ok(EngineHandle { tx, shared })
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn emit_event(name: &str, payload: serde_json::Value) {
    if let Some(app) = APP_HANDLE.get() {
        let _ = app.emit(name, payload);
    }
}

fn run_engine(rx: mpsc::Receiver<Cmd>, shared: Arc<Shared>) {
    let init = wasapi::initialize_mta().ok();
    let init_error = init
        .as_ref()
        .err()
        .map(|e| format!("无法初始化 Windows 独占音频：{e}"));
    let mut playback = Playback::new(shared, init_error);

    loop {
        if playback.output.is_none() {
            // No running WASAPI session: wait without polling or holding the audio device.
            match rx.recv() {
                Ok(cmd) => playback.handle(cmd),
                Err(_) => break,
            }
            continue;
        }

        // Process commands before waiting. If a command changes the session, we must wait
        // on that session's event, not write to it on a now-obsolete event from the old one.
        while let Ok(cmd) = rx.try_recv() {
            playback.handle(cmd);
            if playback.output.is_none() {
                break;
            }
        }

        let Some(output) = &mut playback.output else {
            continue;
        };
        let result = match output.wait_for_buffer() {
            Ok(true) => playback.render_buffer().and_then(|ended| {
                if ended {
                    playback.finish_track()
                } else {
                    Ok(())
                }
            }),
            Ok(false) => Ok(()),
            Err(err) => Err(err),
        };
        if let Err(message) = result {
            playback.fail_output(&message);
        }
    }

    drop(playback);
    if init.is_ok() {
        wasapi::deinitialize();
    }
}

fn request<T>(command: impl FnOnce(mpsc::Sender<Result<T, String>>) -> Cmd) -> Result<T, String> {
    let (reply, result) = mpsc::channel();
    engine()?
        .tx
        .send(command(reply))
        .map_err(|_| "独占音频引擎未运行".to_string())?;
    result
        .recv()
        .map_err(|_| "独占音频引擎无响应".to_string())?
}

pub fn load(
    path: String,
    start_secs: f64,
    autoplay: bool,
    load_id: u64,
) -> Result<ExclusiveLoadInfo, String> {
    request(|reply| Cmd::Load {
        path,
        start_secs,
        autoplay,
        load_id,
        reply,
    })
}

pub fn play() -> Result<(), String> {
    request(|reply| Cmd::Play { reply })
}

pub fn pause() -> Result<(), String> {
    request(|reply| Cmd::Pause { reply })
}

pub fn seek(secs: f64) -> Result<f64, String> {
    request(|reply| Cmd::Seek { secs, reply })
}

pub fn set_volume(volume: f32, muted: bool) {
    if let Ok(engine) = engine() {
        if volume.is_finite() {
            engine
                .shared
                .volume_bits
                .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        }
        engine.shared.muted.store(muted, Ordering::Relaxed);
    }
}

pub fn stop() -> Result<(), String> {
    request(|reply| Cmd::Stop { reply: Some(reply) })
}

pub fn request_stop() {
    if let Ok(engine) = engine() {
        let _ = engine.tx.send(Cmd::Stop { reply: None });
    }
}

pub fn state() -> ExclusiveStateSnapshot {
    engine().map_or_else(
        |_| ExclusiveStateSnapshot::default(),
        |engine| engine.shared.snapshot(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    const RATE: u32 = 8_000;
    static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);

    struct TestAudio(PathBuf);

    impl TestAudio {
        fn from_bytes(ext: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "marlou-exclusive-{}-{}.{ext}",
                std::process::id(),
                NEXT_FILE.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::write(&path, bytes).expect("write test audio");
            Self(path)
        }

        fn wave(declared: u32, present: u32) -> Self {
            let mut bytes = Vec::new();
            let data_len = declared * 4;
            bytes.extend(b"RIFF");
            bytes.extend((36 + data_len).to_le_bytes());
            bytes.extend(b"WAVEfmt ");
            bytes.extend(16u32.to_le_bytes()); // Size of the PCM format description.
            bytes.extend(1u16.to_le_bytes()); // PCM.
            bytes.extend(2u16.to_le_bytes()); // Stereo.
            bytes.extend(RATE.to_le_bytes());
            bytes.extend((RATE * 4).to_le_bytes());
            bytes.extend(4u16.to_le_bytes());
            bytes.extend(16u16.to_le_bytes());
            bytes.extend(b"data");
            bytes.extend(data_len.to_le_bytes());
            for frame in 0..present {
                let value = (frame % 10_000) as i16;
                bytes.extend(value.to_le_bytes());
                bytes.extend((-value).to_le_bytes());
            }
            Self::from_bytes("wav", &bytes)
        }

        fn as_str(&self) -> &str {
            self.0.to_str().expect("test audio path")
        }
    }

    impl Drop for TestAudio {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn valid_wav_decodes_all_frames_before_natural_end() {
        let wav = TestAudio::wave(2_400, 2_400);
        let mut decoder = SymphoniaStream::open(wav.as_str()).unwrap();
        let mut block = [0.0; 2 * 137];
        let mut decoded = 0;
        loop {
            let got = decoder.read_stereo_f32(&mut block).unwrap();
            if got == 0 {
                break;
            }
            decoded += got;
        }
        assert_eq!(decoded, 2_400);
        assert_eq!(decoder.read_stereo_f32(&mut block), Ok(0));
    }

    #[test]
    fn demo_mp3_can_seek_and_finish_without_decoding_error() {
        let mp3 = TestAudio::from_bytes(
            "mp3",
            include_bytes!("../../../music-player/demo/audio/01.mp3"),
        );
        let (mut decoder, position) = AudioDecoder::open(mp3.as_str(), 4.0).unwrap();
        assert!((3.0..=4.0).contains(&position), "{position}");
        let mut block = [0.0; 4096];
        let mut decoded = 0;
        loop {
            let got = decoder.read_stereo_f32(&mut block).unwrap();
            if got == 0 {
                break;
            }
            decoded += got;
        }
        assert!(decoded > decoder.sample_rate() as usize);
    }

    #[test]
    fn truncated_wav_is_an_error_at_native_and_resampled_rates() {
        let wav = TestAudio::wave(9_600, 6_000);
        for rate in [RATE, 48_000] {
            let (mut decoder, _) = AudioDecoder::open(wav.as_str(), 0.0).unwrap();
            let mut resampler = LinearResampler::new(RATE, rate);
            let mut buffer = [0.0; 2 * 480];
            let error = loop {
                match resampler.read_frames(&mut decoder, &mut buffer) {
                    Ok(frames) if frames > 0 => {}
                    Ok(_) => panic!("a truncated file was treated as a natural EOF"),
                    Err(error) => break error,
                }
            };
            assert!(error.contains("中断") || error.contains("读取"), "{error}");
        }
    }

    #[test]
    fn failed_replacement_seek_keeps_previous_playhead_and_decoder() {
        let wav = TestAudio::wave(16_000, 8_000);
        let shared = Arc::new(Shared::new());
        let mut playback = Playback::new(Arc::clone(&shared), None);
        playback
            .load(wav.as_str().to_string(), 0.0, false, 42)
            .unwrap();
        let initial = playback.seek(0.45).unwrap();
        let track = playback.track.as_mut().unwrap();
        let mut first = [0.0; 2];
        assert_eq!(track.decoder.read_stereo_f32(&mut first), Ok(1));
        let before = shared.snapshot();

        assert!(playback.seek(1.5).is_err());
        assert!(playback.seek(f64::NAN).is_err());
        let after = shared.snapshot();
        assert_eq!(before.load_id, after.load_id);
        assert_eq!(before.current_time, after.current_time);
        assert_eq!(initial, after.current_time);
        assert_eq!(playback.track.as_ref().unwrap().base_secs, initial);

        let mut next = [0.0; 2];
        assert_eq!(
            playback
                .track
                .as_mut()
                .unwrap()
                .decoder
                .read_stereo_f32(&mut next),
            Ok(1)
        );
        let sample_advance = next[0] - first[0];
        assert!((sample_advance - 1.0 / 32_768.0).abs() < 1e-7);
    }

    #[test]
    fn confirmed_position_and_paused_output_metadata_are_honest() {
        let wav = TestAudio::wave(8_000, 8_000);
        let shared = Arc::new(Shared::new());
        let mut playback = Playback::new(Arc::clone(&shared), None);
        let info = playback
            .load(wav.as_str().to_string(), 0.333, false, 12)
            .unwrap();
        let position = info.current_time;
        assert!((0.25..=0.333).contains(&position));
        assert_eq!(position, shared.snapshot().current_time);
        let json = serde_json::to_value(info).unwrap();
        assert_eq!(json["loadId"], 12);
        assert_eq!(json["sampleRate"], RATE);
        assert_eq!(json["sampleRateMatched"], false);
        assert_eq!(json["outputRate"], 0);
        assert_eq!(json["outputBits"], 0);
        assert!(json.get("bitPerfect").is_none());
        playback.pause().unwrap();
        assert_eq!(shared.snapshot().load_id, Some(12));
        playback.stop().unwrap();
        assert_eq!(shared.snapshot().load_id, None);
        assert!(!shared.snapshot().active);
        assert_eq!(shared.snapshot().current_time, 0.0);
    }

    #[test]
    fn io_or_decode_errors_do_not_complete_playback() {
        assert!(symphonia_end(SymError::DecodeError("corrupted packet"), 100, None).is_err());
        let denied = SymError::IoError(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(symphonia_end(denied, 100, None).is_err());
        let failed_read = SymError::IoError(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "failed to fill whole buffer",
        ));
        assert!(symphonia_end(failed_read, 100, None).is_err());
        let eof = || symphonia::core::errors::end_of_stream_error::<()>().unwrap_err();
        assert!(symphonia_end(eof(), 100, Some(200)).is_err());
        assert_eq!(symphonia_end(eof(), 100, Some(100)), Ok(()));
    }

    #[test]
    fn rejected_start_position_does_not_publish_a_loaded_track() {
        let wav = TestAudio::wave(16_000, 8_000);
        let shared = Arc::new(Shared::new());
        let mut playback = Playback::new(Arc::clone(&shared), None);
        playback
            .load(wav.as_str().to_string(), 0.0, false, 7)
            .unwrap();
        assert!(playback
            .load(wav.as_str().to_string(), 1.5, false, 8)
            .is_err());
        assert!(!shared.snapshot().active);
        assert_eq!(shared.snapshot().load_id, None);
        assert_eq!(shared.snapshot().current_time, 0.0);
    }
}
