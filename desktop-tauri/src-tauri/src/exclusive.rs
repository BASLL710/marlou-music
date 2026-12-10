use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;

use serde::Serialize;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{Decoder as SymDecoder, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;
use tauri::{AppHandle, Emitter};
use wasapi::{AudioClient, AudioRenderClient, Direction, Handle, SampleType, ShareMode, WaveFormat};

use crate::bass;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExclusiveLoadInfo {
    pub duration: f64,
    pub sample_rate: u32,
    pub output_rate: u32,
    pub output_bits: u16,
    pub bit_perfect: bool,
    pub device_name: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExclusiveStateSnapshot {
    pub playing: bool,
    pub current_time: f64,
    pub duration: f64,
    pub active: bool,
    pub device_name: String,
    pub output_rate: u32,
    pub output_bits: u16,
    pub bit_perfect: bool,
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
    channels: usize,
    duration: f64,
    pending: Vec<f32>,
    pending_pos: usize,
    sample_buf: Option<SampleBuffer<f32>>,
    eof: bool,
}

impl SymphoniaStream {
    fn open(path: &str, start_secs: f64) -> Option<Self> {
        let file = File::open(path).ok()?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) {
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
            .ok()?;

        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)?;

        let track_id = track.id;
        let sample_rate = track.codec_params.sample_rate?;
        let channels = track
            .codec_params
            .channels
            .map(|c| c.count())
            .unwrap_or(2)
            .max(1);

        let duration = match (track.codec_params.n_frames, track.codec_params.time_base) {
            (Some(frames), Some(tb)) => {
                let t = tb.calc_time(frames);
                t.seconds as f64 + t.frac
            }
            (Some(frames), None) if sample_rate > 0 => frames as f64 / sample_rate as f64,
            _ => 0.0,
        };

        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .ok()?;

        let mut stream = Self {
            format,
            decoder,
            track_id,
            sample_rate,
            channels,
            duration,
            pending: Vec::new(),
            pending_pos: 0,
            sample_buf: None,
            eof: false,
        };

        if start_secs > 0.05 {
            stream.seek(start_secs);
        }

        Some(stream)
    }

    fn seek(&mut self, secs: f64) {
        let clamped = secs.max(0.0);
        let whole = clamped.trunc() as u64;
        let frac = clamped.fract();
        let _ = self.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::new(whole, frac),
                track_id: Some(self.track_id),
            },
        );
        self.decoder.reset();
        self.pending.clear();
        self.pending_pos = 0;
        self.eof = false;
    }

    fn decode_next_packet(&mut self) -> bool {
        self.pending.clear();
        self.pending_pos = 0;

        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymError::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    return false;
                }
                Err(_) => {
                    self.eof = true;
                    return false;
                }
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            let decoded = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                Err(SymError::DecodeError(_)) => continue,
                Err(_) => {
                    self.eof = true;
                    return false;
                }
            };

            let frames = decoded.frames();
            if frames == 0 {
                continue;
            }

            let spec = *decoded.spec();
            let ch = spec.channels.count().max(1);
            self.channels = ch;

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
                return true;
            }
        }
    }

    fn read_stereo_f32(&mut self, out: &mut [f32]) -> usize {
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
            } else if self.eof || !self.decode_next_packet() {
                break;
            }
        }

        written_frames
    }
}

enum AudioDecoder {
    Symphonia(SymphoniaStream),
    Bass {
        path: String,
        stream: bass::PcmStream,
        duration: f64,
    },
}

