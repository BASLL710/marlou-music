use std::ffi::{c_char, c_void};
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

type BOOL = i32;
type DWORD = u32;
type QWORD = u64;
type HSTREAM = u32;

const BASS_STREAM_DECODE: DWORD = 0x0020_0000;
const BASS_SAMPLE_FLOAT: DWORD = 0x0000_0100;
const BASS_UNICODE: DWORD = 0x8000_0000;
const BASS_POS_BYTE: DWORD = 0;
const BASS_DATA_FLOAT: DWORD = 0x4000_0000;
const BASS_ACTIVE_STOPPED: DWORD = 0;
const BASS_OK: i32 = 0;
const BASS_ERROR_ENDED: i32 = 45;

fn to_wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[repr(C)]
#[derive(Default)]
struct ChannelInfo {
    freq: DWORD,
    chans: DWORD,
    flags: DWORD,
    ctype: DWORD,
    origres: DWORD,
    plugin: DWORD,
    sample: DWORD,
    filename: *const c_char,
}

struct Api {
    _bass: libloading::Library,
    _ape: Option<libloading::Library>,
    _dsd: Option<libloading::Library>,
    stream_create_file: unsafe extern "C" fn(BOOL, *const c_void, QWORD, QWORD, DWORD) -> HSTREAM,
    stream_free: unsafe extern "C" fn(HSTREAM) -> BOOL,
    channel_get_info: unsafe extern "C" fn(HSTREAM, *mut ChannelInfo) -> BOOL,
    channel_get_data: unsafe extern "C" fn(HSTREAM, *mut c_void, DWORD) -> DWORD,
    channel_is_active: unsafe extern "C" fn(HSTREAM) -> DWORD,
    channel_get_position: unsafe extern "C" fn(HSTREAM, DWORD) -> QWORD,
    channel_set_position: unsafe extern "C" fn(HSTREAM, QWORD, DWORD) -> BOOL,
    channel_seconds2bytes: unsafe extern "C" fn(HSTREAM, f64) -> QWORD,
    channel_get_length: unsafe extern "C" fn(HSTREAM, DWORD) -> QWORD,
    channel_bytes2seconds: unsafe extern "C" fn(HSTREAM, QWORD) -> f64,
    error_get_code: unsafe extern "C" fn() -> i32,
}

// 函数指针拷贝自 libloading 的 Symbol，对应的 Library 一直保存在 Api 里
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

static API: OnceLock<Api> = OnceLock::new();

fn load_fn<T: Copy>(lib: &libloading::Library, name: &[u8]) -> Option<T> {
    unsafe { lib.get::<T>(name).ok().map(|symbol| *symbol) }
}

