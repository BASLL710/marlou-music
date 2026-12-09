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

fn to_wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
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
        let bass_init: Option<unsafe extern "C" fn(i32, DWORD, DWORD, *mut c_void, *mut c_void) -> BOOL> =
            load_fn(&bass, b"BASS_Init\0");
        if let Some(init) = bass_init {
            init(-1, 44100, 0, std::ptr::null_mut(), std::ptr::null_mut());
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
    pub fn open(path: &str, seek_secs: f64) -> Option<Self> {
        let api = API.get()?;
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
                eprintln!("[bass] 打开失败：{} ({})", path, (api.error_get_code)());
                return None;
            }

            let mut info: ChannelInfo = std::mem::zeroed();
            if (api.channel_get_info)(handle, &mut info) == 0 {
                (api.stream_free)(handle);
                return None;
            }

            if seek_secs > 0.05 {
                let pos = (api.channel_seconds2bytes)(handle, seek_secs);
                (api.channel_set_position)(handle, pos, BASS_POS_BYTE);
            }

            Some(Self {
                handle,
                freq: info.freq.max(8000),
                chans: info.chans.max(1),
                scratch: Vec::new(),
            })
        }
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
        if bytes == 0 {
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
                    if count == 0 { self.scratch[base] } else { sum / count as f32 }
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
        let seconds = (api.channel_bytes2seconds)(handle, length);
        (api.stream_free)(handle);
        if seconds.is_finite() && seconds > 0.0 { seconds } else { 0.0 }
    }
}