impl AudioDecoder {
    fn open(path: &str, start_secs: f64) -> Result<Self, String> {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let prefer_bass = matches!(ext.as_str(), "ape" | "dsf" | "dff" | "opus");
        if !prefer_bass {
            if let Some(sym) = SymphoniaStream::open(path, start_secs) {
                return Ok(AudioDecoder::Symphonia(sym));
            }
        }

        let dur = bass::duration(path);
        if let Some(stream) = bass::PcmStream::open(path, start_secs) {
            return Ok(AudioDecoder::Bass {
                path: path.to_string(),
                stream,
                duration: dur,
            });
        }

        // 最后尝试一次 Symphonia
        if prefer_bass {
            if let Some(sym) = SymphoniaStream::open(path, start_secs) {
                return Ok(AudioDecoder::Symphonia(sym));
            }
        }

        Err("无法解码该音频文件，请确认文件存在且格式受支持".to_string())
    }

    fn sample_rate(&self) -> u32 {
        match self {
            AudioDecoder::Symphonia(s) => s.sample_rate,
            AudioDecoder::Bass { stream, .. } => stream.freq,
        }
    }

    fn duration(&self) -> f64 {
        match self {
            AudioDecoder::Symphonia(s) => s.duration,
            AudioDecoder::Bass { duration, .. } => *duration,
        }
    }

    fn seek(&mut self, secs: f64) {
        match self {
            AudioDecoder::Symphonia(s) => s.seek(secs),
            AudioDecoder::Bass { path, stream, .. } => {
                if let Some(reopened) = bass::PcmStream::open(path, secs.max(0.0)) {
                    *stream = reopened;
                }
            }
        }
    }

    fn read_stereo_f32(&mut self, out: &mut [f32]) -> usize {
        match self {
            AudioDecoder::Symphonia(s) => s.read_stereo_f32(out),
            AudioDecoder::Bass { stream, .. } => stream.read_stereo_f32(out),
        }
    }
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