pub fn init(dir: &Path) {
    if API.get().is_some() {
        return;
    }

    let bass_path = dir.join("bass.dll");
    if !bass_path.exists() {
        eprintln!("[bass] 没找到 {:?}", bass_path);
        return;
    }

    let bass = match unsafe { libloading::Library::new(&bass_path) } {
        Ok(lib) => lib,
        Err(err) => {
            eprintln!("[bass] 加载失败：{err}");
            return;
        }
    };

    unsafe {
        let bass_init: Option<
            unsafe extern "C" fn(i32, DWORD, DWORD, *mut c_void, *mut c_void) -> BOOL,
        > = load_fn(&bass, b"BASS_Init\0");
        if let Some(init) = bass_init {
            // 仅使用 BASS_STREAM_DECODE 纯内存解码：device = 0 (No Sound) 不依赖物理声卡，也不占用音频设备
            if init(0, 44100, 0, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
                init(-1, 44100, 0, std::ptr::null_mut(), std::ptr::null_mut());
            }
        }

        // 插件：APE / DSD（Windows 安装路径可能含中文，必须用 UTF-16 + BASS_UNICODE）
        let plugin_load: Option<unsafe extern "C" fn(*const c_void, DWORD) -> DWORD> =
            load_fn(&bass, b"BASS_PluginLoad\0");

        let mut ape = None;
        let mut dsd = None;

        if let Some(load) = plugin_load {
            for (name, slot) in [("bassape.dll", &mut ape), ("bassdsd.dll", &mut dsd)] {
                let plugin_path = dir.join(name);
                if !plugin_path.exists() {
                    continue;
                }
                if let Ok(lib) = libloading::Library::new(&plugin_path) {
                    let wide = to_wide_null(&plugin_path);
                    let handle = load(wide.as_ptr() as *const c_void, BASS_UNICODE);
                    if handle == 0 {
                        eprintln!("[bass] 插件加载失败：{:?}", plugin_path);
                    }
                    *slot = Some(lib);
                }
            }
        }

        let api = Api {
            stream_create_file: match load_fn(&bass, b"BASS_StreamCreateFile\0") {
                Some(f) => f,
                None => return,
            },
            stream_free: match load_fn(&bass, b"BASS_StreamFree\0") {
                Some(f) => f,
                None => return,
            },
            channel_get_info: match load_fn(&bass, b"BASS_ChannelGetInfo\0") {
                Some(f) => f,
                None => return,
            },
            channel_get_data: match load_fn(&bass, b"BASS_ChannelGetData\0") {
                Some(f) => f,
                None => return,
            },
            channel_is_active: match load_fn(&bass, b"BASS_ChannelIsActive\0") {
                Some(f) => f,
                None => return,
            },
            channel_get_position: match load_fn(&bass, b"BASS_ChannelGetPosition\0") {
                Some(f) => f,
                None => return,
            },
            channel_set_position: match load_fn(&bass, b"BASS_ChannelSetPosition\0") {
                Some(f) => f,
                None => return,
            },
            channel_seconds2bytes: match load_fn(&bass, b"BASS_ChannelSeconds2Bytes\0") {
                Some(f) => f,
                None => return,
            },
            channel_get_length: match load_fn(&bass, b"BASS_ChannelGetLength\0") {
                Some(f) => f,
                None => return,
            },
            channel_bytes2seconds: match load_fn(&bass, b"BASS_ChannelBytes2Seconds\0") {
                Some(f) => f,
                None => return,
            },
            error_get_code: match load_fn(&bass, b"BASS_ErrorGetCode\0") {
                Some(f) => f,
                None => return,
            },
            _bass: bass,
            _ape: ape,
            _dsd: dsd,
        };

        let _ = API.set(api);
    }
}

pub struct PcmStream {
    handle: HSTREAM,
    pub freq: u32,
    pub chans: u32,
    scratch: Vec<f32>,
}

impl PcmStream {
    fn open_stream(path: &str) -> Result<Self, String> {
        let api = API.get().ok_or("BASS 解码器不可用")?;
        let wide = to_wide_null(Path::new(path));

        unsafe {
            let handle = (api.stream_create_file)(
                0,
                wide.as_ptr() as *const c_void,
                0,
                0,
                BASS_STREAM_DECODE | BASS_SAMPLE_FLOAT | BASS_UNICODE,
            );
            if handle == 0 {
                return Err(format!(
                    "BASS 无法打开文件（错误 {}）",
                    (api.error_get_code)()
                ));
            }

            let mut info: ChannelInfo = std::mem::zeroed();
            if (api.channel_get_info)(handle, &mut info) == 0 {
                let code = (api.error_get_code)();
                (api.stream_free)(handle);
                return Err(format!("BASS 无法读取通道信息（错误 {code}）"));
            }

            Ok(Self {
                handle,
                freq: info.freq,
                chans: info.chans,
                scratch: Vec::new(),
            })
        }
    }

    // The legacy HTTP PCM reader is intentionally still best-effort. Only the exclusive
    // engine promises seek acknowledgments and differentiates decoder failures from EOF.
    pub fn open(path: &str, seek_secs: f64) -> Option<Self> {
        let api = API.get()?;
        let mut stream = Self::open_stream(path).ok()?;
        stream.freq = stream.freq.max(8000);
        stream.chans = stream.chans.max(1);
        if seek_secs > 0.05 {
            unsafe {
                let pos = (api.channel_seconds2bytes)(stream.handle, seek_secs);
                (api.channel_set_position)(stream.handle, pos, BASS_POS_BYTE);
            }
        }
        Some(stream)
    }