    fn read_frames(&mut self, decoder: &mut AudioDecoder, out: &mut [f32]) -> usize {
        if self.src_rate == self.dst_rate {
            return decoder.read_stereo_f32(out);
        }

        let target = out.len() / 2;
        let mut written = 0;

        while written < target {
            while self.frac >= 1.0 || self.buf_pos >= self.buf_frames {
                if self.buf_pos >= self.buf_frames {
                    if self.eof {
                        return written;
                    }
                    let got = decoder.read_stereo_f32(&mut self.buf);
                    if got == 0 {
                        self.eof = true;
                        return written;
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

        written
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
}

impl Drop for WasapiSession {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
        let _ = self.client.reset_stream();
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

fn friendly_wasapi_error(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("8889000a") || lower.contains("in use") || lower.contains("device_in_use") {
        "音频设备正被其他程序独占占用，请关闭占用程序后重试".to_string()
    } else if lower.contains("8889000e") || lower.contains("exclusive_mode_not_allowed") {
        "当前耳机未允许独占模式：请在 Windows 声音设置 → 设备属性 → 高级 中勾选「允许应用程序独占控制该设备」".to_string()
    } else if lower.contains("88890004") || lower.contains("invalidated") {
        "默认音频设备已断开或切换".to_string()
    } else {
        format!("无法开启耳机独占模式（{err}）")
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
        .map_err(|e| friendly_wasapi_error(&e.to_string()))?;

    let mut negotiated: Option<(WaveFormat, PackFormat, u32)> = None;
    'outer: for &rate in &rates {
        for &(store_bits, valid_bits, ref sample_type, pack) in &formats {
            let candidate = WaveFormat::new(store_bits, valid_bits, sample_type, rate as usize, 2, None);
            if let Ok(accepted) = probe_client.is_supported_exclusive_with_quirks(&candidate) {
                negotiated = Some((accepted, pack, rate));
                break 'outer;
            }
        }
    }
    drop(probe_client);

    let (wave_fmt, pack, output_rate) = negotiated.ok_or_else(|| {
        "当前音频设备不支持 WASAPI 独占模式（请检查 Windows 声音高级设置中是否允许独占控制）".to_string()
    })?;

    // 依次尝试对齐 128 字节的 ~20ms 周期与默认周期，兼容 Realtek / USB DAC 各种驱动对齐要求
    let mut last_err = String::new();
    for align in [Some(128u32), None] {
        let mut client = device
            .get_iaudioclient()
            .map_err(|e| friendly_wasapi_error(&e.to_string()))?;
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
                    .map_err(|e| friendly_wasapi_error(&e.to_string()))?;
                let buffer_frames = client
                    .get_bufferframecount()
                    .map_err(|e| friendly_wasapi_error(&e.to_string()))? as usize;
                let render = client
                    .get_audiorenderclient()
                    .map_err(|e| friendly_wasapi_error(&e.to_string()))?;

                return Ok(WasapiSession {
                    client,
                    render,
                    event,
                    buffer_frames,
                    pack,
                    output_rate,
                    device_name,
                });
            }
            Err(err) => {
                last_err = err.to_string();
            }
        }
    }

    Err(friendly_wasapi_error(&last_err))
}

fn pack_stereo_samples(src: &[f32], frames: usize, gain: f32, pack: PackFormat, out: &mut Vec<u8>) {
    let bps = pack.bytes_per_sample();
    out.clear();
    out.reserve(frames * 2 * bps);

    let unity = (gain - 1.0).abs() < 1e-6;
    for i in 0..(frames * 2) {
        let s = if unity {
            src[i]
        } else {
            src[i] * gain
        }
        .clamp(-1.0, 1.0);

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
        reply: mpsc::Sender<Result<ExclusiveLoadInfo, String>>,
    },
    PreloadNext {
        path: Option<String>,
    },
    Play {
        reply: mpsc::Sender<Result<(), String>>,
    },
    Pause,
    Seek {
        secs: f64,
    },
    Stop,
}

struct SharedAtomics {
    playing: AtomicBool,
    active: AtomicBool,
    current_time_bits: AtomicU64,
    duration_bits: AtomicU64,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    gapless_enabled: AtomicBool,
    soft_fade_enabled: AtomicBool,
    output_rate: AtomicU32,
    output_bits: AtomicU32,
    bit_perfect: AtomicBool,
    device_name: Mutex<String>,
}

impl SharedAtomics {
    fn new() -> Self {
        Self {
            playing: AtomicBool::new(false),
            active: AtomicBool::new(false),
            current_time_bits: AtomicU64::new(0.0f64.to_bits()),
            duration_bits: AtomicU64::new(0.0f64.to_bits()),
            volume_bits: AtomicU32::new(0.8f32.to_bits()),
            muted: AtomicBool::new(false),
            gapless_enabled: AtomicBool::new(false),
            soft_fade_enabled: AtomicBool::new(false),
            output_rate: AtomicU32::new(0),
            output_bits: AtomicU32::new(0),
            bit_perfect: AtomicBool::new(false),
            device_name: Mutex::new(String::new()),
        }
    }

    fn set_pos(&self, secs: f64) {
        self.current_time_bits.store(secs.max(0.0).to_bits(), Ordering::Relaxed);
    }

    fn pos(&self) -> f64 {
        f64::from_bits(self.current_time_bits.load(Ordering::Relaxed))
    }

    fn set_duration(&self, secs: f64) {
        self.duration_bits.store(secs.max(0.0).to_bits(), Ordering::Relaxed);
    }

    fn duration(&self) -> f64 {
        f64::from_bits(self.duration_bits.load(Ordering::Relaxed))
    }

    fn gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
        }
    }

    fn snapshot(&self) -> ExclusiveStateSnapshot {
        ExclusiveStateSnapshot {
            playing: self.playing.load(Ordering::Relaxed),
            current_time: self.pos(),
            duration: self.duration(),
            active: self.active.load(Ordering::Relaxed),
            device_name: self.device_name.lock().map(|g| g.clone()).unwrap_or_default(),
            output_rate: self.output_rate.load(Ordering::Relaxed),
            output_bits: self.output_bits.load(Ordering::Relaxed) as u16,
            bit_perfect: self.bit_perfect.load(Ordering::Relaxed),
        }
    }
}

struct EngineHandle {
    tx: mpsc::Sender<Cmd>,
    shared: Arc<SharedAtomics>,
}

static ENGINE: OnceLock<EngineHandle> = OnceLock::new();
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

pub fn init(app: AppHandle) {
    let _ = APP_HANDLE.set(app);
    let _ = engine();
}

fn engine() -> &'static EngineHandle {
    ENGINE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Cmd>();
        let shared = Arc::new(SharedAtomics::new());
        let shared_thread = Arc::clone(&shared);

        thread::Builder::new()
            .name("wasapi-exclusive".to_string())
            .spawn(move || run_engine(rx, shared_thread))
            .expect("无法启动独占音频线程");

        EngineHandle { tx, shared }
    })
}