    pub fn open_exclusive(path: &str) -> Result<Self, String> {
        let stream = Self::open_stream(path)?;
        if stream.freq == 0 || stream.chans == 0 {
            return Err("BASS 返回了无效的采样率或声道数".to_string());
        }
        Ok(stream)
    }

    pub fn duration(&self) -> f64 {
        let Some(api) = API.get() else { return 0.0 };
        unsafe {
            let length = (api.channel_get_length)(self.handle, BASS_POS_BYTE);
            if length == u64::MAX {
                return 0.0;
            }
            let secs = (api.channel_bytes2seconds)(self.handle, length);
            if secs.is_finite() {
                secs.max(0.0)
            } else {
                0.0
            }
        }
    }

    // Exclusive seeking uses a replacement stream so a failed plugin seek cannot
    // leave the active stream advanced or unusable.
    pub fn seek(&mut self, secs: f64) -> Result<f64, String> {
        let api = API.get().ok_or("BASS 解码器不可用")?;
        unsafe {
            let bytes = (api.channel_seconds2bytes)(self.handle, secs);
            if bytes == u64::MAX
                || (api.channel_set_position)(self.handle, bytes, BASS_POS_BYTE) == 0
            {
                return Err(format!("BASS 定位失败（错误 {}）", (api.error_get_code)()));
            }
            let actual = (api.channel_get_position)(self.handle, BASS_POS_BYTE);
            if actual == u64::MAX {
                return Err(format!(
                    "BASS 无法确认播放位置（错误 {}）",
                    (api.error_get_code)()
                ));
            }
            let position = (api.channel_bytes2seconds)(self.handle, actual);
            if !position.is_finite() || position < 0.0 {
                return Err("BASS 无法确认播放位置".to_string());
            }
            Ok(position)
        }
    }

    pub fn read_stereo_f32(&mut self, out: &mut [f32]) -> Result<usize, String> {
        let api = API.get().ok_or("BASS 解码器不可用")?;
        let src_chans = self.chans.max(1) as usize;
        let frames = out.len() / 2;
        if frames == 0 {
            return Ok(0);
        }
        let needed = frames * src_chans;
        self.scratch.resize(needed, 0.0);
        let bytes = unsafe {
            (api.channel_get_data)(
                self.handle,
                self.scratch.as_mut_ptr() as *mut c_void,
                (needed * 4) as DWORD | BASS_DATA_FLOAT,
            )
        };
        let got = match bytes {
            u32::MAX => {
                let code = unsafe { (api.error_get_code)() };
                bass_read_failure(code)?
            }
            0 => unsafe {
                // Some decoding add-ons return 0 on their last read. It is not
                // EOF while the decoder is still active, or if the handle failed.
                let active = (api.channel_is_active)(self.handle);
                let code = (api.error_get_code)();
                bass_empty_read(active, code)?
            },
            bytes => {
                let got = (bytes as usize / 4 / src_chans).min(frames);
                if got == 0 {
                    return Err("BASS 返回了不完整的音频帧".to_string());
                }
                got
            }
        };
        for frame in 0..got {
            let base = frame * src_chans;
            if src_chans == 2 {
                out[frame * 2] = self.scratch[base];
                out[frame * 2 + 1] = self.scratch[base + 1];
            } else if src_chans == 1 {
                let s = self.scratch[base];
                out[frame * 2] = s;
                out[frame * 2 + 1] = s;
            } else {
                let mut left = 0.0f32;
                let mut right = 0.0f32;
                let mut lc = 0usize;
                let mut rc = 0usize;
                for ch in 0..src_chans {
                    if ch % 2 == 0 {
                        left += self.scratch[base + ch];
                        lc += 1;
                    } else {
                        right += self.scratch[base + ch];
                        rc += 1;
                    }
                }
                out[frame * 2] = if lc > 0 { left / lc as f32 } else { 0.0 };
                out[frame * 2 + 1] = if rc > 0 {
                    right / rc as f32
                } else {
                    out[frame * 2]
                };
            }
        }
        Ok(got)
    }
}

fn bass_read_failure(code: i32) -> Result<usize, String> {
    if code == BASS_ERROR_ENDED {
        Ok(0)
    } else {
        Err(format!("BASS 解码或读取文件失败（错误 {code}）"))
    }
}

fn bass_empty_read(active: DWORD, code: i32) -> Result<usize, String> {
    if active == BASS_ACTIVE_STOPPED && code == BASS_OK {
        Ok(0)
    } else if code != BASS_OK {
        bass_read_failure(code)
    } else {
        Err("BASS 解码未返回数据，音频流尚未结束".to_string())
    }
}

impl Read for PcmStream {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let api = match API.get() {
            Some(api) => api,
            None => return Ok(0),
        };

        let src_chans = self.chans.max(1) as usize;
        // WAV 头固定按最多双声道写；多声道源在这里下混
        let out_chans = src_chans.min(2);
        let frame_bytes = out_chans * 2;
        let frames = out.len() / frame_bytes;
        if frames == 0 {
            return Ok(0);
        }

        let needed = frames * src_chans;
        self.scratch.resize(needed, 0.0);
        let bytes = unsafe {
            (api.channel_get_data)(
                self.handle,
                self.scratch.as_mut_ptr() as *mut c_void,
                (needed * 4) as DWORD | BASS_DATA_FLOAT,
            )
        };
        // BASS 出错或到达流尾时会返回 u32::MAX (-1) 或 0；必须检查 u32::MAX，否则会无限吐出旧缓冲造成爆音/死循环
        if bytes == 0 || bytes == u32::MAX {
            return Ok(0);
        }

        // BASS 偶尔会多返回几个字节，夹紧到请求的帧数以内
        let got = ((bytes / 4) as usize / src_chans).min(frames);
        if got == 0 {
            return Ok(0);
        }

        for frame in 0..got {
            let base = frame * src_chans;
            for ch in 0..out_chans {
                let sample = if src_chans == out_chans {
                    self.scratch[base + ch]
                } else {
                    // 多声道下混：偶数声道进左、奇数声道进右
                    let mut sum = 0.0;
                    let mut count = 0;
                    for src in 0..src_chans {
                        if src % 2 == ch {
                            sum += self.scratch[base + src];
                            count += 1;
                        }
                    }
                    if count == 0 {
                        self.scratch[base]
                    } else {
                        sum / count as f32
                    }
                };
                let value = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
                let at = (frame * out_chans + ch) * 2;
                out[at..at + 2].copy_from_slice(&value.to_le_bytes());
            }
        }
        Ok(got * frame_bytes)
    }
}

impl Drop for PcmStream {
    fn drop(&mut self) {
        if let Some(api) = API.get() {
            unsafe {
                (api.stream_free)(self.handle);
            }
        }
    }
}

pub fn duration(path: &str) -> f64 {
    let api = match API.get() {
        Some(api) => api,
        None => return 0.0,
    };
    let wide = to_wide_null(Path::new(path));

    unsafe {
        let handle = (api.stream_create_file)(
            0,
            wide.as_ptr() as *const c_void,
            0,
            0,
            BASS_STREAM_DECODE | BASS_UNICODE,
        );
        if handle == 0 {
            return 0.0;
        }
        let length = (api.channel_get_length)(handle, BASS_POS_BYTE);
        if length == u64::MAX {
            (api.stream_free)(handle);
            return 0.0;
        }
        let seconds = (api.channel_bytes2seconds)(handle, length);
        (api.stream_free)(handle);
        if seconds.is_finite() && seconds > 0.0 {
            seconds
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_end_code_or_valid_stopped_stream_is_eof() {
        assert_eq!(bass_read_failure(BASS_ERROR_ENDED), Ok(0));
        assert!(bass_read_failure(2).is_err()); // BASS_ERROR_FILEOPEN
        assert!(bass_read_failure(5).is_err()); // BASS_ERROR_HANDLE
        assert_eq!(bass_empty_read(BASS_ACTIVE_STOPPED, BASS_OK), Ok(0));
        assert!(bass_empty_read(BASS_ACTIVE_STOPPED, 5).is_err());
        assert!(bass_empty_read(1, BASS_OK).is_err()); // BASS_ACTIVE_PLAYING
    }
}