fn emit_event(name: &str, payload: serde_json::Value) {
    if let Some(app) = APP_HANDLE.get() {
        let _ = app.emit(name, payload);
    }
}

fn run_engine(rx: mpsc::Receiver<Cmd>, shared: Arc<SharedAtomics>) {
    let _ = wasapi::initialize_mta();

    let mut current_path: Option<String> = None;
    let mut next_path: Option<String> = None;
    let mut preloaded_next: Option<(String, AudioDecoder)> = None;
    let mut preload_attempted = false;

    let mut decoder: Option<AudioDecoder> = None;
    let mut session: Option<WasapiSession> = None;
    let mut resampler: Option<LinearResampler> = None;
    let mut played_frames: u64 = 0;
    let mut base_secs: f64 = 0.0;
    let mut eof_drain_buffers: u8 = 0;

    // 柔和淡入/淡出状态（仅在 soft_fade_enabled == true 时启用）
    let mut fade_gain: f32 = 1.0;
    let mut fade_step: f32 = 0.0;
    let mut fading_out_to_pause = false;

    let mut float_buf: Vec<f32> = Vec::new();
    let mut byte_buf: Vec<u8> = Vec::new();

    let start_session = |dec: &AudioDecoder,
                         shared: &Arc<SharedAtomics>|
     -> Result<(WasapiSession, LinearResampler), String> {
        let src_rate = dec.sample_rate().max(8000);
        let sess = open_exclusive_session(src_rate)?;
        let bp = sess.output_rate == src_rate;
        shared.output_rate.store(sess.output_rate, Ordering::Relaxed);
        shared.output_bits.store(sess.pack.valid_bits() as u32, Ordering::Relaxed);
        shared.bit_perfect.store(bp, Ordering::Relaxed);
        if let Ok(mut name) = shared.device_name.lock() {
            *name = sess.device_name.clone();
        }
        let rs = LinearResampler::new(src_rate, sess.output_rate);

        // 先预填一块静音缓冲再启动硬件流，杜绝开启瞬间爆音
        let silence = vec![0u8; sess.buffer_frames * 2 * sess.pack.bytes_per_sample()];
        sess.render
            .write_to_device(sess.buffer_frames, &silence, None)
            .map_err(|e| friendly_wasapi_error(&e.to_string()))?;
        sess.client
            .start_stream()
            .map_err(|e| friendly_wasapi_error(&e.to_string()))?;

        Ok((sess, rs))
    };

    loop {
        // 未播放时阻塞等待指令，零 CPU 占用且完全释放独占设备
        if session.is_none() {
            let cmd = match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            };
            handle_cmd(
                cmd,
                &shared,
                &start_session,
                &mut current_path,
                &mut next_path,
                &mut preloaded_next,
                &mut preload_attempted,
                &mut decoder,
                &mut session,
                &mut resampler,
                &mut played_frames,
                &mut base_secs,
                &mut eof_drain_buffers,
                &mut fade_gain,
                &mut fade_step,
                &mut fading_out_to_pause,
            );
            continue;
        }

        // 播放中先非阻塞处理所有待处理指令
        while let Ok(cmd) = rx.try_recv() {
            handle_cmd(
                cmd,
                &shared,
                &start_session,
                &mut current_path,
                &mut next_path,
                &mut preloaded_next,
                &mut preload_attempted,
                &mut decoder,
                &mut session,
                &mut resampler,
                &mut played_frames,
                &mut base_secs,
                &mut eof_drain_buffers,
                &mut fade_gain,
                &mut fade_step,
                &mut fading_out_to_pause,
            );
            if session.is_none() {
                break;
            }
        }

        let Some(ref sess) = session else {
            continue;
        };

        // 等待 WASAPI 硬件缓冲事件（超时 40ms 以便快速响应暂停/拖动命令）
        match sess.event.wait_for_event(40) {
            Ok(()) => {}
            Err(wasapi::WasapiError::EventTimeout) => continue,
            Err(err) => {
                let msg = friendly_wasapi_error(&err.to_string());
                session = None;
                fading_out_to_pause = false;
                shared.playing.store(false, Ordering::Relaxed);
                emit_event("exclusive-error", serde_json::json!({ "message": msg }));
                continue;
            }
        }

        // 事件触发后再快速消费一次命令，保证切歌/暂停零延迟
        while let Ok(cmd) = rx.try_recv() {
            handle_cmd(
                cmd,
                &shared,
                &start_session,
                &mut current_path,
                &mut next_path,
                &mut preloaded_next,
                &mut preload_attempted,
                &mut decoder,
                &mut session,
                &mut resampler,
                &mut played_frames,
                &mut base_secs,
                &mut eof_drain_buffers,
                &mut fade_gain,
                &mut fade_step,
                &mut fading_out_to_pause,
            );
            if session.is_none() {
                break;
            }
        }

        let (Some(ref sess), Some(ref mut dec), Some(ref mut rs)) =
            (session.as_ref(), decoder.as_mut(), resampler.as_mut())
        else {
            continue;
        };

        // 0ms 无缝连播：开启且接近曲尾 3 秒时预热下一首解码器
        if shared.gapless_enabled.load(Ordering::Relaxed)
            && !preload_attempted
            && preloaded_next.is_none()
            && !fading_out_to_pause
        {
            let dur = shared.duration();
            let pos = shared.pos();
            if dur > 0.0 && dur - pos <= 3.5 {
                if let Some(ref np) = next_path {
                    preload_attempted = true;
                    if let Ok(next_dec) = AudioDecoder::open(np, 0.0) {
                        preloaded_next = Some((np.clone(), next_dec));
                    }
                }
            }
        }

        let frames = sess.buffer_frames;
        if float_buf.len() < frames * 2 {
            float_buf.resize(frames * 2, 0.0);
        }

        let mut got = if eof_drain_buffers > 0 {
            0
        } else {
            rs.read_frames(dec, &mut float_buf[..frames * 2])
        };

        // 0ms 无缝连播：当前曲目到达 EOF 且下一首已预热，在同一缓冲区里无缝衔接！
        let mut gapless_switched = false;
        let mut next_frames_written = 0usize;
        if got < frames
            && eof_drain_buffers == 0
            && !fading_out_to_pause
            && shared.gapless_enabled.load(Ordering::Relaxed)
        {
            if let Some((np, next_dec)) = preloaded_next.take() {
                let next_src_rate = next_dec.sample_rate().max(8000);
                let next_dur = next_dec.duration();
                **dec = next_dec;
                **rs = LinearResampler::new(next_src_rate, sess.output_rate);
                current_path = Some(np.clone());
                next_path = None;
                preload_attempted = false;
                base_secs = 0.0;
                eof_drain_buffers = 0;

                let remain = frames - got;
                if remain > 0 {
                    next_frames_written = rs.read_frames(dec, &mut float_buf[got * 2..frames * 2]);
                    got += next_frames_written;
                }
                let bp = sess.output_rate == next_src_rate;
                shared.bit_perfect.store(bp, Ordering::Relaxed);
                shared.set_duration(next_dur);
                shared.set_pos(next_frames_written as f64 / sess.output_rate.max(1) as f64);
                played_frames = next_frames_written as u64;
                gapless_switched = true;

                emit_event(
                    "exclusive-advanced",
                    serde_json::json!({
                        "path": np,
                        "duration": next_dur,
                        "sampleRate": next_src_rate,
                        "outputRate": sess.output_rate,
                        "outputBits": sess.pack.valid_bits(),
                        "bitPerfect": bp,
                        "deviceName": sess.device_name
                    }),
                );
            }
        }

        if got < frames {
            for s in &mut float_buf[got * 2..frames * 2] {
                *s = 0.0;
            }
        }

        // 应用柔和淡入 / 淡出包络（仅当开启柔和淡出时有非零 fade_step）
        let mut finish_fade_pause = false;
        if fade_step != 0.0 || (fade_gain - 1.0).abs() > 1e-6 {
            for f in 0..frames {
                let g = fade_gain.clamp(0.0, 1.0);
                float_buf[f * 2] *= g;
                float_buf[f * 2 + 1] *= g;
                fade_gain = (fade_gain + fade_step).clamp(0.0, 1.0);
                if fade_step > 0.0 && fade_gain >= 1.0 {
                    fade_gain = 1.0;
                    fade_step = 0.0;
                } else if fade_step < 0.0 && fade_gain <= 0.0 {
                    fade_gain = 0.0;
                    fade_step = 0.0;
                    if fading_out_to_pause {
                        finish_fade_pause = true;
                    }
                }
            }
        }

        let gain = shared.gain();
        pack_stereo_samples(&float_buf, frames, gain, sess.pack, &mut byte_buf);

        if let Err(err) = sess.render.write_to_device(frames, &byte_buf, None) {
            let msg = friendly_wasapi_error(&err.to_string());
            session = None;
            fading_out_to_pause = false;
            shared.playing.store(false, Ordering::Relaxed);
            emit_event("exclusive-error", serde_json::json!({ "message": msg }));
            continue;
        }

        if finish_fade_pause {
            session = None;
            resampler = None;
            fading_out_to_pause = false;
            fade_gain = 1.0;
            fade_step = 0.0;
            shared.playing.store(false, Ordering::Relaxed);
            continue;
        }

        if gapless_switched {
            continue;
        }

        if got > 0 {
            played_frames += got as u64;
            let pos = base_secs + (played_frames as f64 / sess.output_rate.max(1) as f64);
            let dur = shared.duration();
            shared.set_pos(if dur > 0.0 { pos.min(dur) } else { pos });
        } else {
            eof_drain_buffers += 1;
            // 多写 2 块静音确保硬件缓冲里的最后几毫秒声音完整播完再切下一首
            if eof_drain_buffers >= 2 {
                session = None;
                shared.playing.store(false, Ordering::Relaxed);
                let dur = shared.duration();
                if dur > 0.0 {
                    shared.set_pos(dur);
                }
                emit_event("exclusive-ended", serde_json::json!({}));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_cmd<F>(
    cmd: Cmd,
    shared: &Arc<SharedAtomics>,
    start_session: &F,
    current_path: &mut Option<String>,
    next_path: &mut Option<String>,
    preloaded_next: &mut Option<(String, AudioDecoder)>,
    preload_attempted: &mut bool,
    decoder: &mut Option<AudioDecoder>,
    session: &mut Option<WasapiSession>,
    resampler: &mut Option<LinearResampler>,
    played_frames: &mut u64,
    base_secs: &mut f64,
    eof_drain_buffers: &mut u8,
    fade_gain: &mut f32,
    fade_step: &mut f32,
    fading_out_to_pause: &mut bool,
) where
    F: Fn(&AudioDecoder, &Arc<SharedAtomics>) -> Result<(WasapiSession, LinearResampler), String>,
{
    match cmd {
        Cmd::Load {
            path,
            start_secs,
            autoplay,
            reply,
        } => {
            *session = None;
            *resampler = None;
            *decoder = None;
            *preloaded_next = None;
            *preload_attempted = false;
            *played_frames = 0;
            *base_secs = start_secs.max(0.0);
            *eof_drain_buffers = 0;
            *fade_gain = 1.0;
            *fade_step = 0.0;
            *fading_out_to_pause = false;
            shared.playing.store(false, Ordering::Relaxed);

            match AudioDecoder::open(&path, start_secs) {
                Ok(dec) => {
                    let src_rate = dec.sample_rate();
                    let dur = dec.duration();
                    shared.set_duration(dur);
                    shared.set_pos(start_secs.max(0.0));
                    shared.active.store(true, Ordering::Relaxed);
                    *current_path = Some(path);

                    if autoplay {
                        match start_session(&dec, shared) {
                            Ok((sess, rs)) => {
                                let info = ExclusiveLoadInfo {
                                    duration: dur,
                                    sample_rate: src_rate,
                                    output_rate: sess.output_rate,
                                    output_bits: sess.pack.valid_bits(),
                                    bit_perfect: sess.output_rate == src_rate,
                                    device_name: sess.device_name.clone(),
                                };
                                *decoder = Some(dec);
                                *session = Some(sess);
                                *resampler = Some(rs);
                                shared.playing.store(true, Ordering::Relaxed);
                                let _ = reply.send(Ok(info));
                            }
                            Err(err) => {
                                *decoder = Some(dec);
                                let _ = reply.send(Err(err));
                            }
                        }
                    } else {
                        let info = ExclusiveLoadInfo {
                            duration: dur,
                            sample_rate: src_rate,
                            output_rate: src_rate,
                            output_bits: 0,
                            bit_perfect: true,
                            device_name: String::new(),
                        };
                        *decoder = Some(dec);
                        let _ = reply.send(Ok(info));
                    }
                }
                Err(err) => {
                    shared.active.store(false, Ordering::Relaxed);
                    *current_path = None;
                    let _ = reply.send(Err(err));
                }
            }
        }
        Cmd::PreloadNext { path } => {
            if *next_path != path {
                *next_path = path;
                *preloaded_next = None;
                *preload_attempted = false;
            }
        }
        Cmd::Play { reply } => {
            if session.is_some() {
                // 如果正在淡出暂停途中又按播放，直接柔和淡入回去
                *fading_out_to_pause = false;
                if *fade_gain < 0.999 {
                    let rate = session.as_ref().map(|s| s.output_rate).unwrap_or(48000).max(8000);
                    *fade_step = 1.0 / (rate as f32 * 0.18);
                }
                shared.playing.store(true, Ordering::Relaxed);
                let _ = reply.send(Ok(()));
                return;
            }
            if decoder.is_none() {
                if let Some(ref p) = current_path {
                    if let Ok(dec) = AudioDecoder::open(p, shared.pos()) {
                        *decoder = Some(dec);
                    }
                }
            }
            let Some(ref mut dec) = decoder else {
                let _ = reply.send(Err("没有可播放的曲目".to_string()));
                return;
            };
            // 若上次已播到结尾，重新从头播
            let dur = shared.duration();
            let pos = if dur > 0.0 && shared.pos() >= dur - 0.25 {
                0.0
            } else {
                shared.pos()
            };
            dec.seek(pos);
            *base_secs = pos;
            *played_frames = 0;
            *eof_drain_buffers = 0;
            *fading_out_to_pause = false;
            shared.set_pos(pos);

            match start_session(dec, shared) {
                Ok((sess, rs)) => {
                    if shared.soft_fade_enabled.load(Ordering::Relaxed) {
                        *fade_gain = 0.0;
                        *fade_step = 1.0 / (sess.output_rate.max(8000) as f32 * 0.18);
                    } else {
                        *fade_gain = 1.0;
                        *fade_step = 0.0;
                    }
                    *session = Some(sess);
                    *resampler = Some(rs);
                    shared.playing.store(true, Ordering::Relaxed);
                    let _ = reply.send(Ok(()));
                }
                Err(err) => {
                    shared.playing.store(false, Ordering::Relaxed);
                    let _ = reply.send(Err(err));
                }
            }
        }
        Cmd::Pause => {
            if let Some(ref sess) = session {
                if shared.soft_fade_enabled.load(Ordering::Relaxed) && !*fading_out_to_pause {
                    // 300ms 柔和淡出，归零后自动释放独占设备
                    *fading_out_to_pause = true;
                    *fade_step = -1.0 / (sess.output_rate.max(8000) as f32 * 0.30);
                    shared.playing.store(false, Ordering::Relaxed);
                    return;
                }
            }
            // 未开启柔和淡出时，暂停立即释放独占设备
            *session = None;
            *resampler = None;
            *fading_out_to_pause = false;
            *fade_gain = 1.0;
            *fade_step = 0.0;
            shared.playing.store(false, Ordering::Relaxed);
        }
        Cmd::Seek { secs } => {
            let dur = shared.duration();
            let target = if dur > 0.0 {
                secs.clamp(0.0, dur)
            } else {
                secs.max(0.0)
            };
            if let Some(ref mut dec) = decoder {
                dec.seek(target);
            }
            if let Some(ref mut rs) = resampler {
                rs.reset();
            }
            *base_secs = target;
            *played_frames = 0;
            *eof_drain_buffers = 0;
            shared.set_pos(target);
        }
        Cmd::Stop => {
            *session = None;
            *resampler = None;
            *decoder = None;
            *current_path = None;
            *next_path = None;
            *preloaded_next = None;
            *preload_attempted = false;
            *played_frames = 0;
            *base_secs = 0.0;
            *eof_drain_buffers = 0;
            *fade_gain = 1.0;
            *fade_step = 0.0;
            *fading_out_to_pause = false;
            shared.playing.store(false, Ordering::Relaxed);
            shared.active.store(false, Ordering::Relaxed);
            shared.set_pos(0.0);
            shared.set_duration(0.0);
        }
    }
}

pub fn set_options(gapless: bool, soft_fade: bool) {
    let shared = &engine().shared;
    shared.gapless_enabled.store(gapless, Ordering::Relaxed);
    shared.soft_fade_enabled.store(soft_fade, Ordering::Relaxed);
}

pub fn preload_next(path: Option<String>) {
    let _ = engine().tx.send(Cmd::PreloadNext { path });
}

pub fn load(path: String, start_secs: f64, autoplay: bool) -> Result<ExclusiveLoadInfo, String> {
    let (reply_tx, reply_rx) = mpsc::channel();
    engine()
        .tx
        .send(Cmd::Load {
            path,
            start_secs,
            autoplay,
            reply: reply_tx,
        })
        .map_err(|_| "独占音频引擎未运行".to_string())?;
    reply_rx
        .recv()
        .map_err(|_| "独占音频引擎无响应".to_string())?
}

pub fn play() -> Result<(), String> {
    let (reply_tx, reply_rx) = mpsc::channel();
    engine()
        .tx
        .send(Cmd::Play { reply: reply_tx })
        .map_err(|_| "独占音频引擎未运行".to_string())?;
    reply_rx
        .recv()
        .map_err(|_| "独占音频引擎无响应".to_string())?
}

pub fn pause() {
    let _ = engine().tx.send(Cmd::Pause);
}

pub fn seek(secs: f64) {
    let _ = engine().tx.send(Cmd::Seek { secs });
}

pub fn set_volume(volume: f32, muted: bool) {
    let shared = &engine().shared;
    shared
        .volume_bits
        .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    shared.muted.store(muted, Ordering::Relaxed);
}

pub fn stop() {
    let _ = engine().tx.send(Cmd::Stop);
}

pub fn state() -> ExclusiveStateSnapshot {
    engine().shared.snapshot()
}
