'use strict';

/* ============================================================
   吗喽音乐 · 本地音乐播放器
   纯前端 + File System Access API，音频文件只在本地读取。
   ============================================================ */

/* ---------- 桌面壳适配（Tauri） ---------- */

// Tauri 模式下音频和封面走本地 HTTP 服务
let nativeMediaBase = null;
let nativeMediaToken = '';

function nativeMediaUrl(route, params) {
  if (!nativeMediaBase) return null;
  const query = Object.entries({ ...params, token: nativeMediaToken })
    .map(([key, value]) => `${encodeURIComponent(key)}=${encodeURIComponent(value)}`).join('&');
  return `${nativeMediaBase}/${route}?${query}`;
}
const mediaUrlForPath = (path, revision) => nativeMediaUrl('media', revision ? { path, v: revision } : { path });
const coverUrlForKey = (key) => nativeMediaUrl('cover', { key });
const pcmUrlFor = (path, dur) => nativeMediaUrl('pcm', { path, dur });
const artistImageUrl = (name) => nativeMediaUrl('artist', { name });

/* 桌面端本地封面自动请求缩放后的缩略图，避免 200px 卡片解码 4MB 原图撑爆显存 */
function thumbUrlFor(url, width = 400) {
  if (!url || !nativeMediaBase || !url.startsWith(nativeMediaBase)) return url;
  if (url.includes('&w=') || url.includes('?w=')) return url;
  if (!url.includes('/cover?') && !url.includes('/media?')) return url;
  return `${url}&w=${width}`;
}

/* Tauri 用本地 HTTP + 命令接口，这里包一层 desktopShell */
async function setupTauriShell() {
  const tauri = window.__TAURI__;
  if (!tauri || !tauri.core) return false;

  const invoke = tauri.core.invoke;
  try {
    const { port, token } = await invoke('server_info');
    if (Number.isInteger(port) && port > 0 && port <= 65535 && typeof token === 'string' && token) {
      nativeMediaBase = `http://127.0.0.1:${port}`;
      nativeMediaToken = token;
    }
  } catch (_) { /* standard playback reports unavailability if needed */ }

  let scanProgressCallback = null;
  let exclusiveEndedCallback = null;
  let exclusiveErrorCallback = null;
  if (tauri.event && typeof tauri.event.listen === 'function') {
    await Promise.allSettled([
      tauri.event.listen('scan-progress', (event) => {
        if (scanProgressCallback) scanProgressCallback(event.payload || {});
      }),
      tauri.event.listen('exclusive-ended', (event) => {
        if (exclusiveEndedCallback) exclusiveEndedCallback(event.payload || {});
      }),
      tauri.event.listen('exclusive-error', (event) => {
        if (exclusiveErrorCallback) exclusiveErrorCallback(event.payload || {});
      })
    ]);
  }

  let maxStateCallback = null;
  const notifyMaxState = (maximized) => {
    if (typeof maxStateCallback === 'function') maxStateCallback(!!maximized);
  };
  const scanLibrary = async (root) => {
    const result = await invoke('scan_library', { root });
    if (!result || !Array.isArray(result.tracks) || !result.report) {
      throw new Error('没有收到完整的音乐库扫描结果');
    }
    return { canceled: false, root, tracks: result.tracks, report: result.report };
  };

  window.desktopShell = {
    isDesktop: true,
    hasNativeScan: true,
    mediaBase: nativeMediaBase,
    pickAndScan: async () => {
      const root = await invoke('pick_folder');
      if (!root) return { canceled: true };
      return scanLibrary(root);
    },
    rescanNative: scanLibrary,
    getLibraryRoot: () => invoke('get_library_root'),
    readTrackLyrics: async (path) => {
      if (!path) return '';
      try { return await invoke('read_track_lyrics', { path }); } catch (_) { return ''; }
    },
    exclusive: {
      load: (path, startSecs, autoplay, loadId) =>
        invoke('exclusive_load', { path, startSecs, autoplay, loadId }),
      play: () => invoke('exclusive_play'),
      pause: () => invoke('exclusive_pause'),
      seek: (secs) => invoke('exclusive_seek', { secs }),
      setVolume: (volume, muted) => invoke('exclusive_set_volume', { volume, muted }),
      stop: () => invoke('exclusive_stop'),
      state: () => invoke('exclusive_state'),
      onEnded: (cb) => { exclusiveEndedCallback = cb; },
      onError: (cb) => { exclusiveErrorCallback = cb; }
    },
    onScanProgress: (callback) => { scanProgressCallback = callback; },
    ensurePlayable: null,
    windowControls: {
      minimize: () => invoke('window_min'),
      toggleMaximize: async () => {
        try {
          const maximized = await invoke('window_toggle_max');
          notifyMaxState(maximized);
        } catch (_) { /* ignore */ }
      },
      close: () => invoke('window_close'),
      onStateChange: (cb) => {
        maxStateCallback = cb;
        invoke('window_is_maximized').then(notifyMaxState).catch(() => {});
      }
    },
    setBackgroundColor: () => { /* Tauri 窗口底色由窗口配置决定 */ },
    setAppearance: () => { /* ignore */ }
  };

  // Tauri 2 的 data-tauri-drag-region 仅匹配点击目标自身，同时绑定 mousedown 兜底保证任意空白/标题处都能拖动
  const dragSelectors = [
    '.sidebar-brand',
    '.sidebar-brand img',
    '.topbar',
    '.topbar-heading',
    '.topbar-title',
    '.topbar-kicker',
    '.np-top',
    '.np-left'
  ];
  dragSelectors.forEach((selector) => {
    document.querySelectorAll(selector).forEach((el) => {
      el.setAttribute('data-tauri-drag-region', '');
    });
  });

  const interactiveSelector = 'button, input, a, select, textarea, [role="button"], .window-controls, .np-cover, .np-queue-pop';
  ['.topbar', '.sidebar-brand', '.np-top', '.np-left'].forEach((selector) => {
    document.querySelectorAll(selector).forEach((el) => {
      el.addEventListener('mousedown', (event) => {
        if (event.button !== 0 || event.detail > 1) return;
        if (event.target && event.target.closest && event.target.closest(interactiveSelector)) return;
        event.preventDefault();
        invoke('window_start_dragging').catch(() => {});
      });
    });
  });

  window.addEventListener('resize', () => {
    if (maxStateCallback) {
      invoke('window_is_maximized').then(notifyMaxState).catch(() => {});
    }
  });

  return true;
}

/* ---------- 小工具 ---------- */

const $ = (sel, root = document) => root.querySelector(sel);
const $$ = (sel, root = document) => Array.from(root.querySelectorAll(sel));

const zhCollator = typeof Intl !== 'undefined' && Intl.Collator
  ? new Intl.Collator('zh', { numeric: true, sensitivity: 'base' })
  : null;
const cmpZh = (a, b) => (zhCollator ? zhCollator.compare(a || '', b || '') : String(a || '').localeCompare(String(b || ''), 'zh'));

const esc = (value) => String(value ?? '').replace(/[&<>"']/g, (ch) => ({
  '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
}[ch]));

const fmt = (seconds) => {
  if (!Number.isFinite(seconds) || seconds < 0) seconds = 0;
  const m = Math.floor(seconds / 60);
  const s = Math.floor(seconds % 60);
  return `${m}:${String(s).padStart(2, '0')}`;
};

function formatQuality(track) {
  if (!track) return '';

  const parts = [];
  const format = track.format || (track.name.split('.').pop() || '').toUpperCase();
  if (format) parts.push(format);

  if (track.bitsPerSample && track.sampleRate) {
    const khz = track.sampleRate / 1000;
    const rate = Number.isInteger(khz) ? `${khz}kHz` : `${khz.toFixed(1)}kHz`;
    parts.push(`${track.bitsPerSample}bit / ${rate}`);
  } else if (track.sampleRate) {
    const khz = track.sampleRate / 1000;
    parts.push(Number.isInteger(khz) ? `${khz}kHz` : `${khz.toFixed(1)}kHz`);
  } else if (track.size && track.duration) {
    parts.push(`${Math.round((track.size * 8) / track.duration / 1000)}kbps`);
  }

  return parts.join(' · ');
}

const tagText = (value) => {
  if (!value) return '';
  if (typeof value === 'string') return value.trim();
  if (typeof value === 'number') return String(value);
  if (Array.isArray(value)) return value.map(tagText).filter(Boolean).join(', ');
  if (typeof value === 'object') {
    if (typeof value.data === 'string') return value.data.trim();
    if (typeof value.value === 'string') return value.value.trim();
    if (typeof value.text === 'string') return value.text.trim();
    if (typeof value.lyrics === 'string') return value.lyrics.trim();
  }
  return '';
};

const pad2 = (n) => String(n).padStart(2, '0');

const hueFor = (str) => {
  let h = 0;
  for (const ch of String(str)) h = (h * 31 + ch.codePointAt(0)) % 360;
  return h;
};


const eqHTML = () => '<span class="eq"><i></i><i></i><i></i></span>';

const folderName = (dirPath) => {
  const parts = String(dirPath || '').split('/').filter(Boolean);
  return parts.length ? parts[parts.length - 1] : '';
};

/* 去掉歌手名里的生卒年括号和 " - 合作者" 后缀，例如
   "Johann Sebastian Bach (1685-1750) - Giuliano Carmignola -" → "Johann Sebastian Bach" */
function cleanArtistName(value) {
  const raw = String(value || '').trim();
  if (!raw) return '';

  let out = '';
  let depth = 0;
  for (const ch of raw) {
    if (ch === '(' || ch === '（' || ch === '[' || ch === '【') depth++;
    else if (ch === ')' || ch === '）' || ch === ']' || ch === '】') depth = Math.max(0, depth - 1);
    else if (depth === 0) out += ch;
  }

  const first = out.split(' - ')[0];
  return first.trim().replace(/[-;,|]+$/, '').trim() || raw;
}

const artistNameOf = (track) => cleanArtistName(track && track.artist) || '未知艺术家';

/* ---------- 图标 ---------- */

const ICONS = {
  play: '<path d="M8 5.5v13l11-6.5z" fill="currentColor" stroke="none"/>',
  pause: '<path d="M8 5h3v14H8zM13 5h3v14h-3z" fill="currentColor" stroke="none"/>',
  prev: '<path d="M19 5v14L8 12z" fill="currentColor" stroke="none"/>',
  next: '<path d="M5 5v14l11-7z" fill="currentColor" stroke="none"/>',
  volume: '<path d="M11 5L6 9H2v6h4l5 4z"/><path d="M15.5 8.5a5 5 0 0 1 0 7"/><path d="M18.5 5.5a9 9 0 0 1 0 13"/>',
  mute: '<path d="M11 5L6 9H2v6h4l5 4z"/><path d="M22 9l-6 6"/><path d="M16 9l6 6"/>',
  queue: '<path d="M3 6h13"/><path d="M3 12h13"/><path d="M3 18h9"/><path d="M19 15v6"/><path d="M16 18h6"/>',
  expand: '<path d="M8 3H5a2 2 0 0 0-2 2v3"/><path d="M16 3h3a2 2 0 0 1 2 2v3"/><path d="M8 21H5a2 2 0 0 1-2-2v-3"/><path d="M16 21h3a2 2 0 0 0 2-2v-3"/>',
  chevronDown: '<path d="M6 9l6 6 6-6"/>',
  back: '<path d="M19 12H5"/><path d="M12 19l-7-7 7-7"/>',
  folder: '<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>',
  report: '<rect x="5" y="3" width="14" height="18" rx="2"/><path d="M9 8h6m-6 4h6m-6 4h4"/>',
  sliders: '<path d="M4 6h4m4 0h8M4 12h10m4 0h2M4 18h3m4 0h9"/><circle cx="10" cy="6" r="2"/><circle cx="16" cy="12" r="2"/><circle cx="9" cy="18" r="2"/>',
  close: '<path d="M6 6l12 12M18 6L6 18"/>',
  minimize: '<path d="M5 12h14"/>',
  maximize: '<rect x="6" y="6" width="12" height="12" rx="1.6"/>',
  restore: '<rect x="4.5" y="8.5" width="10" height="10" rx="1.4"/><path d="M8.5 8.5V6.6A1.6 1.6 0 0 1 10.1 5h6.3A1.6 1.6 0 0 1 18 6.6v6.3a1.6 1.6 0 0 1-1.6 1.6h-1.9"/>',
  edit: '<path d="M12 20h9"/><path d="M16.6 3.4a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z"/>',
  check: '<path d="M20 6L9 17l-5-5"/>',
  grip: '<path d="M9 6h6M9 12h6M9 18h6"/>',
  trash: '<path d="M4 7h16"/><path d="M10 11v6M14 11v6"/><path d="M6 7l1 12a2 2 0 0 0 2 2h6a2 2 0 0 0 2-2l1-12"/><path d="M9 7V5a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2"/>',
  refresh: '<path d="M21 12a9 9 0 1 1-2.64-6.36"/><path d="M21 3v6h-6"/>',
  album: '<rect x="3" y="3" width="18" height="18" rx="3"/><circle cx="12" cy="12" r="4"/><circle cx="12" cy="12" r="1" fill="currentColor" stroke="none"/>',
  artist: '<circle cx="12" cy="8" r="4"/><path d="M4 21a8 8 0 0 1 16 0"/>',
  songs: '<path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/>'
};

function icon(name, size = 18) {
  return `<svg viewBox="0 0 24 24" width="${size}" height="${size}" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${ICONS[name] || ''}</svg>`;
}

function playPauseHTML(size) {
  return `<span class="pp">${icon('play', size).replace('<svg', '<svg class="pp-play"')}${icon('pause', size).replace('<svg', '<svg class="pp-pause"')}</span>`;
}

/* ---------- 动效辅助 ---------- */

const reduceMotion = window.matchMedia ? window.matchMedia('(prefers-reduced-motion: reduce)') : { matches: false };

function canViewTransition() {
  return typeof document.startViewTransition === 'function' && !reduceMotion.matches && document.visibilityState === 'visible';
}

function replayClass(el, className) {
  if (!el) return;
  el.classList.remove(className);
  void el.offsetWidth;
  el.classList.add(className);
}

/* 包一层 View Transition：回调万一没被调用（页面挂起等），兜底直接执行，避免点击没反应 */
function withViewTransition(update, done) {
  if (!canViewTransition()) {
    update();
    if (done) done();
    return;
  }

  let applied = false;
  const apply = () => {
    if (applied) return;
    applied = true;
    update();
  };

  let transition = null;
  try {
    transition = document.startViewTransition(apply);
  } catch (_) {
    apply();
    if (done) done();
    return;
  }

  if (transition.ready && transition.ready.catch) transition.ready.catch(() => {});
  if (transition.updateCallbackDone && transition.updateCallbackDone.catch) transition.updateCallbackDone.catch(() => {});

  const watchdog = setTimeout(apply, 500);
  let finished = false;
  const finish = () => {
    if (finished) return;
    finished = true;
    clearTimeout(watchdog);
    apply();
    if (done) done();
  };
  if (transition.finished && transition.finished.finally) transition.finished.finally(finish).catch(() => {});
  // 转场被浏览器中断时 finished 不会兑现，兜底把收尾做完（去掉 vt-nav 等）
  setTimeout(finish, 1000);
}

/* 页面切换：整页淡入淡出，from / to 两个元素之间做封面形变 */
function navigateWith(update, { from = null, toSelector = null } = {}) {
  // 大曲库无共享封面时跳过整页截屏转场，避免 WebView2 切页卡顿
  const heavyDom = !from && (
    (state.view === 'songs' && state.tracks.length > 250)
    || (state.view === 'albums' && state.albums.length > 120)
    || (state.view === 'artists' && state.artists.length > 150)
  );
  if (!canViewTransition() || heavyDom) {
    update();
    return;
  }

  document.documentElement.classList.add('vt-nav');
  if (from) from.style.viewTransitionName = 'shared-cover';

  withViewTransition(() => {
    if (from) from.style.viewTransitionName = '';
    update();
    const to = toSelector ? $(toSelector, refs.content) : null;
    if (from && to) to.style.viewTransitionName = 'shared-cover';
  }, () => {
    // 转场期间入场动画被 vt-nav 关掉了；如果直接移除这个类，动画会从透明重新开始，
    // 看起来就是「页面又闪一下」。这里先把这些元素的动画钉死，再恢复 vt-nav。
    $$('.album-card, .artist-card, .song-table, .album-detail-head, .artist-detail-head, .empty', refs.content)
      .forEach((el) => { el.style.animation = 'none'; });
    if (refs.topbarHeading) refs.topbarHeading.style.animation = 'none';

    document.documentElement.classList.remove('vt-nav');
    $$('[style*="view-transition-name"]', refs.content).forEach((el) => { el.style.viewTransitionName = ''; });
  });
}

function hydrateIcons() {
  $$('[data-icon]').forEach((el) => {
    el.innerHTML = icon(el.dataset.icon, Number(el.dataset.size) || 18);
    if (!el.getAttribute('aria-label') && el.title) el.setAttribute('aria-label', el.title);
  });
  refs.playBtn.innerHTML = playPauseHTML(32);
  refs.npPlay.innerHTML = playPauseHTML(42);
}

/* ---------- DOM ---------- */

const refs = {
  content: $('#content'),
  viewTitle: $('#viewTitle'),
  viewKicker: $('#viewKicker'),
  topbarHeading: $('#topbarHeading'),
  topbar: $('.topbar'),
  main: $('.main'),
  navPill: $('#navPill'),
  libFolder: $('#libFolder'),
  trackCount: $('#trackCount'),

  pbTrack: $('#pbTrack'),
  pbCover: $('#pbCover'),
  pbTitle: $('#pbTitle'),
  pbArtist: $('#pbArtist'),

  playBtn: $('#playBtn'),
  prevBtn: $('#prevBtn'),
  nextBtn: $('#nextBtn'),
  muteBtn: $('#muteBtn'),
  volume: $('#volume'),
  queueBtn: $('#queueBtn'),
  expandBtn: $('#expandBtn'),
  seek: $('#seek'),
  curTime: $('#curTime'),
  totalTime: $('#totalTime'),

  nowplaying: $('#nowplaying'),
  npBg: $('#npBg'),
  npTint: $('#npTint'),
  npCover: $('#npCover'),
  npTitle: $('#npTitle'),
  npArtist: $('#npArtist'),
  npQuality: $('#npQuality'),
  npLyrics: $('#npLyrics'),
  npLyricsInner: $('#npLyricsInner'),
  npPlay: $('#npPlay'),
  npPrev: $('#npPrev'),
  npNext: $('#npNext'),
  npVolumeWrap: $('#npVolumeWrap'),
  npVolumeBtn: $('#npVolumeBtn'),
  npVolSlide: $('#npVolSlide'),
  npVolume: $('#npVolume'),
  npLeft: $('.np-left'),
  npSeek: $('#npSeek'),
  npCurTime: $('#npCurTime'),
  npTotalTime: $('#npTotalTime'),
  artistPip: $('#artistPip'),
  artistPipScrim: $('#artistPipScrim'),
  pipName: $('#pipName'),
  pipSub: $('#pipSub'),
  pipTrack: $('#pipTrack'),
  pipClose: $('#pipClose'),
  pipOpenArtist: $('#pipOpenArtist'),

  npClose: $('#npClose'),
  npQueueTopBtn: $('#npQueueTopBtn'),
  npQueuePop: $('#npQueuePop'),
  npQueuePopList: $('#npQueuePopList'),
  npQueueEditBtn: $('#npQueueEditBtn'),
  audioModeStatus: $('#audioModeStatus'),

  queueDrawer: $('#queueDrawer'),
  queueList: $('#queueList'),
  queueClose: $('#queueClose'),
  drawerScrim: $('#drawerScrim'),

  toast: $('#toast'),
  scanOverlay: $('#scanOverlay'),
  scanTitle: $('#scanTitle'),
  scanSub: $('#scanSub'),
  scanBar: $('#scanBar'),
  scanReportBtn: $('#scanReportBtn'),
  onlineLyricsToggle: $('#onlineLyricsToggle'),
  onlineArtistImagesToggle: $('#onlineArtistImagesToggle'),
  reportOverlay: $('#reportOverlay'),
  reportClose: $('#reportClose'),
  reportBody: $('#reportBody')
};

/* ---------- 常量 ---------- */

const SUPPORTED_AUDIO = new Set(['mp3', 'flac', 'wav', 'm4a', 'aac', 'ogg', 'oga', 'opus']);
const UNSUPPORTED_AUDIO = new Set(['ape', 'wma', 'dsf', 'dff', 'aiff', 'aif', 'wv', 'tta']);
const IMAGE_EXT = new Set(['jpg', 'jpeg', 'png', 'webp', 'bmp']);
const SKIP_DIRS = new Set(['$recycle.bin', 'system volume information', '#recycle', 'lost+found', 'node_modules']);

/* ---------- 状态 ---------- */

const state = {
  dirHandle: null,
  webLibraryId: null,
  dirName: '',
  nativeRoot: null,
  demo: false,

  tracks: [],
  tracksById: new Map(),
  albums: [],
  artists: [],
  viewList: [],
  idSeq: 0,

  queue: [],
  currentId: null,
  currentURL: null,

  playing: false,
  volume: 0.8,
  muted: false,
  audioMode: 'shared',
  exclusiveActive: false,
  exclusivePos: 0,
  exclusiveDuration: 0,
  exclusiveInfo: null,
  exclusiveLoadId: null,
  onlineLyrics: true,
  onlineArtistImages: false,

  view: 'albums',
  activeAlbumKey: null,
  activeArtist: null,
  albumReturn: null,
  albumReturnArtist: null,
  songPages: new Map(),
  queuePages: { drawer: 0, nowPlaying: 0 },

  scanToken: 0,
  scanReport: null,
  nativeScanWarning: '',
  coverCache: new Map(),
  coverURLs: [],

  lyricToken: 0,
  lyrics: { lines: [], synced: false, activeIndex: -1 },
  lyricsY: 0,
  lyricsMinY: 0,
  lyricsMaxY: 0,
  lyricsManualUntil: 0,
  lyricsManualTimer: null
};

let loadSeq = 0;
let pendingLoad = null;
let nativeExclusiveLoaded = false;
let exclusiveCommands = Promise.resolve();
let exclusivePlayingIntent = null;
let exclusiveSeekSeq = 0;
let standardSeek = null;

/* ---------- 音频 ---------- */

const audio = new Audio();
audio.preload = 'metadata';

/* ---------- IndexedDB ---------- */

let dbPromise = null;

function db() {
  if (!dbPromise) {
    dbPromise = new Promise((resolve, reject) => {
      const req = indexedDB.open('liusheng', 2);
      req.onupgradeneeded = () => {
        const database = req.result;
        if (!database.objectStoreNames.contains('kv')) database.createObjectStore('kv');
        // 曲库元数据缓存：path -> { size, mtime, meta, coverKey }
        if (!database.objectStoreNames.contains('lib')) database.createObjectStore('lib', { keyPath: 'path' });
        // 封面缓存：key -> { key, blob }
        if (!database.objectStoreNames.contains('covers')) database.createObjectStore('covers', { keyPath: 'key' });
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => reject(req.error);
    });
  }
  return dbPromise;
}

async function idbGet(key) {
  const database = await db();
  return new Promise((resolve, reject) => {
    const tx = database.transaction('kv', 'readonly');
    const req = tx.objectStore('kv').get(key);
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
}

async function idbSet(key, value) {
  const database = await db();
  return new Promise((resolve, reject) => {
    const tx = database.transaction('kv', 'readwrite');
    tx.objectStore('kv').put(value, key);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

/* ---------- 曲库缓存（元数据 + 封面） ---------- */

async function idbStoreGetAll(storeName) {
  const database = await db();
  return new Promise((resolve, reject) => {
    const tx = database.transaction(storeName, 'readonly');
    const req = tx.objectStore(storeName).getAll();
    req.onsuccess = () => resolve(req.result || []);
    req.onerror = () => reject(req.error);
  });
}

async function idbStorePutMany(storeName, items) {
  if (!items.length) return;
  const database = await db();
  return new Promise((resolve, reject) => {
    const tx = database.transaction(storeName, 'readwrite');
    const store = tx.objectStore(storeName);
    for (const item of items) store.put(item);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

async function idbStoreGetMany(storeName, keys) {
  const database = await db();
  return new Promise((resolve) => {
    const tx = database.transaction(storeName, 'readonly');
    const store = tx.objectStore(storeName);
    const out = new Map();
    for (const key of keys) {
      const req = store.get(key);
      req.onsuccess = () => { if (req.result) out.set(key, req.result); };
    }
    tx.oncomplete = () => resolve(out);
    tx.onerror = () => resolve(out);
  });
}

async function idbStoreGetAllKeys(storeName) {
  const database = await db();
  return new Promise((resolve) => {
    const tx = database.transaction(storeName, 'readonly');
    const req = tx.objectStore(storeName).getAllKeys();
    req.onsuccess = () => resolve(req.result || []);
    req.onerror = () => resolve([]);
  });
}

async function idbStoreClear(storeName) {
  const database = await db();
  return new Promise((resolve) => {
    const tx = database.transaction(storeName, 'readwrite');
    tx.objectStore(storeName).clear();
    tx.oncomplete = () => resolve();
    tx.onerror = () => resolve();
  });
}

async function loadLibraryCache() {
  try {
    const rows = await idbStoreGetAll('lib');
    const map = new Map();
    for (const row of rows) map.set(row.path, row);
    return map;
  } catch (_) {
    return new Map();
  }
}

/* 删掉已经不存在的文件；顺便清掉没人引用的封面 */
async function pruneLibraryCache(keepPaths) {
  const database = await db();
  const keep = new Set(keepPaths);

  await new Promise((resolve) => {
    const tx = database.transaction('lib', 'readwrite');
    const store = tx.objectStore('lib');
    const req = store.openCursor();
    req.onsuccess = () => {
      const cursor = req.result;
      if (!cursor) return;
      if (!keep.has(cursor.key)) cursor.delete();
      cursor.continue();
    };
    tx.oncomplete = () => resolve();
    tx.onerror = () => resolve();
  });

  try {
    const rows = await idbStoreGetAll('lib');
    const used = new Set(rows.map((row) => row.coverKey).filter(Boolean));
    const coverKeys = await idbStoreGetAllKeys('covers');
    const stale = coverKeys.filter((key) => !used.has(key));
    if (stale.length) {
      await new Promise((resolve) => {
        const tx = database.transaction('covers', 'readwrite');
        const store = tx.objectStore('covers');
        for (const key of stale) store.delete(key);
        tx.oncomplete = () => resolve();
        tx.onerror = () => resolve();
      });
    }
  } catch (_) { /* ignore */ }
}

/* ---------- 偏好 ---------- */

function savePrefs() {
  try {
    localStorage.setItem('liusheng.prefs', JSON.stringify({
      volume: state.volume,
      onlineLyrics: state.onlineLyrics,
      artistImagesOptIn: state.onlineArtistImages
    }));
  } catch (_) { /* ignore */ }
}

function restorePrefs() {
  try {
    const prefs = JSON.parse(localStorage.getItem('liusheng.prefs') || '{}');
    if (typeof prefs.volume === 'number') state.volume = Math.max(0, Math.min(1, prefs.volume));
    if (typeof prefs.onlineLyrics === 'boolean') state.onlineLyrics = prefs.onlineLyrics;
    // 旧版总是把默认 true 一同写入，不能把它当成用户曾同意联网。
    if (typeof prefs.artistImagesOptIn === 'boolean') state.onlineArtistImages = prefs.artistImagesOptIn;
  } catch (_) { /* ignore */ }
}

/* ---------- 提示 / 扫描遮罩 ---------- */

let toastTimer = null;

function toast(message) {
  refs.toast.textContent = message;
  refs.toast.classList.add('show');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => refs.toast.classList.remove('show'), 3000);
}

function showScan(title, sub) {
  refs.scanOverlay.hidden = false;
  refs.scanTitle.textContent = title;
  refs.scanSub.textContent = sub || '';
  refs.scanBar.style.width = '0%';
}

function hideScan() {
  refs.scanOverlay.hidden = true;
}

function updateScan(ratio, sub) {
  refs.scanBar.style.width = `${Math.round(Math.max(0, Math.min(1, ratio)) * 100)}%`;
  if (sub != null) refs.scanSub.textContent = sub;
}

function renderScanReport() {
  const report = state.scanReport;
  if (!report) {
    refs.reportBody.textContent = state.nativeScanWarning || '还没有扫描过音乐库。';
    return;
  }

  const byExt = report.byExt.length
    ? report.byExt.map(([ext, count]) => `${ext.toUpperCase()} ${count} 个`).join('、')
    : '无';
  const samples = report.samples.length
    ? `<ul class="report-list">${report.samples.map((item) => `<li>${esc(item.path)}</li>`).join('')}</ul>`
    : '';
  const dirs = report.skippedDirs.length
    ? `<ul class="report-list">${report.skippedDirs.map((item) => `<li>${esc(item.path)}</li>`).join('')}</ul>`
    : '';
  const desktop = !!(window.desktopShell && window.desktopShell.isDesktop);

  refs.reportBody.innerHTML = `
    <div class="report-section"><h3>音乐库</h3><p>${esc(report.dirName)}</p></div>
    ${state.nativeScanWarning ? `<div class="report-note">${esc(state.nativeScanWarning)}</div>` : ''}
    <div class="report-section"><h3>已收录</h3><p>${report.supported} 首歌曲 · ${state.albums.length} 张专辑 · ${state.artists.length} 位歌手</p></div>
    ${report.failed ? `<div class="report-section"><h3>读取失败</h3><p>${report.failed} 个音频文件读取失败，已跳过。</p></div>` : ''}
    ${report.metadataFallbacks ? `<div class="report-section"><h3>标签未读到</h3><p>${report.metadataFallbacks} 首已收录，显示从文件名或目录推断的信息。</p></div>` : ''}
    <div class="report-section"><h3>跳过的音频格式</h3><p>${report.unsupported == null
      ? '旧缓存未记录，重新扫描后才能确认。'
      : (report.unsupported ? `共 ${report.unsupported} 个：${esc(byExt)}` : '没有跳过不支持格式的音频文件')}</p></div>
    ${samples ? `<div class="report-section"><h3>被跳过的文件（前 ${report.samples.length} 个）</h3>${samples}</div>` : ''}
    ${dirs ? `<div class="report-section"><h3>跳过的文件夹</h3>${dirs}</div>` : ''}
    <div class="report-note">${desktop
      ? '桌面版通过 BASS 解码 APE / DSD；MP3 / FLAC / M4A / WAV / OGG / OPUS 由系统直接播放。'
      : '浏览器只能直接播放 MP3 / FLAC / M4A / WAV / OGG / OPUS。APE / WMA / DSD / AIFF 等格式需要先转成 FLAC 再重新扫描。'}</div>`;
}

let reportReturnFocus = null;

function openScanReport() {
  reportReturnFocus = document.activeElement;
  renderScanReport();
  refs.reportOverlay.hidden = false;
  setTimeout(() => {
    if (!refs.reportOverlay.hidden) refs.reportClose.focus({ preventScroll: true });
  }, 60);
}

function closeScanReport() {
  const back = reportReturnFocus && reportReturnFocus !== document.body && reportReturnFocus.focus
    ? reportReturnFocus
    : refs.scanReportBtn;
  try { back.focus({ preventScroll: true }); } catch (_) { /* ignore */ }
  reportReturnFocus = null;
  refs.reportOverlay.hidden = true;
}

/* ---------- 封面绘制 ---------- */

/* 隐藏元素里的背景图不会提前解码，打开全屏时快照就会拍到空白。
   这里主动解码一次，并把结果记下来，之后再打开就是现成的。 */
const decodedCovers = new Set();

function preloadCover(url) {
  if (!url) return Promise.resolve();
  if (decodedCovers.has(url)) return Promise.resolve();

  return new Promise((resolve) => {
    let settled = false;
    let timer = 0;
    const done = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      decodedCovers.add(url);
      resolve();
    };

    const img = new Image();
    img.onload = done;
    img.onerror = done;
    img.src = url;
    // 解码/加载在后台标签页里可能迟迟不兑现，超时就直接放行，绝不卡住打开全屏
    timer = setTimeout(done, 400);
  });
}

/* 全屏页背景跟着当前专辑封面走：从封面取主色，
   生成一层暗色环境光，红色封面偏暗红、蓝色偏深蓝、紫色偏暗紫。 */
const npPaletteCache = new Map();
let npPaletteToken = 0;

function rgbToHsl(r, g, b) {
  r /= 255;
  g /= 255;
  b /= 255;
  const max = Math.max(r, g, b);
  const min = Math.min(r, g, b);
  const l = (max + min) / 2;
  let h = 0;
  let s = 0;

  if (max !== min) {
    const d = max - min;
    s = l > 0.5 ? d / (2 - max - min) : d / (max + min);
    if (max === r) h = ((g - b) / d + (g < b ? 6 : 0)) / 6;
    else if (max === g) h = ((b - r) / d + 2) / 6;
    else h = ((r - g) / d + 4) / 6;
  }

  return { h: h * 360, s, l };
}

const hslCss = (h, s, l) => `hsl(${Math.round(h)}, ${Math.round(s * 100)}%, ${Math.round(l * 100)}%)`;
const hslaCss = (h, s, l, a) => `hsla(${Math.round(h)}, ${Math.round(s * 100)}%, ${Math.round(l * 100)}%, ${a})`;

/* 没有封面时用标题的色相生成同一套暗色环境光 */
function paletteFromHue(hue) {
  const h = ((hue % 360) + 360) % 360;
  const s = 0.42;
  return {
    base: hslCss(h, s * 0.5, 0.06),
    glow: hslaCss(h, s, 0.3, 0.72),
    glow2: hslaCss((h + 18) % 360, s * 0.9, 0.18, 0.64)
  };
}

function extractNpPalette(url) {
  if (!url) return Promise.resolve(null);
  if (npPaletteCache.has(url)) return npPaletteCache.get(url);

  const promise = new Promise((resolve) => {
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      resolve(value);
    };

    const img = new Image();
    if (/^https?:\/\//i.test(url)) img.crossOrigin = 'anonymous';
    const timer = setTimeout(() => finish(null), 2500);
    img.onload = () => {
      clearTimeout(timer);
      try {
        const size = 32;
        const canvas = document.createElement('canvas');
        canvas.width = size;
        canvas.height = size;
        const ctx = canvas.getContext('2d', { willReadFrequently: true });
        if (!ctx) return finish(null);

        ctx.drawImage(img, 0, 0, size, size);
        const data = ctx.getImageData(0, 0, size, size).data;
        const samples = [];

        for (let i = 0; i < data.length; i += 4) {
          if (data[i + 3] < 128) continue;
          const r = data[i];
          const g = data[i + 1];
          const b = data[i + 2];
          const hsl = rgbToHsl(r, g, b);
          if (hsl.l < 0.06 || hsl.l > 0.94) continue;
          samples.push({ r, g, b, s: hsl.s, h: hsl.h });
        }

        if (!samples.length) return finish(null);

        // 按色相分桶，取面积最大的那一簇，得到封面的主色而不是最跳的杂色
        const colorful = samples.filter((sample) => sample.s >= 0.12);
        let r = 0;
        let g = 0;
        let b = 0;

        if (colorful.length >= Math.max(1, Math.round(samples.length * 0.08))) {
          const bins = Array.from({ length: 24 }, () => ({ weight: 0, r: 0, g: 0, b: 0 }));
          for (const sample of colorful) {
            const bin = bins[Math.floor(sample.h / 15) % 24];
            const weight = 0.2 + sample.s;
            bin.weight += weight;
            bin.r += sample.r * weight;
            bin.g += sample.g * weight;
            bin.b += sample.b * weight;
          }

          let best = bins[0];
          for (const bin of bins) {
            if (bin.weight > best.weight) best = bin;
          }

          r = best.r / best.weight;
          g = best.g / best.weight;
          b = best.b / best.weight;
        } else {
          for (const sample of samples) {
            r += sample.r;
            g += sample.g;
            b += sample.b;
          }
          r /= samples.length;
          g /= samples.length;
          b /= samples.length;
        }

        r = Math.round(r);
        g = Math.round(g);
        b = Math.round(b);

        const hsl = rgbToHsl(r, g, b);
        // 灰阶封面给一点暖色，避免背景变成纯黑
        const sat = hsl.s < 0.08 ? 0.14 : Math.min(0.82, Math.max(0.42, hsl.s * 1.25));
        const h = hsl.h;
        finish({
          base: hslCss(h, sat * 0.5, 0.06),
          glow: hslaCss(h, sat, 0.3, 0.72),
          glow2: hslaCss((h + 18) % 360, sat * 0.9, 0.18, 0.64)
        });
      } catch (_) {
        finish(null);
      }
    };
    img.onerror = () => {
      clearTimeout(timer);
      finish(null);
    };
    img.src = url;
  });

  npPaletteCache.set(url, promise);
  return promise;
}

/* 环境光单独一层，切歌时两层交叉淡入，渐变颜色不会硬切 */
function setNpTint(palette) {
  const host = refs.npTint;
  if (!host) return;

  const prevLayers = $$('.np-tint-layer', host);
  prevLayers.forEach((layer, idx) => {
    // 快速连续切歌时只保留最近一层做淡出，多余旧层直接清理
    if (idx < prevLayers.length - 1) {
      layer.remove();
      return;
    }
    layer.classList.remove('on');
    setTimeout(() => layer.remove(), 1500);
  });

  if (!palette) return;

  const layer = document.createElement('div');
  layer.className = 'np-tint-layer';
  layer.style.background = [
    `radial-gradient(ellipse 78% 62% at 28% 36%, ${palette.glow} 0%, transparent 64%)`,
    `radial-gradient(ellipse 66% 56% at 80% 76%, ${palette.glow2} 0%, transparent 68%)`
  ].join(', ');
  host.appendChild(layer);
  void layer.offsetWidth;
  layer.classList.add('on');
}

function applyNpPalette(palette) {
  const el = refs.nowplaying;
  if (!el) return;

  if (!palette) {
    el.style.removeProperty('--np-base');
    setNpTint(null);
    return;
  }

  el.style.setProperty('--np-base', palette.base);
  setNpTint(palette);
}

function paintCover(el, url, title) {
  if (!el) return;
  if (url) {
    el.classList.remove('ph');
    el.style.backgroundImage = `url("${url}")`;
    el.innerHTML = '';
  } else {
    el.classList.add('ph');
    el.style.backgroundImage = '';
    el.style.setProperty('--h', hueFor(title || ''));
    el.innerHTML = `<span>${esc((title || '?').trim().charAt(0))}</span>`;
  }
}

function coverHTML(url, title, extraClass = '') {
  if (url) {
    const sized = thumbUrlFor(url, extraClass.includes('detail-cover') ? 800 : 400);
    const cors = /^https?:\/\//i.test(sized) ? ' crossorigin="anonymous"' : '';
    return `<div class="cover ${extraClass}"><img class="cover-img" src="${esc(sized)}"${cors} loading="lazy" decoding="async" alt=""></div>`;
  }
  return `<div class="cover ph ${extraClass}" style="--h:${hueFor(title || '')}"><span>${esc((title || '?').trim().charAt(0))}</span></div>`;
}

function resetCovers() {
  for (const url of state.coverURLs) {
    try { URL.revokeObjectURL(url); } catch (_) { /* ignore */ }
  }
  state.coverURLs = [];
  state.coverCache.clear();
  decodedCovers.clear();
  npPaletteCache.clear();
  npPaletteToken++;
  if (typeof clearSketchCache === 'function') clearSketchCache();
}

/* ---------- 渲染 ---------- */

function setViewHeading(title, meta = '') {
  const changed = refs.viewTitle.textContent !== title || (refs.viewKicker && refs.viewKicker.textContent !== meta);
  refs.viewTitle.textContent = title;
  if (refs.viewKicker) refs.viewKicker.textContent = meta;
  if (changed) replayClass(refs.topbarHeading, 'heading-in');
}

function moveNavPill() {
  const pill = refs.navPill;
  if (!pill) return;
  const active = $('#nav [data-view].active');
  if (!active) {
    pill.classList.remove('show');
    return;
  }
  pill.style.transform = `translateY(${active.offsetTop}px)`;
  pill.style.height = `${active.offsetHeight}px`;
  pill.classList.add('show');
  if (!pill.classList.contains('ready')) {
    requestAnimationFrame(() => requestAnimationFrame(() => pill.classList.add('ready')));
  }
}

function setNavActive() {
  const activeView = state.view === 'album' ? 'albums' : (state.view === 'artist' ? 'artists' : state.view);
  $$('#nav [data-view]').forEach((el) => {
    el.classList.toggle('active', el.dataset.view === activeView);
  });
  moveNavPill();
}

function render() {
  setNavActive();
  if (!state.tracks.length) renderEmpty();
  else if (state.view === 'album') renderAlbumDetail();
  else if (state.view === 'artist') renderArtistDetail();
  else if (state.view === 'artists') renderArtists();
  else if (state.view === 'songs') renderSongs();
  else renderAlbums();

  loadArtistImages();
  markPlayingAlbum();
}

function renderEmpty() {
  const title = state.view === 'artists' ? '歌手' : (state.view === 'songs' ? '歌曲' : '专辑');
  setViewHeading(title, '');
  state.viewList = [];
  refs.content.innerHTML = `
    <div class="empty">
      <div class="empty-icon">${icon('folder', 34)}</div>
      <h2>把你的音乐放进来</h2>
      <p>选择一个本地文件夹，吗喽音乐会扫描其中的歌曲、专辑封面和标签信息。音乐不会离开你的电脑。</p>
      <div class="empty-actions">
        <button class="primary-btn" id="emptyPick">${icon('folder', 15)} 选择音乐文件夹</button>
        <button class="ghost-btn" id="demoBtn">先看看演示</button>
      </div>
    </div>`;
}

function albumCardHTML(album, index = 0) {
  const meta = `${album.year ? `${esc(album.year)} · ` : ''}${album.tracks.length} 首`;
  return `
    <article class="album-card" data-album="${esc(album.key)}" style="--i:${Math.min(index, 10)}">
      <div class="cover-wrap">
        ${coverHTML(album.coverUrl, album.title)}
        <button class="play-fab" data-play-album="${esc(album.key)}" title="播放这张专辑">${icon('play', 17)}</button>
      </div>
      <div class="album-title">${esc(album.title)}</div>
      <div class="album-artist">${esc(album.artist)}</div>
      <div class="album-meta">${meta}</div>
    </article>`;
}

function renderAlbums() {
  setViewHeading('专辑', `${state.albums.length} 张`);
  refs.content.innerHTML = `<div class="album-grid">${state.albums.map((album, index) => albumCardHTML(album, index)).join('')}</div>`;
}

function artistAvatarHTML(artist, extraClass = '') {
  const name = esc(artist.name);
  if (state.onlineArtistImages && artist.imageUrl) {
    return `<div class="artist-avatar ${extraClass}" data-artist-name="${name}"><img class="cover-img" src="${esc(artist.imageUrl)}" loading="lazy" decoding="async" alt=""></div>`;
  }
  return `<div class="artist-avatar ph ${extraClass}" data-artist-name="${name}" style="--h:${hueFor(artist.name)}"><span>${esc(artist.name.charAt(0))}</span></div>`;
}

function renderArtists() {
  setViewHeading('歌手', `${state.artists.length} 位`);
  state.viewList = [];

  const cards = state.artists.map((artist, index) => `
    <article class="artist-card" data-artist="${esc(artist.name)}" style="--i:${Math.min(index, 10)}">
      ${artistAvatarHTML(artist)}
      <div class="artist-name">${esc(artist.name)}</div>
      <div class="artist-sub">${artist.albumCount} 张专辑 · ${artist.tracks.length} 首歌</div>
    </article>`).join('');

  refs.content.innerHTML = `<div class="artist-grid">${cards}</div>`;
}

function renderArtistDetail() {
  const artist = state.artists.find((a) => a.name === state.activeArtist);
  if (!artist) {
    state.view = 'artists';
    return renderArtists();
  }

  setViewHeading('歌手', '');

  const albums = state.albums.filter((album) => album.tracks.some((track) => artistNameOf(track) === artist.name));
  const tracks = [...artist.tracks].sort((a, b) => cmpZh(a.album, b.album)
    || (a.albumDiscNo || 0) - (b.albumDiscNo || 0)
    || (a.trackNo || 999) - (b.trackNo || 999)
    || cmpZh(a.title, b.title));
  state.viewList = tracks;

  refs.content.innerHTML = `
    <button class="back-btn" data-back-artists>${icon('back', 15)} 返回歌手</button>
    <div class="artist-detail-head">
      ${artistAvatarHTML(artist, 'artist-avatar-lg')}
      <div class="artist-detail-meta">
        <div class="detail-title">${esc(artist.name)}</div>
        <div class="detail-sub">${albums.length} 张专辑 · ${tracks.length} 首歌</div>
        <div class="detail-actions">
          <button class="primary-btn" data-play-artist="${esc(artist.name)}">${icon('play', 15)} 播放全部</button>
        </div>
      </div>
    </div>
    ${albums.length ? `<div class="section-head">专辑</div><div class="album-grid">${albums.map((album, index) => albumCardHTML(album, index)).join('')}</div>` : ''}
    <div class="section-head">歌曲</div>
    ${songTable(tracks, false)}`;
}

function renderSongs() {
  setViewHeading('歌曲', `${state.tracks.length} 首`);
  const list = [...state.tracks].sort((a, b) => cmpZh(a.title, b.title));
  state.viewList = list;
  refs.content.innerHTML = songTable(list, false);
}

function renderAlbumDetail() {
  const album = state.albums.find((a) => a.key === state.activeAlbumKey);
  if (!album) {
    state.view = 'albums';
    return renderAlbums();
  }

  setViewHeading('专辑', '');
  state.viewList = album.tracks;
  const totalSeconds = album.tracks.reduce((sum, t) => sum + (t.duration || 0), 0);
  const totalLabel = totalSeconds > 0 ? `，共 ${Math.max(1, Math.round(totalSeconds / 60))} 分钟` : '';

  const backLabel = state.albumReturn === 'artist'
    ? `返回 ${esc(state.albumReturnArtist || '歌手')}`
    : (state.albumReturn === 'artists' ? '返回歌手' : '返回专辑');

  refs.content.innerHTML = `
    <button class="back-btn" data-back>${icon('back', 15)} ${backLabel}</button>
    <div class="album-detail-head">
      ${coverHTML(album.coverUrl, album.title, 'detail-cover')}
      <div class="detail-meta">
        <div class="detail-title">${esc(album.title)}</div>
        <div class="detail-artist">${esc(album.artist)}${album.year ? ` · ${esc(album.year)}` : ''}</div>
        <div class="detail-sub">${album.tracks.length} 首歌曲${totalLabel}</div>
        <div class="detail-actions">
          <button class="primary-btn" data-play-album="${esc(album.key)}">${icon('play', 15)} 播放全部</button>
        </div>
      </div>
    </div>
    ${songTable(album.tracks, true)}`;
}

const SONG_PAGE_SIZE = 150;
const QUEUE_PAGE_SIZE = 100;

function pageRange(length, page, size) {
  const pages = Math.max(1, Math.ceil(length / size));
  const index = Math.max(0, Math.min(pages - 1, page || 0));
  const start = index * size;
  return { index, pages, start, end: Math.min(start + size, length) };
}

function pageControls({ index, pages, start, end }, length, label) {
  if (pages <= 1) return '';
  return `
    <nav class="list-pages" aria-label="${label}分页">
      <span>第 ${start + 1}–${end} 首 / 共 ${length} 首</span>
      <span class="page-actions">
        <button type="button" data-page-action="first" ${index === 0 ? 'disabled' : ''}>首页</button>
        <button type="button" data-page-action="previous" ${index === 0 ? 'disabled' : ''}>上一页</button>
        <button type="button" data-page-action="next" ${index === pages - 1 ? 'disabled' : ''}>下一页</button>
        <button type="button" data-page-action="last" ${index === pages - 1 ? 'disabled' : ''}>末页</button>
      </span>
    </nav>`;
}

function requestedPage(range, action) {
  if (action === 'first') return 0;
  if (action === 'previous') return Math.max(0, range.index - 1);
  if (action === 'next') return Math.min(range.pages - 1, range.index + 1);
  if (action === 'last') return range.pages - 1;
  return range.index;
}

function songPageKey() {
  return JSON.stringify([state.view, state.activeAlbumKey, state.activeArtist]);
}

function songTable(list, albumMode) {
  const key = songPageKey();
  const range = pageRange(list.length, state.songPages.get(key), SONG_PAGE_SIZE);
  state.songPages.set(key, range.index);
  const pages = pageControls(range, list.length, '歌曲');
  return `
    <div class="song-table ${albumMode ? 'album-mode' : ''}">
      ${pages}
      <div class="song-head">
        <span>#</span><span>标题</span><span class="col-album">专辑</span><span>时长</span>
      </div>
      <div class="song-list">${list.slice(range.start, range.end).map((track, index) => songRow(track, range.start + index)).join('')}</div>
      ${pages}
    </div>`;
}

function changeSongPage(button) {
  const table = button.closest('.song-table');
  if (!table) return;
  const action = button.dataset.pageAction;
  const key = songPageKey();
  const list = state.viewList;
  const range = pageRange(list.length, state.songPages.get(key), SONG_PAGE_SIZE);
  state.songPages.set(key, requestedPage(range, action));
  table.outerHTML = songTable(list, table.classList.contains('album-mode'));
  const updated = $('.song-table', refs.content);
  updated.scrollIntoView({ block: 'start' });
  // Retain pagination focus for repeated keystrokes; at a boundary focus the first playable song.
  const nextFocus = $(`.list-pages [data-page-action="${action}"]:not(:disabled)`, updated) || $('.song-row', updated);
  if (nextFocus) nextFocus.focus({ preventScroll: true });
}

function songRow(track, index) {
  const current = track.id === state.currentId;
  const number = pad2(index + 1);
  return `
    <button type="button" class="song-row ${current ? 'current' : ''}" data-track="${track.id}" data-index="${number}"${current ? ' aria-current="true"' : ''}>
      <span class="idx" aria-hidden="true">${current ? eqHTML() : number}</span>
      <span class="title"><b>${esc(track.title)}</b><span>${esc(artistNameOf(track))}</span></span>
      <span class="album-name">${esc(track.album)}</span>
      <span class="dur">${track.duration ? fmt(track.duration) : '--:--'}</span>
    </button>`;
}

/* ---------- 当前行高亮 ---------- */

/* 给正在播放的那张专辑加一圈细描边 */
function markPlayingAlbum() {
  const prev = $$('.album-card.is-playing', refs.content);
  prev.forEach((card) => card.classList.remove('is-playing'));
  if (!state.currentId) return;

  const track = currentTrack();
  if (!track) return;
  const key = track.albumKey;

  $$('.album-card', refs.content).forEach((card) => {
    if (card.dataset.album === key) card.classList.add('is-playing');
  });
}

function updateCurrentRows() {
  $$('.song-row.current', refs.content).forEach((row) => {
    row.classList.remove('current');
    row.removeAttribute('aria-current');
    const idx = $('.idx', row);
    if (idx) idx.textContent = row.dataset.index || '';
  });
  if (!state.currentId) return;
  const active = $(`.song-row[data-track="${state.currentId}"]`, refs.content);
  if (active) {
    active.classList.add('current');
    active.setAttribute('aria-current', 'true');
    const idx = $('.idx', active);
    if (idx) idx.innerHTML = eqHTML();
  }
}

function updateQueueCurrentIn(container) {
  $$('.q-item.current', container).forEach((row) => {
    row.classList.remove('current');
    row.removeAttribute('aria-current');
  });
  if (!state.currentId) return;
  const current = $(`.q-item[data-track-id="${state.currentId}"]`, container);
  if (current) {
    current.classList.add('current');
    current.setAttribute('aria-current', 'true');
  }
}

function updateQueueCurrent() {
  updateQueueCurrentIn(refs.queueList);
  updateQueueCurrentIn(refs.npQueuePopList);
}

/* ---------- 队列渲染 ---------- */

let npQueueEditing = false;

function queueItemsHTML(range, editing = false) {
  return state.queue.slice(range.start, range.end).map((track, pageIndex) => {
    const index = range.start + pageIndex;
    const current = track.id === state.currentId;
    const handleLeft = editing
      ? `<button type="button" class="q-handle q-drag" tabindex="-1" aria-hidden="true" data-drag-handle title="长按拖动排序">${icon('grip', 16)}</button>`
      : `<span class="q-idx" aria-hidden="true">${pad2(index + 1)}</span>`;
    const handleRight = editing
      ? `<button type="button" class="q-handle" data-queue-move="-1" title="上移" aria-label="上移 ${esc(track.title)}"${index === 0 ? ' disabled' : ''}>↑</button>
         <button type="button" class="q-handle" data-queue-move="1" title="下移" aria-label="下移 ${esc(track.title)}"${index === state.queue.length - 1 ? ' disabled' : ''}>↓</button>
         <button type="button" class="q-handle q-del" data-delete title="从队列移除" aria-label="从队列移除 ${esc(track.title)}">${icon('trash', 15)}</button>`
      : '';
    const tag = editing ? 'div' : 'button';
    return `
      <${tag} ${editing ? '' : 'type="button" '}class="q-item ${current ? 'current' : ''} ${editing ? 'editing' : ''}" data-queue-index="${index}" data-track-id="${track.id}"${current ? ' aria-current="true"' : ''}>
        ${handleLeft}
        <span class="q-meta">
          <span class="q-title">${esc(track.title)}</span>
          <span class="q-artist">${esc(artistNameOf(track))}</span>
        </span>
        <span class="q-dur">${track.duration ? fmt(track.duration) : ''}</span>
        ${handleRight}
      </${tag}>`;
  }).join('');
}

function renderQueueList(list, section, editing = false) {
  if (!state.queue.length) {
    list.innerHTML = '<div class="qd-empty">队列是空的</div>';
    return;
  }
  const range = pageRange(state.queue.length, state.queuePages[section], QUEUE_PAGE_SIZE);
  state.queuePages[section] = range.index;
  const scrollTop = list.scrollTop;
  list.innerHTML = pageControls(range, state.queue.length, '队列') + queueItemsHTML(range, editing);
  list.scrollTop = scrollTop;
}

function renderQueue() {
  if (refs.queueDrawer.classList.contains('show')) renderQueueList(refs.queueList, 'drawer');
}

function renderNpQueuePop() {
  if (refs.npQueuePop.classList.contains('show')) {
    cancelQueueDrag();
    renderQueueList(refs.npQueuePopList, 'nowPlaying', npQueueEditing);
  }
  if (refs.npQueueEditBtn) refs.npQueueEditBtn.disabled = !state.queue.length;
}

function changeQueuePage(button, section) {
  const range = pageRange(state.queue.length, state.queuePages[section], QUEUE_PAGE_SIZE);
  const action = button.dataset.pageAction;
  const list = section === 'drawer' ? refs.queueList : refs.npQueuePopList;
  state.queuePages[section] = requestedPage(range, action);
  if (section === 'drawer') renderQueue();
  else renderNpQueuePop();
  list.scrollTop = 0;
  const nextFocus = $(`[data-page-action="${action}"]:not(:disabled)`, list) || $('button:not(:disabled):not([tabindex="-1"])', list);
  if (nextFocus) nextFocus.focus({ preventScroll: true });
}

/* ---------- 播放核心 ---------- */

function currentTrack() {
  return state.tracksById.get(state.currentId) || null;
}

async function getTrackURL(track) {
  if (track.src) return track.src;

  // 桌面版原生曲库：直接读磁盘（走本地 HTTP）
  if (track.nativePath) {
    if (!nativeMediaBase) throw new Error('本地媒体服务不可用');
    // APE / DSD 不落盘：实时解码成 WAV 流，<audio> 照常播放和拖动
    if (track.needsConvert) {
      const duration = Math.max(0, Number(track.duration) || 0);
      return pcmUrlFor(track.nativePath, duration);
    }
    return mediaUrlForPath(track.nativePath);
  }

  if (!track.handle) throw new Error('missing file handle');
  const file = await track.handle.getFile();
  return URL.createObjectURL(file);
}

function setQueue(list, startTrack) {
  state.queue = list.some((t) => t.id === startTrack.id) ? list.slice() : [startTrack];
  const page = Math.floor(state.queue.findIndex((track) => track.id === startTrack.id) / QUEUE_PAGE_SIZE);
  state.queuePages.drawer = page;
  state.queuePages.nowPlaying = page;
  renderQueue();
  renderNpQueuePop();
}

function exclusiveApi() {
  return window.desktopShell && window.desktopShell.exclusive ? window.desktopShell.exclusive : null;
}

// Tauri invokes may enter the native channel in a different order than clicks.
// Serialise mutations here, and ignore queued work for a superseded track.
function exclusiveCommand(operation) {
  const result = exclusiveCommands.then(operation);
  exclusiveCommands = result.catch(() => {});
  return result;
}

function matchesExclusive(loadId) {
  return state.exclusiveActive && state.exclusiveLoadId === loadId && !pendingLoad;
}

async function stopExclusive(api) {
  if (!api || !nativeExclusiveLoaded) return;
  try {
    await api.stop();
  } catch (error) {
    const snapshot = await api.state().catch(() => null);
    if (!snapshot || snapshot.active || snapshot.loadId != null) throw error;
  }
  nativeExclusiveLoaded = false;
}

function clearExclusiveState() {
  state.exclusiveActive = false;
  state.exclusiveLoadId = null;
  state.exclusivePos = 0;
  state.exclusiveDuration = 0;
  state.exclusiveInfo = null;
  exclusivePlayingIntent = null;
  exclusiveSeekSeq++;
}

function canUseExclusive(track) {
  return state.audioMode === 'exclusive' && !!exclusiveApi() && !!(track && track.nativePath);
}

function playbackTime() {
  if (state.exclusiveActive) return Number.isFinite(state.exclusivePos) ? state.exclusivePos : 0;
  return Number.isFinite(audio.currentTime) ? audio.currentTime : 0;
}

function playbackDuration() {
  if (state.exclusiveActive) {
    if (Number.isFinite(state.exclusiveDuration) && state.exclusiveDuration > 0) return state.exclusiveDuration;
    const track = currentTrack();
    return track && Number.isFinite(track.duration) ? track.duration : 0;
  }
  return Number.isFinite(audio.duration) ? audio.duration : 0;
}

function isPlaybackPaused() {
  return state.exclusiveActive ? !(exclusivePlayingIntent?.playing ?? state.playing) : audio.paused;
}

function requestExclusivePlaying(playing) {
  const api = exclusiveApi();
  if (!api || pendingLoad) return;
  const intent = { loadId: state.exclusiveLoadId, playing };
  exclusivePlayingIntent = intent;
  const isCurrent = () => matchesExclusive(intent.loadId) && exclusivePlayingIntent === intent;
  return exclusiveCommand(async () => {
    if (!isCurrent()) return;
    if (playing) {
      await api.setVolume(state.volume, state.muted);
      if (!isCurrent()) return;
      await api.play();
    } else {
      await api.pause();
    }
    if (!isCurrent()) return;
    state.playing = playing;
    if (!playing) {
      const snapshot = await api.state().catch(() => null);
      if (!isCurrent()) return;
      if (snapshot?.loadId === intent.loadId && Number.isFinite(snapshot.currentTime)) state.exclusivePos = snapshot.currentTime;
    }
    updatePlayState();
    if (playing) startProgressLoop();
    else stopProgressLoop();
    updateProgress(true);
    saveResume(true);
  }).catch(async (error) => {
    if (!isCurrent()) return;
    const snap = await api.state().catch(() => null);
    if (!isCurrent()) return;
    if (snap?.loadId === intent.loadId) {
      state.playing = !!snap.playing;
      if (Number.isFinite(snap.currentTime)) state.exclusivePos = snap.currentTime;
      updatePlayState();
      if (!state.playing) stopProgressLoop();
      updateProgress(true);
      saveResume(true);
    }
    toast(String(error || (playing ? '独占播放启动失败' : '独占播放暂停失败')));
  }).finally(() => {
    if (exclusivePlayingIntent === intent) exclusivePlayingIntent = null;
  });
}

function pauseAudio() {
  if (state.exclusiveActive) return requestExclusivePlaying(false);
  audio.pause();
}

function seekPlaybackTo(secs) {
  if (!Number.isFinite(secs)) return;
  const duration = playbackDuration();
  const target = duration > 0 ? Math.max(0, Math.min(duration, secs)) : Math.max(0, secs);
  if (state.exclusiveActive) {
    const api = exclusiveApi();
    if (!api || pendingLoad) return;
    const loadId = state.exclusiveLoadId;
    const seek = ++exclusiveSeekSeq;
    const isCurrent = () => matchesExclusive(loadId) && seek === exclusiveSeekSeq;
    return exclusiveCommand(async () => {
      if (!isCurrent()) return;
      const position = await api.seek(target);
      if (!isCurrent() || !Number.isFinite(position)) return;
      state.exclusivePos = position;
      updateProgress(true);
      syncLyrics(true);
      saveResume(true);
    }).catch((error) => {
      if (!isCurrent()) return;
      updateProgress(true);
      toast(String(error || '独占播放无法跳转到该位置'));
    });
  }
  standardSeek = null;
  audio.currentTime = target;
}

function startPlayback(list, track) {
  setQueue(list, track);
  return loadCurrent(track, { autoplay: true });
}

/* ---------- 断点续播 ---------- */

const RESUME_KEY = 'liusheng.resume';
const RESUME_VERSION = 2;
let resumeSavedAt = 0;
let resumeQueueWrite = null;
let resumeRestoring = false;

function localRecordId() {
  return globalThis.crypto?.randomUUID?.() || `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
}

function resumeLibraryScope() {
  if (state.nativeRoot) return `native:${nativeRootKey(state.nativeRoot)}`;
  if (state.webLibraryId) return `web:${state.webLibraryId}`;
  return null;
}

function writeResumeQueue(scope) {
  if (resumeQueueWrite?.queue === state.queue && resumeQueueWrite.scope === scope) {
    return resumeQueueWrite.revision;
  }
  const write = { queue: state.queue, scope, revision: localRecordId() };
  resumeQueueWrite = write;
  // Only serialize the full ordered queue when it changes, not every few seconds when playing.
  idbSet(`resumeQueue:${scope}`, {
    paths: state.queue.map((track) => track.path).filter(Boolean),
    revision: write.revision
  }).catch(() => { if (resumeQueueWrite === write) resumeQueueWrite = null; });
  return write.revision;
}

function saveResume(force = false, position = standardSeek?.position ?? playbackTime()) {
  const now = Date.now();
  if (resumeRestoring || (!force && now - resumeSavedAt < 5000)) return;

  const track = currentTrack();
  const scope = resumeLibraryScope();
  if (!track?.path || !scope || state.demo) return;
  resumeSavedAt = now;

  try {
    localStorage.setItem(RESUME_KEY, JSON.stringify({
      version: RESUME_VERSION,
      scope,
      path: track.path,
      position: Math.max(0, Number(position) || 0),
      queueRevision: writeResumeQueue(scope),
      ts: now
    }));
  } catch (_) { /* ignore */ }
}

function readResume() {
  try {
    const data = JSON.parse(localStorage.getItem(RESUME_KEY) || 'null');
    if (!data || typeof data.path !== 'string') return null;
    return data;
  } catch (_) {
    return null;
  }
}

function forgetResume() {
  const saved = readResume();
  if (saved && (!saved.version || saved.scope === resumeLibraryScope())) {
    try { localStorage.removeItem(RESUME_KEY); } catch (_) { /* ignore */ }
  }
}

/* 启动时把上次那首歌和进度恢复成暂停状态，不自动出声 */
async function restoreResume({ allowLegacy = true } = {}) {
  const saved = readResume();
  const scope = resumeLibraryScope();
  if (!saved || !scope || state.currentId || resumeRestoring) return false;
  const isLegacy = saved.version == null;
  if (isLegacy ? !allowLegacy : (saved.version !== RESUME_VERSION || saved.scope !== scope)) return false;

  const byPath = new Map(state.tracks.map((t) => [t.path, t]));
  const track = byPath.get(saved.path);
  if (!track) return false;

  const seq = loadSeq;
  let paths = Array.isArray(saved.queue) && isLegacy ? saved.queue : [];
  if (!isLegacy && saved.queueRevision) {
    const queue = await idbGet(`resumeQueue:${scope}`).catch(() => null);
    if (queue && queue.revision === saved.queueRevision && Array.isArray(queue.paths)) paths = queue.paths;
  }
  if (seq !== loadSeq || state.currentId || scope !== resumeLibraryScope()) return false;
  const queue = paths.map((path) => byPath.get(path)).filter(Boolean);
  if (!queue.some((t) => t.id === track.id)) queue.unshift(track);
  setQueue(queue, track);

  const savedPos = Math.max(0, Number(saved.position) || 0);
  const initialPos = track.duration && savedPos > track.duration - 3 ? 0 : savedPos;
  resumeRestoring = true;
  try {
    const ok = await loadCurrent(track, { startSecs: initialPos, resume: true });
    if (!ok || state.currentId !== track.id) return false;
    resumeRestoring = false;
    saveResume(true, state.exclusiveActive ? playbackTime() : initialPos);
    return true;
  } finally {
    resumeRestoring = false;
  }
}

/* 「播放全部」的语义是整张听完，所以播起来之后直接进入全屏页，
   复用「小封面长大」的那段动画，不会硬跳。 */
async function playAllThenOpen(list, track, originEl = null) {
  const ok = await startPlayback(list, track);
  if (ok && !refs.nowplaying.classList.contains('show')) openNowPlaying(originEl);
}

async function loadCurrent(track, { startSecs = 0, autoplay = false, resume = false } = {}) {
  const seq = ++loadSeq;
  const api = exclusiveApi();
  const targetPos = Math.max(0, Number(startSecs) || 0);
  const request = { seq, track, autoplay, targetPos, exclusive: canUseExclusive(track) };
  pendingLoad = request;
  standardSeek = null;
  exclusiveSeekSeq++;
  exclusivePlayingIntent = null;
  const isCurrent = () => seq === loadSeq && state.tracksById.get(track.id) === track;
  let fallback = '';
  try {
    if (request.exclusive) {
      audio.pause();
      audio.removeAttribute('src');
      audio.load();
      try {
        const info = await exclusiveCommand(async () => {
          if (!isCurrent()) return null;
          await api.setVolume(state.volume, state.muted);
          if (!isCurrent()) return null;
          nativeExclusiveLoaded = true;
          return api.load(track.nativePath, targetPos, autoplay, seq);
        });
        if (!isCurrent()) return false;
        if (request.runtimeError) throw new Error(request.runtimeError);
        if (info?.loadId !== seq) throw new Error('未收到对应歌曲的独占播放状态');

        if (state.currentURL) URL.revokeObjectURL(state.currentURL);
        state.currentId = track.id;
        state.currentURL = null;
        state.exclusiveActive = true;
        state.exclusiveLoadId = seq;
        state.exclusivePos = Number.isFinite(info.currentTime) ? info.currentTime : targetPos;
        state.exclusiveDuration = info.duration > 0 ? info.duration : (Number(track.duration) || 0);
        state.exclusiveInfo = info;
        state.playing = autoplay;
        if (info.duration > 0 && !track.duration) {
          track.duration = info.duration;
          updateDurationCell(track);
        }
        updateNowPlaying(track);
        updatePlayState();
        updateProgress(true);
        if (state.playing) startProgressLoop();
        else stopProgressLoop();
        saveResume(true);
        if (request.ended) setTimeout(() => handleExclusiveEnded(request.ended), 0);
        return true;
      } catch (error) {
        if (!isCurrent()) return false;
        fallback = error?.message || String(error || '无法开启耳机独占模式');
      }
    }
    // Wait for the previous exclusive session to release the device before starting WebView audio.
    await exclusiveCommand(async () => {
      if (isCurrent()) await stopExclusive(api);
    });
    if (!isCurrent()) return false;
    clearExclusiveState();

    const url = await getTrackURL(track);
    if (!isCurrent()) {
      if (url.startsWith('blob:')) URL.revokeObjectURL(url);
      return false;
    }

    const oldURL = state.currentURL;
    state.currentId = track.id;
    state.currentURL = url.startsWith('blob:') ? url : null;
    state.playing = false;
    stopProgressLoop();
    if (targetPos > 0.05) standardSeek = { seq, position: targetPos, resume };
    audio.src = url;
    audio.load();
    if (oldURL) URL.revokeObjectURL(oldURL);
    updateNowPlaying(track);
    updatePlayState();
    saveResume(true, targetPos);
    if (autoplay) playAudio();
    if (fallback) toast(`${fallback}。这首歌改用标准输出。`);
    return true;
  } catch (error) {
    if (isCurrent()) {
      state.playing = !audio.paused;
      updatePlayState();
      toast(`无法播放 ${track.name || track.title}：${error?.message || error}`);
    }
    return false;
  } finally {
    if (pendingLoad === request) pendingLoad = null;
  }
}

function playAudio() {
  if (state.exclusiveActive) return requestExclusivePlaying(true);
  const seq = loadSeq;
  const promise = audio.play();
  if (promise && typeof promise.catch === 'function') {
    promise.catch(() => {
      if (seq !== loadSeq) return;
      state.playing = false;
      updatePlayState();
    });
  }
}

function togglePlay() {
  if (pendingLoad) return;
  if (!state.currentId) {
    const list = state.queue.length ? state.queue : (state.viewList.length ? state.viewList : state.tracks);
    if (list.length) startPlayback(list, list[0]);
    return;
  }
  if (isPlaybackPaused()) playAudio();
  else pauseAudio();
}

async function playQueueAt(index) {
  const track = state.queue[index];
  if (!track) return;
  return loadCurrent(track, { autoplay: true });
}

function currentQueueIndex() {
  return state.queue.findIndex((track) => track.id === state.currentId);
}

function next() {
  if (!state.queue.length) return;

  const index = pendingLoad ? state.queue.findIndex((track) => track === pendingLoad.track) : currentQueueIndex();
  if (index >= 0 && index < state.queue.length - 1) {
    playQueueAt(index + 1);
  } else {
    pauseAudio();
    seekPlaybackTo(0);
    updateProgress(true);
  }
}

function prev() {
  if (!state.queue.length) return;

  if (playbackTime() > 3) {
    seekPlaybackTo(0);
    updateProgress(true);
    return;
  }

  const index = currentQueueIndex();
  if (index > 0) {
    playQueueAt(index - 1);
  } else {
    seekPlaybackTo(0);
    updateProgress(true);
  }
}

async function playFromQueueIndex(index) {
  const track = state.queue[index];
  if (!track) return;

  if (track.id === state.currentId && !pendingLoad) {
    togglePlay();
    return;
  }

  await loadCurrent(track, { autoplay: true });
  updateQueueCurrent();
}

/* ---------- 播放界面更新 ---------- */

let paintedTrackId = null;

/* 全屏页背景：新封面叠一层再淡入，旧的一层淡出后移除 */
function setNpBackground(value, fallbackHue = null) {
  if (refs.npBg.dataset.bg === value) return;
  refs.npBg.dataset.bg = value;

  const coverMatch = /^url\(["']?(.*?)["']?\)$/.exec(value || '');
  if (coverMatch) {
    const token = ++npPaletteToken;
    extractNpPalette(coverMatch[1]).then((palette) => {
      if (token === npPaletteToken) applyNpPalette(palette);
    });
  } else if (fallbackHue != null) {
    npPaletteToken++;
    applyNpPalette(paletteFromHue(fallbackHue));
  } else {
    npPaletteToken++;
    applyNpPalette(null);
  }

  const old = $$('.np-bg-layer', refs.npBg);
  old.forEach((layer, idx) => {
    if (idx < old.length - 1) {
      layer.remove();
      return;
    }
    layer.classList.remove('on');
    setTimeout(() => layer.remove(), 1500);
  });

  if (!value) return;
  const layer = document.createElement('div');
  layer.className = 'np-bg-layer';
  layer.style.backgroundImage = value;
  refs.npBg.appendChild(layer);
  void layer.offsetWidth;
  layer.classList.add('on');
}

function updateNowPlaying(track, { refreshLyrics = true } = {}) {
  const changed = paintedTrackId !== track.id;
  const artist = artistNameOf(track);
  paintedTrackId = track.id;

  paintCover(refs.pbCover, thumbUrlFor(track.coverUrl, 200), track.title);
  refs.pbTitle.textContent = track.title;
  refs.pbArtist.textContent = artist;

  paintCover(refs.npCover, thumbUrlFor(track.coverUrl, 800), track.title);
  refs.npTitle.textContent = track.title;
  refs.npArtist.textContent = track.album ? `${artist} · ${track.album}` : artist;
  refs.npQuality.textContent = formatQuality(track);

  if (changed) {
    replayClass(refs.pbTrack, 'track-in');
    if (refs.nowplaying.classList.contains('show')) {
      replayClass(refs.npCover, 'cover-in');
      replayClass($('.np-info', refs.nowplaying), 'info-in');
    }
  }

  if (track.coverUrl) {
    const bgUrl = thumbUrlFor(track.coverUrl, 400);
    preloadCover(thumbUrlFor(track.coverUrl, 800));
    setNpBackground(`url("${bgUrl}")`);
  } else {
    const h = hueFor(track.title);
    setNpBackground(`linear-gradient(145deg, hsl(${h}, 30%, 20%), hsl(${(h + 30) % 360}, 26%, 9%))`, h);
  }

  document.title = `${track.title} · ${artist} — 吗喽音乐`;

  updateQueueCurrent();
  updateCurrentRows();
  markPlayingAlbum();
  setupMediaSession(track);
  if (refreshLyrics) loadLyricsFor(track);
}

function updatePlayState() {
  const playing = state.playing;
  if (!$('.pp', refs.playBtn)) refs.playBtn.innerHTML = playPauseHTML(32);
  if (!$('.pp', refs.npPlay)) refs.npPlay.innerHTML = playPauseHTML(42);
  refs.playBtn.title = playing ? '暂停' : '播放';
  refs.npPlay.title = refs.playBtn.title;
  document.body.classList.toggle('is-playing', playing);
  renderAudioModeStatus();

  if ('mediaSession' in navigator) {
    try { navigator.mediaSession.playbackState = playing ? 'playing' : 'paused'; } catch (_) { /* ignore */ }
  }
}

function setRangeFill(el, percent) {
  el.style.setProperty('--fill', `${Math.max(0, Math.min(100, percent))}%`);
}

function setText(el, text) {
  if (el.textContent !== text) el.textContent = text;
}

let seeking = false;
let progressFrame = 0;
let lastProgressPaint = 0;
let lastProgressValue = '';
let exclusivePolling = false;

function pollExclusiveState() {
  if (!state.exclusiveActive || !state.playing || exclusivePolling || pendingLoad) return;
  const api = exclusiveApi();
  if (!api) return;
  const loadId = state.exclusiveLoadId;
  const seekSeq = exclusiveSeekSeq;
  exclusivePolling = true;
  api.state()
    .then((snap) => {
      if (snap?.loadId !== loadId || !matchesExclusive(loadId) || seekSeq !== exclusiveSeekSeq) return;
      if (Number.isFinite(snap.currentTime)) state.exclusivePos = snap.currentTime;
      if (Number.isFinite(snap.duration) && snap.duration > 0) state.exclusiveDuration = snap.duration;
      if (snap.outputRate) state.exclusiveInfo = snap;
      updateProgress();
    })
    .catch(() => {})
    .finally(() => { exclusivePolling = false; });
}

function handleExclusiveEnded(payload) {
  if (pendingLoad?.exclusive && payload.loadId === pendingLoad.seq) {
    pendingLoad.ended = payload;
    return;
  }
  if (!matchesExclusive(payload.loadId)) return;
  if (Number.isFinite(payload.currentTime)) state.exclusivePos = payload.currentTime;
  exclusivePlayingIntent = null;
  state.playing = false;
  stopProgressLoop();
  updatePlayState();
  next();
}

function handleExclusiveError(payload) {
  const message = payload.message || '独占音频设备已断开';
  if (pendingLoad?.exclusive && payload.loadId === pendingLoad.seq) {
    pendingLoad.runtimeError = message;
    return;
  }
  if (!matchesExclusive(payload.loadId)) return;
  if (Number.isFinite(payload.currentTime)) state.exclusivePos = payload.currentTime;
  exclusivePlayingIntent = null;
  state.playing = false;
  updatePlayState();
  stopProgressLoop();
  updateProgress(true);
  saveResume(true);
  toast(message);
}

function updateProgress(force = false) {
  const duration = playbackDuration();
  const current = playbackTime();
  const ratio = duration ? current / duration : 0;
  const npVisible = !!(refs.nowplaying && refs.nowplaying.classList.contains('show'));

  if (!seeking) {
    const value = String(Math.round(ratio * 1000));
    if (force || value !== lastProgressValue) {
      lastProgressValue = value;
      const pct = ratio * 100;
      if (refs.seek.value !== value) refs.seek.value = value;
      setRangeFill(refs.seek, pct);
      if (npVisible) {
        if (refs.npSeek.value !== value) refs.npSeek.value = value;
        setRangeFill(refs.npSeek, pct);
      }
    }
  }

  const cur = fmt(current);
  const total = duration ? fmt(duration) : '0:00';
  setText(refs.curTime, cur);
  setText(refs.totalTime, total);
  if (npVisible) {
    setText(refs.npCurTime, cur);
    setText(refs.npTotalTime, total);
    syncLyrics();
  }

  saveResume();
}

/* 播放时按 ~8fps 节流刷新：进度条顺滑且避免 60fps 重绘带磨砂的底栏 */
function progressTick(now) {
  if (!lastProgressPaint || now - lastProgressPaint >= 120) {
    lastProgressPaint = now;
    if (state.exclusiveActive) pollExclusiveState();
    else updateProgress();
  }
  progressFrame = state.playing ? requestAnimationFrame(progressTick) : 0;
}

function startProgressLoop() {
  lastProgressPaint = 0;
  if (!progressFrame) progressFrame = requestAnimationFrame(progressTick);
}

function stopProgressLoop() {
  if (progressFrame) cancelAnimationFrame(progressFrame);
  progressFrame = 0;
}

/* 拖动进度条时，在指针上方显示会跳到的时间 */
function seekTipFor(input) {
  const host = input.closest('.pb-progress, .np-progress');
  if (!host) return null;
  let tip = host.querySelector('.seek-tip');
  if (!tip) {
    tip = document.createElement('div');
    tip.className = 'seek-tip';
    host.appendChild(tip);
  }
  return tip;
}

function showSeekTip(input, ratio) {
  const tip = seekTipFor(input);
  if (!tip) return;
  const box = input.getBoundingClientRect();
  const host = tip.parentElement.getBoundingClientRect();
  tip.style.left = `${box.left - host.left + box.width * Math.max(0, Math.min(1, ratio))}px`;
  tip.textContent = fmt(playbackDuration() * ratio);
  tip.classList.add('show');
}

function hideSeekTip(input) {
  const host = input.closest('.pb-progress, .np-progress');
  const tip = host && host.querySelector('.seek-tip');
  if (tip) tip.classList.remove('show');
}

function onSeek(event) {
  const duration = playbackDuration();
  if (!Number.isFinite(duration) || duration <= 0) return;

  const ratio = Number(event.target.value) / 1000;
  const target = ratio * duration;
  seekPlaybackTo(target);
  if (!state.exclusiveActive) updateProgress(true);
  showSeekTip(event.target, ratio);
}

let volumeCommandSeq = 0;
function applyVolume() {
  audio.volume = state.volume;
  audio.muted = state.muted;
  const ex = exclusiveApi();
  if (ex && (state.exclusiveActive || pendingLoad?.exclusive)) {
    const seq = ++volumeCommandSeq;
    exclusiveCommand(async () => {
      if (seq === volumeCommandSeq && (state.exclusiveActive || pendingLoad?.exclusive)) {
        await ex.setVolume(state.volume, state.muted);
      }
    }).catch(() => {});
  }
  const percent = Math.round(state.volume * 100);
  const volumeIcon = state.muted || state.volume === 0 ? 'mute' : 'volume';

  refs.volume.value = String(percent);
  setRangeFill(refs.volume, percent);
  refs.muteBtn.innerHTML = icon(volumeIcon);
  refs.muteBtn.classList.toggle('active', state.muted);

  if (refs.npVolume) {
    refs.npVolume.value = String(percent);
    setRangeFill(refs.npVolume, percent);
  }
  if (refs.npVolumeBtn) refs.npVolumeBtn.innerHTML = icon(volumeIcon, 24);
}

function onVolume() {
  state.volume = Number(refs.volume.value) / 100;
  state.muted = false;
  applyVolume();
  savePrefs();
}

function onNpVolume(event) {
  state.volume = Number(event.target.value) / 100;
  state.muted = false;
  applyVolume();
  savePrefs();
}

/* 让喇叭和图名左缘对齐：位置随窗口和封面列变化，直接量一次 */
function layoutNpVolume() {
  if (!refs.npVolumeWrap || !refs.npLeft) return;
  const controls = refs.npVolumeWrap.parentElement;
  if (!controls) return;
  const left = refs.npLeft.getBoundingClientRect().left - controls.getBoundingClientRect().left;
  refs.npVolumeWrap.style.left = `${Math.max(0, left - 8)}px`;
}

/* 全屏页左下角的音量：点喇叭向右展开滑杆 */
function setNpVolumeOpen(open) {
  if (!refs.npVolumeWrap) return;
  refs.npVolumeWrap.classList.toggle('open', open);
  refs.npVolumeBtn.setAttribute('aria-expanded', open ? 'true' : 'false');
  if (refs.npVolSlide) refs.npVolSlide.inert = !open;
}

function toggleNpVolume() {
  setNpVolumeOpen(!refs.npVolumeWrap.classList.contains('open'));
}

function toggleMute() {
  state.muted = !state.muted;
  applyVolume();
}

function applyOnlineLyricsUI() {
  if (refs.onlineLyricsToggle) refs.onlineLyricsToggle.checked = state.onlineLyrics;
  if (refs.onlineArtistImagesToggle) refs.onlineArtistImagesToggle.checked = state.onlineArtistImages;
}

/* ---------- 队列抽屉 / 全屏页 ---------- */

function openQueue() {
  state.queuePages.drawer = Math.floor(Math.max(0, currentQueueIndex()) / QUEUE_PAGE_SIZE);
  refs.queueDrawer.classList.add('show');
  refs.drawerScrim.classList.add('show');
  refs.queueDrawer.setAttribute('aria-hidden', 'false');
  refs.queueBtn.classList.add('active');
  refs.queueBtn.title = '收起队列';
  renderQueue();
  refs.queueList.scrollTop = 0;
}

function closeQueue() {
  refs.queueDrawer.classList.remove('show');
  refs.drawerScrim.classList.remove('show');
  refs.queueDrawer.setAttribute('aria-hidden', 'true');
  refs.queueBtn.classList.remove('active');
  refs.queueBtn.title = '播放队列';
}

function toggleQueue() {
  if (refs.queueDrawer.classList.contains('show')) closeQueue();
  else openQueue();
}

function openNpQueuePop() {
  state.queuePages.nowPlaying = Math.floor(Math.max(0, currentQueueIndex()) / QUEUE_PAGE_SIZE);
  refs.npQueuePop.classList.add('show');
  refs.npQueuePop.setAttribute('aria-hidden', 'false');
  refs.npQueueTopBtn.classList.add('active');
  setQueueEditing(false);
  requestAnimationFrame(() => {
    const current = $('.q-item.current', refs.npQueuePopList);
    if (current) current.scrollIntoView({ block: 'center' });
  });
}

function closeNpQueuePop() {
  refs.npQueuePop.classList.remove('show');
  cancelQueueDrag();
  if (npQueueEditing) setQueueEditing(false);
  refs.npQueuePop.setAttribute('aria-hidden', 'true');
  refs.npQueueTopBtn.classList.remove('active');
}

function toggleNpQueuePop() {
  if (refs.npQueuePop.classList.contains('show')) closeNpQueuePop();
  else openNpQueuePop();
}

/* ---------- 队列编辑：长按拖动排序 / 右侧移除 ---------- */

function setQueueEditing(on) {
  npQueueEditing = Boolean(on) && state.queue.length > 0;
  refs.npQueuePop.classList.toggle('editing', npQueueEditing);
  refs.npQueueEditBtn.innerHTML = icon(npQueueEditing ? 'check' : 'edit');
  refs.npQueueEditBtn.title = npQueueEditing ? '完成编辑' : '编辑队列';
  refs.npQueueEditBtn.setAttribute('aria-pressed', npQueueEditing ? 'true' : 'false');
  refs.npQueueEditBtn.classList.toggle('active', npQueueEditing);
  renderNpQueuePop();
}

function toggleQueueEditing() {
  if (!state.queue.length) return;
  setQueueEditing(!npQueueEditing);
}

let queueDragRow = null;
let queueDragTimer = null;
let queueDragStartY = 0;
let queueDragY = 0;
let queueDragScrollRaf = null;
let queueDragRows = [];
let queueDragRects = [];
let queueDragIndex = -1;
let queueDragRowH = 0;
let queueDragGrabOffset = 0;
let queueDragTarget = -1;

function queueRows() {
  return $$('.q-item', refs.npQueuePopList);
}

function onQueuePointerDown(event) {
  if (!npQueueEditing || event.button !== 0) return;
  const handle = event.target.closest('[data-drag-handle]');
  if (!handle) return;
  const row = handle.closest('.q-item');
  if (!row) return;

  event.preventDefault();
  queueDragStartY = event.clientY;
  queueDragY = event.clientY;
  queueDragTimer = setTimeout(() => beginQueueDrag(row), 220);

  window.addEventListener('pointermove', onQueuePointerMove, { passive: false });
  window.addEventListener('pointerup', onQueuePointerUp);
  window.addEventListener('pointercancel', onQueuePointerUp);
}

/* 长按成立：记下所有行的初始位置，拖动时只动 transform，行不会跳 */
function beginQueueDrag(row) {
  queueDragTimer = null;
  if (!row.isConnected) return stopQueuePointer();
  queueDragRow = row;
  queueDragRows = queueRows();
  queueDragRects = queueDragRows.map((el) => el.getBoundingClientRect());
  queueDragIndex = queueDragRows.indexOf(row);
  queueDragRowH = queueDragRects[queueDragIndex].height;
  queueDragGrabOffset = (queueDragRects[queueDragIndex].top + queueDragRowH / 2) - queueDragY;
  queueDragTarget = queueDragIndex;

  row.classList.add('dragging');
  row.style.transform = 'translateY(0px)';
  refs.npQueuePopList.classList.add('dragging');
  queueDragScrollRaf = requestAnimationFrame(queueDragAutoScroll);
}

function stopQueuePointer() {
  if (queueDragTimer) {
    clearTimeout(queueDragTimer);
    queueDragTimer = null;
  }
  if (queueDragScrollRaf) {
    cancelAnimationFrame(queueDragScrollRaf);
    queueDragScrollRaf = null;
  }
  window.removeEventListener('pointermove', onQueuePointerMove);
  window.removeEventListener('pointerup', onQueuePointerUp);
  window.removeEventListener('pointercancel', onQueuePointerUp);
}

/* 拖动行跟着指针走；其它行按目标位置平移让位 */
function updateQueueDrag() {
  const row = queueDragRow;
  if (!row) return;

  row.style.transform = `translateY(${queueDragY - queueDragStartY}px)`;

  const center = queueDragY + queueDragGrabOffset;
  let insertAt = 0;
  for (let i = 0; i < queueDragRows.length; i++) {
    if (i === queueDragIndex) continue;
    const rect = queueDragRects[i];
    if (center > rect.top + rect.height / 2) insertAt++;
  }
  if (insertAt === queueDragTarget) return;
  queueDragTarget = insertAt;

  for (let i = 0; i < queueDragRows.length; i++) {
    if (i === queueDragIndex) continue;
    const after = i < queueDragIndex ? i : i - 1;
    const finalIndex = after + (after >= insertAt ? 1 : 0);
    const shift = (finalIndex - i) * queueDragRowH;
    queueDragRows[i].style.transform = shift ? `translateY(${shift}px)` : '';
  }
}

/* 拖到列表上下边缘时自动滚动当前页；可用上移/下移跨页。 */
function queueDragAutoScroll() {
  if (!queueDragRow) { queueDragScrollRaf = null; return; }

  const list = refs.npQueuePopList;
  const rect = list.getBoundingClientRect();
  const edge = 34;
  let delta = 0;
  if (queueDragY < rect.top + edge) delta = -Math.max(2, Math.round((rect.top + edge - queueDragY) / 4));
  else if (queueDragY > rect.bottom - edge) delta = Math.max(2, Math.round((queueDragY - (rect.bottom - edge)) / 4));

  if (delta) {
    const before = list.scrollTop;
    list.scrollTop = before + delta;
    const moved = list.scrollTop - before;
    if (moved) {
      // 内容跟着滚了，缓存的坐标和拖动基准一起补偿
      for (const r of queueDragRects) { r.top -= moved; r.bottom -= moved; }
      queueDragStartY -= moved;
      updateQueueDrag();
    }
  }

  queueDragScrollRaf = requestAnimationFrame(queueDragAutoScroll);
}

function onQueuePointerMove(event) {
  if (queueDragTimer) {
    // 长按还没成立就移动了：当作误触，放弃拖动
    if (Math.abs(event.clientY - queueDragStartY) > 8) stopQueuePointer();
    return;
  }
  if (!queueDragRow) return;

  event.preventDefault();
  queueDragY = event.clientY;
  updateQueueDrag();
}

function cancelQueueDrag() {
  if (queueDragRow) queueDragRow.classList.remove('dragging');
  for (const el of queueDragRows) el.style.transform = '';
  refs.npQueuePopList.classList.remove('dragging');
  queueDragRow = null;
  queueDragRows = [];
  stopQueuePointer();
}

function onQueuePointerUp(event) {
  const row = queueDragRow;
  const from = row ? Number(row.dataset.queueIndex) : -1;
  const to = row ? Number(queueDragRows[0].dataset.queueIndex) + queueDragTarget : -1;
  cancelQueueDrag();
  if (event.type !== 'pointercancel') moveQueueTrack(from, to);
}

function moveQueueTrack(from, to, focusStep = 0) {
  if (!Number.isInteger(from) || !Number.isInteger(to) || from === to
    || !state.queue[from] || !state.queue[to]) return;
  const nextQueue = state.queue.slice();
  const [track] = nextQueue.splice(from, 1);
  nextQueue.splice(to, 0, track);
  state.queue = nextQueue;
  state.queuePages.nowPlaying = Math.floor(to / QUEUE_PAGE_SIZE);
  renderNpQueuePop();
  renderQueue();
  saveResume(true);
  if (focusStep) {
    const row = $(`[data-track-id="${track.id}"]`, refs.npQueuePopList);
    const target = row && ($(`[data-queue-move="${focusStep}"]:not(:disabled)`, row) || $('[data-delete]', row));
    if (target) target.focus();
  }
}

async function deleteQueueTrack(trackId) {
  const index = state.queue.findIndex((track) => track.id === trackId);
  if (index < 0) return;

  const wasCurrent = state.currentId === trackId;
  state.queue = state.queue.filter((track) => track.id !== trackId);

  if (!state.queue.length) {
    forgetResume();
    stopAndReset();
    return;
  }

  renderNpQueuePop();
  renderQueue();

  if (wasCurrent) {
    // 删掉的是正在播放的：接着放列表里同一位置的那首
    await playQueueAt(Math.min(index, state.queue.length - 1));
    updateQueueCurrent();
  } else saveResume(true);
}

function onNpQueueClick(event) {
  const page = event.target.closest('[data-page-action]');
  if (page) return changeQueuePage(page, 'nowPlaying');
  const move = event.target.closest('[data-queue-move]');
  if (move) {
    const index = Number(move.closest('[data-queue-index]').dataset.queueIndex);
    const step = Number(move.dataset.queueMove);
    return moveQueueTrack(index, index + step, step);
  }
  const del = event.target.closest('[data-delete]');
  if (del) {
    event.stopPropagation();
    const row = del.closest('.q-item');
    if (row) deleteQueueTrack(Number(row.dataset.trackId));
    return;
  }
  if (npQueueEditing) return;
  const item = event.target.closest('[data-queue-index]');
  if (item) playFromQueueIndex(Number(item.dataset.queueIndex));
}

let openingNowPlaying = false;

async function openNowPlaying(originEl = null) {
  if (openingNowPlaying) return;
  if (!state.currentId) return;
  const track = currentTrack();
  if (!track) return;
  if (refs.nowplaying.classList.contains('show')) return;

  openingNowPlaying = true;
  try {
    await openNowPlayingInner(track, originEl);
  } finally {
    openingNowPlaying = false;
  }
}

const NP_EASE = 'cubic-bezier(0.22, 1, 0.36, 1)';

/* 把 el 从 targetRect 的位置「长」回它自己的位置：先瞬间变换过去，再动画回原位。
   不用 View Transition，是因为快照里封面经常是空的，会先空白再突然出现。 */
function growCoverInto(el, targetRect, duration = 420) {
  const to = el.getBoundingClientRect();
  // 布局尺寸：不受暂停时 CSS 缩放的影响，起点才和原封面严丝合缝
  const layoutWidth = el.offsetWidth || to.width;
  if (!layoutWidth || !targetRect.width) return;
  if (reduceMotion.matches) return;

  const scale = targetRect.width / layoutWidth;
  const dx = (targetRect.left + targetRect.width / 2) - (to.left + to.width / 2);
  const dy = (targetRect.top + targetRect.height / 2) - (to.top + to.height / 2);

  el.style.transition = 'none';
  el.style.transformOrigin = 'center center';
  el.style.transform = `translate(${dx.toFixed(2)}px, ${dy.toFixed(2)}px) scale(${scale.toFixed(4)})`;
  void el.offsetWidth;

  el.style.transition = `transform ${duration}ms ${NP_EASE}`;
  el.style.transform = '';
  setTimeout(() => {
    el.style.transition = '';
    el.style.transform = '';
  }, duration + 40);
}

/* 全屏页：鼠标闲置 8 秒收起顶栏和底部控制，动一下就回来 */
const NP_CHROME_IDLE = 8000;
let npChromeTimer = null;

function armNpChromeTimer() {
  clearTimeout(npChromeTimer);
  npChromeTimer = setTimeout(() => {
    if (!refs.nowplaying.classList.contains('show')) return;
    // 队列弹层或音量滑杆开着时先不收
    if (refs.npQueuePop.classList.contains('show')
      || (refs.npVolumeWrap && refs.npVolumeWrap.classList.contains('open'))) {
      armNpChromeTimer();
      return;
    }
    refs.nowplaying.classList.add('chrome-hidden');
  }, NP_CHROME_IDLE);
}

function showNpChrome() {
  if (!refs.nowplaying.classList.contains('show')) return;
  refs.nowplaying.classList.remove('chrome-hidden');
  armNpChromeTimer();
}

function stopNpChrome() {
  clearTimeout(npChromeTimer);
  npChromeTimer = null;
  refs.nowplaying.classList.remove('chrome-hidden');
}

async function openNowPlayingInner(track, originEl = null) {
  closeQueue();
  closeNpQueuePop();
  updateNowPlaying(track);

  // 封面先加载好，动画一开始就有画面
  if (track.coverUrl) {
    await Promise.race([
      preloadCover(thumbUrlFor(track.coverUrl, 800)),
      new Promise((resolve) => setTimeout(resolve, 150))
    ]);
  }

  refs.npCover.classList.remove('cover-in');
  refs.pbTrack.classList.remove('track-in');

  // 从哪张封面长出来：专辑页传进来的那张优先，否则用底栏小封面
  const origin = originEl && originEl.isConnected ? originEl : refs.pbCover;
  const fromRect = origin.getBoundingClientRect();

  refs.nowplaying.classList.add('show');
  refs.nowplaying.setAttribute('aria-hidden', 'false');
  document.documentElement.classList.add('np-open');
  showNpChrome();
  syncWindowBackground();

  // 大封面从那个小封面的位置和尺寸开始，长回自己的大小
  growCoverInto(refs.npCover, fromRect, 420);

  layoutNpVolume();
  updateProgress(true);
  syncLyrics(true);
  setTimeout(() => syncLyrics(true), 80);
}

function closeNowPlaying(instant = false) {
  closeNpQueuePop();
  setNpVolumeOpen(false);

  const np = refs.nowplaying;
  if (!np.classList.contains('show')) return;

  const cover = refs.npCover;
  const from = cover.getBoundingClientRect();
  const target = refs.pbCover.getBoundingClientRect();
  const canFly = !instant
    && !reduceMotion.matches
    && !cover.classList.contains('ph')
    && from.width > 0
    && target.width > 0;

  // 全屏页淡出；封面另做一份「飞行副本」缩回底栏，不会被淡出盖掉
  np.classList.remove('show');
  document.documentElement.classList.remove('np-open');
  stopNpChrome();
  syncWindowBackground();
  np.setAttribute('aria-hidden', 'true');

  if (!canFly) return;

  const fly = document.createElement('div');
  fly.className = 'cover-fly';
  fly.style.backgroundImage = getComputedStyle(cover).backgroundImage;
  fly.style.left = `${from.left}px`;
  fly.style.top = `${from.top}px`;
  fly.style.width = `${from.width}px`;
  fly.style.height = `${from.height}px`;
  document.body.appendChild(fly);

  const scale = target.width / from.width;
  const dx = (target.left + target.width / 2) - (from.left + from.width / 2);
  const dy = (target.top + target.height / 2) - (from.top + from.height / 2);

  // 强制一次布局，让过渡从「原位」开始，不依赖 rAF（后台标签页里会被节流）
  void fly.offsetWidth;
  fly.style.transform = `translate(${dx.toFixed(2)}px, ${dy.toFixed(2)}px) scale(${scale.toFixed(4)})`;
  fly.style.opacity = '0';

  setTimeout(() => fly.remove(), 420);
}

/* ---------- 歌手封面流 ---------- */

let pipArtistName = null;
let pipReturnFocus = null;

function artistAlbumsFor(name) {
  return state.albums.filter((album) => album.tracks.some((track) => artistNameOf(track) === name));
}

let pipAlbums = [];
let pipActive = 0;
let pipDragX = 0;
let pipDragging = false;
let pipDragStart = 0;
let pipMoved = false;

function renderPipAlbums(albums) {
  pipAlbums = albums;
  refs.pipTrack.innerHTML = albums.map((album, index) => `
    <article class="stage-item" data-pip-index="${index}">
      <div class="stage-art sketching"></div>
      <div class="stage-meta">
        <div class="stage-title">${esc(album.title)}</div>
        <div class="stage-count">${album.year ? `${esc(album.year)} · ` : ''}${album.tracks.length} 首</div>
      </div>
    </article>`).join('');

  fillPipSketches(albums, $$('.stage-art', refs.pipTrack));
}

/* 按当前选中项算出每张的位置、缩放和透明度：中间最大，两侧依次缩小后退 */
function layoutPip(instant = false) {
  const items = $$('.stage-item', refs.pipTrack);
  if (!items.length) return;

  const vw = window.innerWidth;
  const vh = window.innerHeight;
  const art = Math.max(170, Math.min(360, Math.min(vw * 0.27, vh * 0.44)));
  const step = art * 0.74;

  refs.pipTrack.style.setProperty('--art', `${Math.round(art)}px`);

  items.forEach((item, i) => {
    if (instant) item.style.transition = 'none';

    const d = i - pipActive;
    const ad = Math.abs(d);
    const scale = d === 0 ? 1 : Math.max(0.5, 1 - 0.16 * ad);
    const x = d * step + pipDragX;
    const y = d === 0 ? 0 : Math.min(34, ad * 18);
    const opacity = ad > 3.5 ? 0 : Math.max(0.12, 1 - ad * 0.24);

    item.style.transform = `translate(-50%, -50%) translate3d(${x.toFixed(1)}px, ${y}px, 0) scale(${scale.toFixed(3)})`;
    item.style.opacity = String(opacity);
    // 两侧轻微虚化，做出景深
    item.style.filter = d === 0 ? 'none' : `blur(${Math.min(2, ad * 0.7).toFixed(2)}px)`;
    item.style.zIndex = String(100 - Math.round(ad * 2));
    item.style.pointerEvents = ad > 3.5 ? 'none' : 'auto';
    item.classList.toggle('is-active', d === 0);
  });

  if (instant) requestAnimationFrame(() => items.forEach((item) => { item.style.transition = ''; }));
}

function setPipActive(index) {
  pipActive = Math.max(0, Math.min(pipAlbums.length - 1, index));
  layoutPip();
}

function openPipAlbum(index) {
  const album = pipAlbums[index];
  if (!album) return;

  const item = $$('.stage-item', refs.pipTrack)[index];
  const art = item ? $('.stage-art', item) : null;

  const update = () => {
    // 舞台直接消失，不再走自己的淡出，交给共享元素形变
    refs.artistPip.classList.add('vt-instant');
    refs.artistPip.classList.remove('show');
    refs.artistPip.setAttribute('aria-hidden', 'true');
    pipArtistName = null;
    pipReturnFocus = null;

    state.view = 'album';
    state.activeAlbumKey = album.key;
    state.albumReturn = 'artists';
    state.albumReturnArtist = null;
    render();
    refs.main.scrollTop = 0;
  };

  if (!canViewTransition() || !art) {
    update();
    refs.artistPip.classList.remove('vt-instant');
    return;
  }

  // 那张封面从封面流里「长」成专辑详情页的大封面
  navigateWith(update, { from: art, toSelector: '.detail-cover' });
  setTimeout(() => refs.artistPip.classList.remove('vt-instant'), 800);
}

async function fillPipSketches(albums, arts) {
  for (let i = 0; i < albums.length; i++) {
    const album = albums[i];
    const holder = arts[i];
    if (!holder) continue;

    const placeholder = () => {
      holder.classList.remove('sketching');
      holder.classList.add('ph');
      holder.innerHTML = `<span>${esc((album.title || '?').charAt(0))}</span>`;
    };

    if (!album.coverUrl || typeof sketchCover !== 'function') {
      placeholder();
      continue;
    }

    try {
      const url = await sketchCover(thumbUrlFor(album.coverUrl, 400));
      if (!holder.isConnected) continue;
      if (!url) {
        placeholder();
        continue;
      }
      holder.innerHTML = `<img src="${url}" alt="">`;
      holder.classList.remove('sketching');
    } catch (_) {
      if (holder.isConnected) placeholder();
    }
  }
}

function openArtistPip(name, anchor) {
  const albums = artistAlbumsFor(name);
  if (!albums.length) return;

  if (state.view === 'artists') scrollMemory.artists = refs.main.scrollTop;
  pipArtistName = name;
  pipReturnFocus = anchor || document.activeElement;
  refs.pipName.textContent = name;

  const trackCount = albums.reduce((sum, album) => sum + album.tracks.length, 0);
  refs.pipSub.textContent = `${albums.length} 张专辑 · ${trackCount} 首歌`;

  // 从中间那张开始，左右都留出邻居，构图才平衡
  pipActive = Math.floor((albums.length - 1) / 2);
  pipDragX = 0;
  renderPipAlbums(albums);

  // 先全部叠在中间、透明，再让它们从中心散开
  const items = $$('.stage-item', refs.pipTrack);
  items.forEach((item) => {
    item.style.transition = 'none';
    item.style.transform = 'translate(-50%, -50%) translate3d(0, 22px, 0) scale(0.9)';
    item.style.opacity = '0';
    item.style.filter = 'blur(6px)';
  });

  refs.artistPip.setAttribute('aria-hidden', 'false');
  void refs.artistPip.offsetWidth;
  refs.artistPip.classList.add('show');
  document.documentElement.classList.add('stage-open');

  // rAF 在后台标签页里可能被节流，加个定时器兜底，保证卡片一定会散开
  let fanned = false;
  const fanOut = () => {
    if (fanned) return;
    fanned = true;
    items.forEach((item, i) => {
      item.style.transition = '';
      item.style.transitionDelay = `${Math.abs(i - pipActive) * 45}ms`;
    });
    layoutPip();
    setTimeout(() => {
      items.forEach((item) => { item.style.transitionDelay = ''; });
    }, 1100);
  };
  requestAnimationFrame(fanOut);
  setTimeout(fanOut, 120);

  setTimeout(() => {
    if (refs.artistPip.classList.contains('show')) refs.pipClose.focus({ preventScroll: true });
  }, 160);
}

function closeArtistPip() {
  if (!refs.artistPip.classList.contains('show')) return;
  refs.artistPip.classList.remove('show');
  refs.artistPip.setAttribute('aria-hidden', 'true');
  document.documentElement.classList.remove('stage-open');
  pipArtistName = null;
  pipDragging = false;
  pipDragX = 0;

  if (pipReturnFocus && pipReturnFocus.focus) {
    try { pipReturnFocus.focus({ preventScroll: true }); } catch (_) { /* ignore */ }
  }
  pipReturnFocus = null;
}

/* 点中间那张进专辑，点两侧那张滑到中间 */
let pipTapAt = 0;

function activatePipItem(index) {
  pipTapAt = Date.now();
  if (index === pipActive) openPipAlbum(index);
  else setPipActive(index);
}

/* 兜底：不支持 Pointer Events 的环境仍用 click */
function onPipClick(event) {
  if (Date.now() - pipTapAt < 500) return;
  const item = event.target.closest('[data-pip-index]');
  if (!item) return;
  activatePipItem(Number(item.dataset.pipIndex));
}

let pipWheelAcc = 0;
let pipWheelLastAt = 0;

/* 滚轮累计位移：慢慢滚一张一张换，快速滚一次连翻好几张 */
function onPipWheel(event) {
  event.preventDefault();

  const delta = Math.abs(event.deltaX) > Math.abs(event.deltaY) ? event.deltaX : event.deltaY;
  if (!delta) return;

  const now = performance.now();
  if (now - pipWheelLastAt > 260) pipWheelAcc = 0;
  pipWheelLastAt = now;

  // deltaMode: 0 = 像素，1 = 行，2 = 页
  const scale = event.deltaMode === 1 ? 16 : (event.deltaMode === 2 ? 400 : 1);
  pipWheelAcc += delta * scale;

  const STEP = 80;
  if (Math.abs(pipWheelAcc) < STEP) return;

  const steps = Math.trunc(pipWheelAcc / STEP);
  pipWheelAcc -= steps * STEP;
  setPipActive(pipActive + steps);
}

function onPipPointerDown(event) {
  if (event.target.closest('.stage-close, .pip-open')) return;
  if (event.button !== undefined && event.button !== 0) return;
  pipDragging = true;
  pipMoved = false;
  pipDragStart = event.clientX;
  pipDragX = 0;
  // 先不抓取指针：一旦抓取，click 会落到容器上，点封面就没反应了
}

function onPipPointerMove(event) {
  if (!pipDragging) return;
  pipDragX = event.clientX - pipDragStart;

  if (!pipMoved && Math.abs(pipDragX) > 6) {
    pipMoved = true;
    try { refs.pipTrack.setPointerCapture(event.pointerId); } catch (_) { /* ignore */ }
    $$('.stage-item', refs.pipTrack).forEach((item) => { item.style.transition = 'none'; });
  }
  if (!pipMoved) return;
  layoutPip();
}

function onPipPointerUp(event) {
  if (!pipDragging) return;
  pipDragging = false;

  const wasDrag = pipMoved;
  const moved = pipDragX;
  pipDragX = 0;
  pipMoved = false;

  try { refs.pipTrack.releasePointerCapture(event.pointerId); } catch (_) { /* ignore */ }
  $$('.stage-item', refs.pipTrack).forEach((item) => { item.style.transition = ''; });

  // 没拖动就是一次点击：自己找指针下面压着哪张
  if (!wasDrag) {
    const el = document.elementFromPoint(event.clientX, event.clientY);
    const item = el && el.closest ? el.closest('[data-pip-index]') : null;
    if (item) activatePipItem(Number(item.dataset.pipIndex));
    return;
  }

  const art = parseFloat(refs.pipTrack.style.getPropertyValue('--art')) || 300;
  if (Math.abs(moved) > art * 0.22) setPipActive(pipActive + (moved < 0 ? 1 : -1));
  else layoutPip();
}

function onPipKey(event) {
  if (!refs.artistPip.classList.contains('show')) return;
  if (event.code === 'ArrowLeft') { event.preventDefault(); setPipActive(pipActive - 1); }
  else if (event.code === 'ArrowRight') { event.preventDefault(); setPipActive(pipActive + 1); }
  else if (event.code === 'Enter' && pipAlbums[pipActive]) { event.preventDefault(); openPipAlbum(pipActive); }
}

/* ---------- 媒体会话（Windows 媒体键 / 系统弹窗） ---------- */

function initMediaSession() {
  if (!('mediaSession' in navigator)) return;

  const safe = (action, handler) => {
    try { navigator.mediaSession.setActionHandler(action, handler); } catch (_) { /* ignore */ }
  };

  safe('play', () => playAudio());
  safe('pause', () => pauseAudio());
  safe('previoustrack', () => prev());
  safe('nexttrack', () => next());
  safe('seekbackward', (details) => {
    if (state.currentId) seekPlaybackTo(Math.max(0, playbackTime() - (details.seekOffset || 10)));
  });
  safe('seekforward', (details) => {
    if (state.currentId) seekPlaybackTo(Math.min(playbackDuration(), playbackTime() + (details.seekOffset || 10)));
  });
  safe('seekto', (details) => {
    if (state.currentId && details.seekTime != null) seekPlaybackTo(details.seekTime);
  });
}

function setupMediaSession(track) {
  if (!('mediaSession' in navigator) || typeof MediaMetadata === 'undefined') return;
  try {
    navigator.mediaSession.metadata = new MediaMetadata({
      title: track.title,
      artist: artistNameOf(track),
      album: track.album || '',
      artwork: track.coverUrl
        ? [{ src: thumbUrlFor(track.coverUrl, 400), sizes: '400x400', type: 'image/jpeg' }]
        : []
    });
  } catch (_) { /* ignore */ }
}

/* ---------- 扫描音乐库 ---------- */

async function pickFolder() {
  // 桌面版用系统对话框 + 原生扫描：能直接读磁盘，APE / DSD 也一并收进来
  if (window.desktopShell && window.desktopShell.hasNativeScan) {
    await pickFolderNative();
    return;
  }

  if (!('showDirectoryPicker' in window)) {
    toast('当前浏览器不支持选择文件夹，请用 Edge 或 Chrome 打开');
    return;
  }

  try {
    const handle = await window.showDirectoryPicker({ id: 'liusheng-library', mode: 'read' });
    await loadLibrary(handle);
  } catch (err) {
    if (err && err.name !== 'AbortError') toast('无法打开文件夹：' + (err.message || err));
  }
}

/* ---------- 桌面版：原生曲库 ---------- */

let nativeScanProgressBound = false;
let nativeScanInFlight = null;
let legacyNativeRoot = null;

function bindNativeScanProgress() {
  if (nativeScanProgressBound) return;
  const shell = window.desktopShell;
  if (!shell || typeof shell.onScanProgress !== 'function') return;
  shell.onScanProgress((progress) => {
    if (!nativeScanInFlight?.foreground) return;
    const ratio = progress.total ? progress.done / progress.total : 0;
    updateScan(ratio, `正在读取标签 · ${progress.done}/${progress.total}`);
  });
  nativeScanProgressBound = true;
}

async function pickFolderNative() {
  const shell = window.desktopShell;
  if (!shell || typeof shell.pickAndScan !== 'function') return false;
  const previous = state.nativeRoot;
  const ok = await runNativeScan(() => shell.pickAndScan(), { title: '正在扫描音乐…', sub: '请选择文件夹' });
  if (ok && (!previous || nativeRootKey(previous) !== nativeRootKey(state.nativeRoot))) {
    await restoreResume({ allowLegacy: legacyNativeRoot === nativeRootKey(state.nativeRoot) });
  }
  return ok;
}

async function rescanNative({ background = false } = {}) {
  const shell = window.desktopShell;
  const root = state.nativeRoot;
  if (!shell || !root || typeof shell.rescanNative !== 'function') return false;
  return runNativeScan(() => shell.rescanNative(root), {
    title: '正在重新扫描…', sub: root, background, nonBlocking: state.tracks.length > 0
  });
}

async function runNativeScan(scan, { title, sub, background = false, nonBlocking = false }) {
  if (nativeScanInFlight) {
    if (!background) toast('音乐库正在扫描，请稍等');
    return false;
  }
  const token = state.scanToken;
  nativeScanInFlight = { foreground: !background && !nonBlocking };
  bindNativeScanProgress();
  if (nativeScanInFlight.foreground) showScan(title, sub);
  else renderLibraryInfo();
  try {
    const result = await scan();
    if (!result || result.canceled || token !== state.scanToken) return false;
    if (!result.report || !Array.isArray(result.tracks)) throw new Error('没有收到完整的音乐库扫描结果');
    applyNativeLibrary(result.root, result.tracks, { report: result.report, silent: background });
    return true;
  } catch (err) {
    if (token === state.scanToken) {
      state.nativeScanWarning = state.scanReport
        ? '扫描未完成，保留上次的音乐库结果。'
        : '未能读取音乐文件夹，可重新扫描或选择文件夹。';
      if (!background) toast(`扫描失败：${err?.message || err}`);
      else if (!state.scanReport) toast(state.nativeScanWarning);
    }
    return false;
  } finally {
    if (nativeScanInFlight.foreground) hideScan();
    nativeScanInFlight = null;
    renderLibraryInfo();
    if (!refs.reportOverlay.hidden) renderScanReport();
  }
}

/* 预加载首屏少量缩略图，避免和滚动时的图片解码争抢资源 */
function preloadLibraryCovers() {
  const seen = new Set();
  const urls = [];
  state.albums.slice(0, 12).forEach((album) => {
    if (album.coverUrl) urls.push(thumbUrlFor(album.coverUrl, 400));
  });

  const run = () => {
    urls.forEach((url) => {
      if (!url || seen.has(url)) return;
      seen.add(url);
      const img = new Image();
      if (/^https?:\/\//i.test(url)) img.crossOrigin = 'anonymous';
      img.decoding = 'async';
      img.src = url;
    });
  };

  if (typeof requestIdleCallback === 'function') requestIdleCallback(run, { timeout: 1200 });
  else setTimeout(run, 200);
}

const nativeRootKey = (root) => String(root || '').replace(/\\/g, '/').replace(/\/+$/, '') || '/';

function rebuildTrackIndex() {
  state.tracksById = new Map(state.tracks.map((track) => [track.id, track]));
}

function applyNativeLibrary(root, nativeTracks, { silent = false, fromCache = false, report = null } = {}) {
  state.scanToken++;
  const sameRoot = Boolean(state.nativeRoot && nativeRootKey(root) === nativeRootKey(state.nativeRoot));
  const oldTracks = new Map((sameRoot ? state.tracks : []).map((track) => [track.path, track]));
  const oldArt = new Map((sameRoot ? state.artists : []).map((artist) => [artist.name, artist.imageUrl]));
  const oldAlbumAnchor = sameRoot && state.albums.find((album) => album.key === state.activeAlbumKey)?.tracks[0]?.path;
  const oldArtistAnchor = sameRoot && state.artists.find((artist) => artist.name === state.activeArtist)?.tracks[0]?.path;
  const scrollTop = sameRoot ? refs.main.scrollTop : 0;
  const focusedId = sameRoot && document.activeElement?.dataset.track;
  const priorPos = playbackTime();
  const priorPlaying = state.playing;
  if (!sameRoot) {
    stopAndReset();
    resetCovers();
    clearArtistImages();
    closeArtistPip();
    state.view = 'albums';
    state.activeAlbumKey = null;
    state.activeArtist = null;
    state.albumReturn = null;
    state.albumReturnArtist = null;
    state.songPages.clear();
    state.idSeq = 0;
  }

  state.dirHandle = null;
  state.webLibraryId = null;
  state.nativeRoot = root;
  state.dirName = String(root).split(/[\\/]/).filter(Boolean).pop() || root;
  state.demo = false;
  state.viewList = [];
  let refreshCurrent = false;
  let refreshLyrics = false;
  state.tracks = nativeTracks.map((t) => {
    const prior = oldTracks.get(t.path);
    const coverUrl = t.coverKey ? coverUrlForKey(t.coverKey)
      : (t.coverPath ? mediaUrlForPath(t.coverPath, t.coverRevision) : null);
    const lyricsUnchanged = prior && prior._scannedLyrics === (t.lyrics || '')
      && prior.embeddedLyrics === (t.embeddedLyrics || '') && prior.nativePath === t.nativePath;
    if (prior && prior.id === state.currentId) {
      refreshCurrent = prior.title !== t.title || prior.artist !== t.artist || prior.album !== t.album
        || prior.coverUrl !== coverUrl || prior.bitsPerSample !== t.bitsPerSample || prior.sampleRate !== t.sampleRate;
      refreshLyrics = !lyricsUnchanged;
    }
    const track = Object.assign(prior || {}, {
      id: prior ? prior.id : ++state.idSeq,
      name: t.name,
      path: t.path,
      dirPath: t.dirPath,
      nativePath: t.nativePath,
      handle: null,
      dirHandle: null,
      title: t.title,
      artist: t.artist,
      album: t.album,
      albumArtist: t.albumArtist,
      year: t.year,
      trackNo: t.trackNo,
      discNo: t.discNo,
      composer: t.composer,
      coverUrl,
      lyricHandle: null,
      lyrics: lyricsUnchanged ? prior.lyrics : (t.lyrics || ''),
      _scannedLyrics: t.lyrics || '',
      embeddedLyrics: t.embeddedLyrics || '',
      tagsRead: true,
      format: t.format,
      size: 0,
      sampleRate: t.sampleRate,
      bitsPerSample: t.bitsPerSample,
      channels: t.channels,
      duration: t.duration || prior?.duration || 0,
      needsConvert: t.needsConvert
    });
    if (!lyricsUnchanged) {
      delete track._lyrics;
      delete track._lyricsSource;
      delete track._nativeLyricsChecked;
    }
    return track;
  });
  rebuildTrackIndex();

  state.albums = groupAlbums(state.tracks);
  state.artists = groupArtists(state.tracks);
  for (const artist of state.artists) {
    artist.imageUrl = oldArt.get(artist.name) || null;
    oldArt.delete(artist.name);
  }
  for (const url of oldArt.values()) if (url) URL.revokeObjectURL(url);
  state.viewList = state.tracks;
  if (state.view === 'album' && !state.albums.some((album) => album.key === state.activeAlbumKey)) {
    state.activeAlbumKey = state.tracks.find((track) => track.path === oldAlbumAnchor)?.albumKey || null;
    if (!state.activeAlbumKey) state.view = 'albums';
  }
  if (state.view === 'artist' && !state.artists.some((artist) => artist.name === state.activeArtist)) {
    const anchorTrack = state.tracks.find((track) => track.path === oldArtistAnchor);
    state.activeArtist = anchorTrack ? artistNameOf(anchorTrack) : null;
    if (!state.activeArtist) state.view = 'artists';
  }

  const filteredQueue = state.queue.filter((track) => state.tracksById.has(track.id));
  const currentRemoved = state.currentId != null && !currentTrack();
  const pendingRemoved = pendingLoad && !state.tracksById.has(pendingLoad.track.id);
  if (currentRemoved) {
    forgetResume();
    stopAndReset();
    state.queue = filteredQueue;
  } else if (filteredQueue.length !== state.queue.length) {
    state.queue = filteredQueue;
    saveResume(true);
  }
  if (pendingRemoved && !currentRemoved) {
    const previous = currentTrack();
    if (previous) void loadCurrent(previous, { startSecs: priorPos, autoplay: priorPlaying });
    else {
      stopAndReset();
      state.queue = filteredQueue;
    }
  }

  state.scanReport = {
    dirName: state.dirName,
    supported: state.tracks.length,
    unsupported: Number.isInteger(report?.unsupported) ? report.unsupported : null,
    metadataFallbacks: Number.isInteger(report?.metadataFallbacks) ? report.metadataFallbacks : 0,
    failed: Number.isInteger(report?.failed) ? report.failed : 0,
    byExt: Array.isArray(report?.byExt) ? report.byExt : [],
    samples: Array.isArray(report?.samples) ? report.samples : [],
    skippedDirs: Array.isArray(report?.skippedDirs) ? report.skippedDirs : []
  };
  state.nativeScanWarning = fromCache ? '正在显示上次的音乐库结果。' : '';

  if (!fromCache) {
    idbSet('nativeLibraryCache', { root, tracks: nativeTracks, report }).catch(() => { /* ignore */ });
  }

  refs.libFolder.classList.remove('restore');
  renderLibraryInfo();
  render();
  refs.main.scrollTop = scrollTop;
  if (focusedId && state.tracksById.has(Number(focusedId))) {
    $(`.song-row[data-track="${Number(focusedId)}"]`, refs.content)?.focus({ preventScroll: true });
  }
  if (currentTrack() && refreshCurrent) updateNowPlaying(currentTrack(), { refreshLyrics });
  else if (currentTrack() && refreshLyrics) loadLyricsFor(currentTrack());
  if (sameRoot) {
    renderQueue();
    renderNpQueuePop();
  }
  preloadLibraryCovers();
  if (currentRemoved) toast('正在播放的文件已不在曲库中，已保留其余队列');
  else if (!silent) toast(`已载入 ${state.tracks.length} 首歌曲`);
}

async function restorePermission() {
  if (!state.dirHandle) return;
  try {
    const permission = await state.dirHandle.requestPermission({ mode: 'read' });
    if (permission === 'granted') {
      refs.libFolder.classList.remove('restore');
      await loadLibrary(state.dirHandle);
      await restoreResume();
    } else {
      toast('没有获得文件夹读取权限');
    }
  } catch (_) {
    toast('无法恢复文件夹权限');
  }
}

function isCoverName(name) {
  const dot = name.lastIndexOf('.');
  const base = (dot >= 0 ? name.slice(0, dot) : name).toLowerCase();
  return base.startsWith('cover') || base.startsWith('folder')
    || base === 'front' || base === 'album' || base === 'albumart' || base === 'artwork';
}

async function collectFiles(root, token) {
  const files = [];
  const images = new Map();
  const lyrics = new Map();
  const unsupportedByExt = new Map();
  const unsupportedSamples = [];
  const skippedDirs = [];
  let unsupported = 0;
  let totalFiles = 0;
  let dirCount = 0;
  let lastUpdate = 0;

  async function walk(dir, dirPath) {
    if (token !== state.scanToken) return;
    dirCount++;

    const now = performance.now();
    if (now - lastUpdate > 140) {
      lastUpdate = now;
      updateScan(0, `正在浏览 · ${dirCount} 个文件夹 · 已找到 ${files.length} 首`);
    }

    let iterator;
    try { iterator = dir.values(); } catch (_) { return; }

    for await (const entry of iterator) {
      if (token !== state.scanToken) return;

      if (entry.kind === 'directory') {
        const name = entry.name.toLowerCase();
        if (name.startsWith('.') || SKIP_DIRS.has(name) || name === '@eadir') {
          if (skippedDirs.length < 50) skippedDirs.push({ path: dirPath + entry.name });
          continue;
        }
        await walk(entry, dirPath + entry.name + '/');
        continue;
      }

      const name = entry.name;
      const dot = name.lastIndexOf('.');
      const ext = dot >= 0 ? name.slice(dot + 1).toLowerCase() : '';
      totalFiles++;

      if (SUPPORTED_AUDIO.has(ext)) {
        files.push({ handle: entry, name, dirPath, path: dirPath + name, dirHandle: dir });
      } else if (UNSUPPORTED_AUDIO.has(ext)) {
        unsupported++;
        unsupportedByExt.set(ext, (unsupportedByExt.get(ext) || 0) + 1);
        if (unsupportedSamples.length < 100) unsupportedSamples.push({ path: dirPath + name, ext });
      } else if (ext === 'lrc') {
        if (!lyrics.has(dirPath)) lyrics.set(dirPath, new Map());
        lyrics.get(dirPath).set(name.slice(0, dot).trim().toLowerCase(), entry);
      } else if (IMAGE_EXT.has(ext) && isCoverName(name) && !images.has(dirPath)) {
        images.set(dirPath, entry);
      }
    }
  }

  await walk(root, '');
  return {
    files,
    images,
    lyrics,
    unsupported,
    totalFiles,
    unsupportedByExt,
    unsupportedSamples,
    skippedDirs
  };
}

function readTags(file) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (tags, failed = false) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      const out = tags || {};
      // 读失败（含超时）的标记一下：这种结果不进缓存，下次扫描会重读
      if (failed) out.__failed = true;
      resolve(out);
    };
    const timer = setTimeout(() => finish({}, true), 6000);

    try {
      jsmediatags.read(file, {
        onSuccess: (result) => finish(result.tags || {}),
        onError: () => finish({}, true)
      });
    } catch (_) {
      finish({}, true);
    }
  });
}

function pictureToURL(picture) {
  if (!picture || !picture.data) return null;
  const bytes = picture.data instanceof Uint8Array ? picture.data : new Uint8Array(picture.data);
  const blob = new Blob([bytes], { type: picture.format || 'image/jpeg' });
  return URL.createObjectURL(blob);
}

/* 从文件夹名猜碟号：Disc 1 / CD2 / Disk-03 之类 */
function discFromPath(dirPath) {
  const parts = String(dirPath || '').split('/');
  for (let i = parts.length - 1; i >= 0; i--) {
    const match = parts[i].match(/(?:^|[^a-z])(?:cd|disc|disk)\s*[-_]?\s*(\d{1,2})\b/i);
    if (match) return Number(match[1]);
  }
  return 0;
}

function matchLyricHandle(file, title, artist, lyrics) {
  const lrcMap = lyrics && lyrics.get(file.dirPath);
  if (!lrcMap) return null;

  const base = file.name.replace(/\.[^.]+$/, '');
  const keys = [
    base.trim().toLowerCase(),
    String(title || '').trim().toLowerCase(),
    `${artist} - ${title}`.trim().toLowerCase(),
    `${title} - ${artist}`.trim().toLowerCase()
  ];
  for (const key of keys) {
    if (lrcMap.has(key)) return lrcMap.get(key);
  }
  return null;
}

async function parseFile(file, lyrics) {
  let tags = {};
  let rawFile = null;
  let tagsRead = false;
  try {
    rawFile = await file.handle.getFile();
    tags = await readTags(rawFile);
    tagsRead = !tags.__failed;
  } catch (_) { /* 读取失败就用文件名 */ }

  const ext = (file.name.split('.').pop() || '').toLowerCase();
  const format = ext.toUpperCase();
  let flacInfo = null;
  if (rawFile && ext === 'flac') {
    try { flacInfo = await readFlacInfo(rawFile); } catch (_) { /* ignore */ }
  }

  const base = file.name.replace(/\.[^.]+$/, '');
  const title = tagText(tags.title) || base;
  const artist = tagText(tags.artist) || '未知艺术家';
  const album = tagText(tags.album) || folderName(file.dirPath) || '未知专辑';
  const albumArtist = tagText(tags.albumartist || tags.albumArtist);
  const year = tagText(tags.year);
  const trackNo = parseInt(tagText(tags.track).split('/')[0], 10) || 0;
  const discTag = tagText(tags.disc || tags.discnumber || tags.DISCNUMBER || tags.DISC || tags.discNumber);
  const discNo = parseInt(String(discTag).split('/')[0], 10) || discFromPath(file.dirPath) || 0;
  const composer = tagText(tags.composer || tags.TCOM);

  const lyricHandle = matchLyricHandle(file, title, artist, lyrics);

  let embeddedLyrics = extractEmbeddedLyrics(tags);
  if (!embeddedLyrics && rawFile && /\.flac$/i.test(file.name)) {
    try { embeddedLyrics = await readFlacLyrics(rawFile); } catch (_) { /* ignore */ }
  }

  let coverUrl = null;
  let coverKey = null;
  let coverBlob = null;
  if (tags.picture && tags.picture.data) {
    const bytes = tags.picture.data instanceof Uint8Array
      ? tags.picture.data
      : new Uint8Array(tags.picture.data);
    coverKey = `${album}|${artist}|${bytes.length}`;
    const key = `pic:${coverKey}`;
    if (state.coverCache.has(key)) {
      coverUrl = state.coverCache.get(key);
    } else {
      coverBlob = new Blob([bytes], { type: tags.picture.format || 'image/jpeg' });
      coverUrl = URL.createObjectURL(coverBlob);
      state.coverCache.set(key, coverUrl);
      state.coverURLs.push(coverUrl);
    }
  }

  return {
    id: ++state.idSeq,
    name: file.name,
    path: file.path,
    dirPath: file.dirPath,
    handle: file.handle,
    dirHandle: file.dirHandle,
    title,
    artist,
    album,
    albumArtist,
    year,
    trackNo,
    discNo,
    composer,
    coverUrl,
    lyricHandle,
    embeddedLyrics,
    tagsRead,
    format,
    size: rawFile ? rawFile.size : 0,
    sampleRate: flacInfo ? flacInfo.sampleRate : 0,
    bitsPerSample: flacInfo ? flacInfo.bitsPerSample : 0,
    channels: flacInfo ? flacInfo.channels : 0,
    duration: flacInfo ? flacInfo.duration : 0,
    _mtime: rawFile ? rawFile.lastModified : 0,
    _coverKey: coverKey,
    _coverBlob: coverBlob
  };
}

function cacheRecordFor(track) {
  return {
    path: track.path,
    size: track.size,
    mtime: track._mtime || 0,
    coverKey: track._coverKey || null,
    meta: {
      title: track.title,
      artist: track.artist,
      album: track.album,
      albumArtist: track.albumArtist || '',
      year: track.year || '',
      trackNo: track.trackNo || 0,
      discNo: track.discNo || 0,
      composer: track.composer || '',
      format: track.format,
      sampleRate: track.sampleRate || 0,
      bitsPerSample: track.bitsPerSample || 0,
      channels: track.channels || 0,
      duration: track.duration || 0,
      embeddedLyrics: track.embeddedLyrics || '',
      tagsRead: track.tagsRead !== false
    }
  };
}

/* 命中缓存：文件大小和修改时间都没变，就直接用上次解析好的标签 */
async function trackFromCache(file, cache, lyrics) {
  const entry = cache.get(file.path);
  if (!entry || !entry.meta) return null;

  let raw;
  try { raw = await file.handle.getFile(); } catch (_) { return null; }
  if (entry.size !== raw.size || entry.mtime !== raw.lastModified) return null;

  const meta = entry.meta;
  return {
    id: ++state.idSeq,
    name: file.name,
    path: file.path,
    dirPath: file.dirPath,
    handle: file.handle,
    dirHandle: file.dirHandle,
    title: meta.title,
    artist: meta.artist,
    album: meta.album,
    albumArtist: meta.albumArtist || '',
    year: meta.year || '',
    trackNo: meta.trackNo || 0,
    discNo: meta.discNo || 0,
    composer: meta.composer || '',
    coverUrl: null,
    lyricHandle: matchLyricHandle(file, meta.title, meta.artist, lyrics),
    embeddedLyrics: meta.embeddedLyrics || '',
    tagsRead: meta.tagsRead !== false,
    format: meta.format || (file.name.split('.').pop() || '').toUpperCase(),
    size: raw.size,
    sampleRate: meta.sampleRate || 0,
    bitsPerSample: meta.bitsPerSample || 0,
    channels: meta.channels || 0,
    duration: meta.duration || 0,
    _coverKey: entry.coverKey || null
  };
}

async function applyCachedCovers(tracks) {
  const keys = new Set();
  for (const track of tracks) {
    if (!track.coverUrl && track._coverKey) keys.add(track._coverKey);
  }
  if (!keys.size) return;

  let rows;
  try { rows = await idbStoreGetMany('covers', [...keys]); } catch (_) { return; }

  const urls = new Map();
  for (const [key, row] of rows) {
    if (!row || !row.blob) continue;
    const url = URL.createObjectURL(row.blob);
    urls.set(key, url);
    state.coverURLs.push(url);
  }

  for (const track of tracks) {
    if (!track.coverUrl && track._coverKey && urls.has(track._coverKey)) {
      track.coverUrl = urls.get(track._coverKey);
    }
  }
}

async function parseTracks(files, images, lyrics, token) {
  const cache = await loadLibraryCache();
  const tracks = new Array(files.length);
  const cacheWrites = [];
  const coverBlobs = new Map();
  let nextIndex = 0;
  let done = 0;
  let failed = 0;
  let fromCache = 0;

  async function worker() {
    while (true) {
      const index = nextIndex++;
      if (index >= files.length) return;
      if (token !== state.scanToken) return;

      const file = files[index];
      try {
        let track = await trackFromCache(file, cache, lyrics);
        if (track) {
          fromCache++;
        } else {
          track = await parseFile(file, lyrics);
          // 标签读失败的先不缓存，下次扫描会重试
          if (track.tagsRead) {
            cacheWrites.push(cacheRecordFor(track));
            if (track._coverBlob && track._coverKey && !coverBlobs.has(track._coverKey)) {
              coverBlobs.set(track._coverKey, track._coverBlob);
            }
          }
        }
        tracks[index] = track;
      } catch (_) {
        failed++;
        tracks[index] = null;
      }
      if (token !== state.scanToken) return;

      done++;
      if (done % 8 === 0 || done === files.length) {
        const label = fromCache === done ? '正在载入曲库' : '正在读取标签';
        updateScan(done / files.length, `${label} · ${done} / ${files.length}`);
      }
    }
  }

  await Promise.all([worker(), worker(), worker(), worker()]);
  if (token !== state.scanToken) return [];

  const valid = tracks.filter(Boolean);

  if (valid.some((track) => !track.coverUrl && track._coverKey)) {
    updateScan(0.96, '正在恢复封面…');
    await applyCachedCovers(valid);
  }

  if (valid.length) updateScan(0.97, `正在匹配封面 · ${valid.length} 首`);
  await attachFolderCovers(valid, images);

  try {
    if (cacheWrites.length || coverBlobs.size) {
      updateScan(0.99, '正在保存曲库索引…');
      await idbStorePutMany('lib', cacheWrites);
      if (coverBlobs.size) {
        await idbStorePutMany('covers', [...coverBlobs].map(([key, blob]) => ({ key, blob })));
      }
    }
    await pruneLibraryCache(files.map((file) => file.path));
  } catch (_) { /* 缓存失败不影响播放 */ }

  for (const track of valid) {
    delete track._coverBlob;
    delete track._coverKey;
    delete track._mtime;
  }

  return { tracks: valid, failed, fromCache };
}

async function attachFolderCovers(tracks, images) {
  const byDir = new Map();

  for (const track of tracks) {
    if (track.coverUrl) continue;
    if (!byDir.has(track.dirPath)) byDir.set(track.dirPath, []);
    byDir.get(track.dirPath).push(track);
  }

  for (const [dirPath, list] of byDir) {
    const imageHandle = images.get(dirPath);
    if (!imageHandle) continue;

    try {
      const imageFile = await imageHandle.getFile();
      const url = URL.createObjectURL(imageFile);
      state.coverURLs.push(url);
      for (const track of list) track.coverUrl = url;
    } catch (_) { /* ignore */ }
  }
}

/* ---------- 歌词 ---------- */

function extractEmbeddedLyrics(tags) {
  if (!tags) return '';
  const candidates = Object.keys(tags).filter((key) => /lyric|uslt|sylt/i.test(key));
  for (const key of candidates) {
    const value = tags[key];
    if (Array.isArray(value)) {
      const text = value.map(tagText).filter(Boolean).join('\n');
      if (text) return text;
    } else {
      const text = tagText(value);
      if (text) return text;
    }
  }
  return '';
}

function decodeLyricBuffer(buffer) {
  try {
    return new TextDecoder('utf-8', { fatal: true }).decode(buffer).replace(/^﻿/, '');
  } catch (utf8Error) {
    try {
      return new TextDecoder('gbk').decode(buffer).replace(/^﻿/, '');
    } catch (gbkError) {
      return new TextDecoder('utf-8').decode(buffer).replace(/^﻿/, '');
    }
  }
}

async function readLyricHandle(handle) {
  const file = await handle.getFile();
  const buffer = await file.arrayBuffer();
  return decodeLyricBuffer(buffer);
}

async function readFlacLyrics(file) {
  if (!file) return '';

  const probeSize = Math.min(file.size, 65536);
  const probe = new Uint8Array(await file.slice(0, probeSize).arrayBuffer());
  let start = -1;
  for (let i = 0; i + 4 <= probe.length; i++) {
    if (probe[i] === 0x66 && probe[i + 1] === 0x4c && probe[i + 2] === 0x61 && probe[i + 3] === 0x43) {
      start = i;
      break;
    }
  }
  if (start < 0) return '';

  let offset = start + 4;
  const decoder = new TextDecoder('utf-8');

  while (offset + 4 <= file.size) {
    const header = new Uint8Array(await file.slice(offset, offset + 4).arrayBuffer());
    const last = (header[0] & 0x80) !== 0;
    const type = header[0] & 0x7f;
    const length = (header[1] << 16) | (header[2] << 8) | header[3];
    offset += 4;

    if (type === 4) {
      const block = new Uint8Array(await file.slice(offset, offset + length).arrayBuffer());
      const view = new DataView(block.buffer, block.byteOffset, block.byteLength);
      let pos = 0;

      if (pos + 4 > block.length) return '';
      const vendorLength = view.getUint32(pos, true);
      pos += 4 + vendorLength;
      if (pos + 4 > block.length) return '';
      const count = view.getUint32(pos, true);
      pos += 4;

      for (let i = 0; i < count; i++) {
        if (pos + 4 > block.length) break;
        const commentLength = view.getUint32(pos, true);
        pos += 4;
        if (pos + commentLength > block.length) break;
        const comment = decoder.decode(block.subarray(pos, pos + commentLength));
        pos += commentLength;
        const equals = comment.indexOf('=');
        if (equals <= 0) continue;
        const key = comment.slice(0, equals).toUpperCase();
        if (key === 'LYRICS' || key === 'UNSYNCEDLYRICS' || key === 'UNSYNCHRONISEDLYRICS' || key === 'SYNCEDLYRICS') {
          return comment.slice(equals + 1).trim();
        }
      }
    }

    offset += length;
    if (last) break;
  }

  return '';
}

async function readFlacInfo(file) {
  if (!file) return null;

  const probeSize = Math.min(file.size, 65536);
  const probe = new Uint8Array(await file.slice(0, probeSize).arrayBuffer());
  let start = -1;
  for (let i = 0; i + 4 <= probe.length; i++) {
    if (probe[i] === 0x66 && probe[i + 1] === 0x4c && probe[i + 2] === 0x61 && probe[i + 3] === 0x43) {
      start = i;
      break;
    }
  }
  if (start < 0) return null;

  let offset = start + 4;
  while (offset + 4 <= file.size) {
    const header = new Uint8Array(await file.slice(offset, offset + 4).arrayBuffer());
    const last = (header[0] & 0x80) !== 0;
    const type = header[0] & 0x7f;
    const length = (header[1] << 16) | (header[2] << 8) | header[3];
    offset += 4;

    if (type === 0) {
      const block = new Uint8Array(await file.slice(offset, offset + length).arrayBuffer());
      if (block.length < 18) return null;
      const sampleRate = (block[10] << 12) | (block[11] << 4) | (block[12] >> 4);
      const channels = ((block[12] >> 1) & 0x07) + 1;
      const bitsPerSample = (((block[12] & 0x01) << 4) | (block[13] >> 4)) + 1;
      const totalSamples = (block[13] & 0x0f) * 4294967296
        + block[14] * 16777216
        + block[15] * 65536
        + block[16] * 256
        + block[17];
      return {
        sampleRate,
        channels,
        bitsPerSample,
        totalSamples,
        duration: sampleRate ? totalSamples / sampleRate : 0
      };
    }

    offset += length;
    if (last) break;
  }

  return null;
}

async function findLyricInDir(track) {
  if (!track.dirHandle) return '';

  const base = track.name.replace(/\.[^.]+$/, '').trim().toLowerCase();
  const title = String(track.title || '').trim().toLowerCase();
  const artist = String(track.artist || '').trim().toLowerCase();
  const targets = new Set([base, title]);
  if (artist && title) {
    targets.add(`${artist} - ${title}`);
    targets.add(`${title} - ${artist}`);
  }

  try {
    for await (const entry of track.dirHandle.values()) {
      if (entry.kind !== 'file' || !/\.lrc$/i.test(entry.name)) continue;
      const name = entry.name.replace(/\.lrc$/i, '').trim().toLowerCase();
      if (targets.has(name)) return await readLyricHandle(entry);
    }
  } catch (error) { /* ignore */ }

  return '';
}

function parseLRC(text) {
  const timed = [];
  const plain = [];
  let offset = 0;

  const offsetMatch = text.match(/\[offset:\s*([+-]?\d+)\s*\]/i);
  if (offsetMatch) offset = Number(offsetMatch[1]) / 1000;

  for (const rawLine of text.split(/\r?\n/)) {
    const raw = rawLine.trim();
    if (!raw) continue;
    if (/^\[(ti|ar|al|by|offset|re|ve|length):/i.test(raw)) continue;

    const stamps = [...raw.matchAll(/\[(\d{1,3}):(\d{1,2})(?:[.:](\d{1,3}))?\]/g)];
    if (stamps.length) {
      const content = raw.replace(/\[[^\]]*\]/g, '').trim();
      if (!content) continue;
      for (const stamp of stamps) {
        const minutes = Number(stamp[1]);
        const seconds = Number(stamp[2]);
        const fraction = Number((stamp[3] || '0').padEnd(3, '0').slice(0, 3)) / 1000;
        timed.push({ time: minutes * 60 + seconds + fraction + offset, text: content });
      }
    } else {
      plain.push({ time: null, text: raw });
    }
  }

  if (timed.length) {
    timed.sort((a, b) => a.time - b.time);
    return { lines: timed, synced: true };
  }
  return { lines: plain, synced: false };
}

function onlineLyricsKey(track) {
  // 不带时长：MP3 扫描时还没拿到时长，带上会让同一首歌前后落到不同缓存
  return [track.artist || '', track.title || '', track.album || '']
    .join('|')
    .toLowerCase();
}

function pickBestLyrics(items, track) {
  if (!Array.isArray(items) || !items.length) return null;

  const normalize = (value) => String(value || '').toLowerCase().replace(/\s+/g, ' ').trim();
  const title = normalize(track.title);
  const artist = normalize(track.artist);
  const album = normalize(track.album);
  const duration = Number(track.duration) || 0;

  let best = null;
  let bestScore = -Infinity;

  for (const item of items) {
    if (!item) continue;

    const itemTitle = normalize(item.trackName);
    const itemArtist = normalize(item.artistName);
    const itemAlbum = normalize(item.albumName);
    let score = 0;

    if (itemTitle === title) score += 4;
    else if (itemTitle.includes(title) || title.includes(itemTitle)) score += 1;
    if (itemArtist === artist) score += 3;
    else if (itemArtist.includes(artist) || artist.includes(itemArtist)) score += 1;
    if (album && itemAlbum === album) score += 2;
    if (duration && item.duration) score -= Math.min(3, Math.abs(item.duration - duration) / 8);
    if (item.syncedLyrics) score += 0.5;

    if (score > bestScore) {
      bestScore = score;
      best = item;
    }
  }

  return best;
}

function cleanOnlineTitle(title) {
  return String(title || '')
    .replace(/\s*[\(\[](?:[^\)\]]*?(?:remaster(?:ed)?|deluxe|stereo mix|mono mix|anniversary|bonus)[^\)\]]*?)[\)\]]/gi, '')
    // 末尾的 " - Remastered 2011" / " - 2011 Remaster" / " - Deluxe Edition" 之类
    .replace(/\s*[-–—]\s*(?:\d{4}\s*)?(?:digital\s+)?(?:remaster(?:ed)?|deluxe(?:\s+edition)?|anniversary(?:\s+edition)?)\b.*$/i, '')
    .replace(/\s+/g, ' ')
    .trim();
}

const LYRICS_API = 'https://lrclib.net/api';
const LYRICS_TIMEOUT = 8000;
const LYRICS_MISS_TTL = 6 * 60 * 60 * 1000;

let lyricsCtl = null;
let prefetchCtl = null;

function abortLyricsRequest() {
  if (!lyricsCtl) return;
  try { lyricsCtl.abort(); } catch (_) { /* ignore */ }
  lyricsCtl = null;
}

function newLyricsController(timeout = LYRICS_TIMEOUT) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeout);
  return {
    signal: controller.signal,
    abort() { clearTimeout(timer); try { controller.abort(); } catch (_) { /* ignore */ } },
    finish() { clearTimeout(timer); }
  };
}

async function readLyricsCache(key) {
  try {
    const cached = await idbGet(`onlineLyrics:${key}`);
    if (typeof cached === 'string') return cached;
    // 没找到的结果也缓存 6 小时，避免每次播放都重新查一遍
    if (cached && cached.empty && Date.now() - (cached.ts || 0) < LYRICS_MISS_TTL) return '';
  } catch (_) { /* ignore */ }
  return null;
}

function writeLyricsCache(key, text) {
  idbSet(`onlineLyrics:${key}`, text || { empty: true, ts: Date.now() }).catch(() => {});
}

function lyricsApi(path, params, signal) {
  return fetch(`${LYRICS_API}/${path}?${new URLSearchParams(params).toString()}`, { signal });
}

/* 只管网络和缓存，不碰界面：正式加载和后台预取共用 */
async function fetchOnlineLyrics(track, signal) {
  const key = onlineLyricsKey(track);
  const cached = await readLyricsCache(key);
  if (cached !== null) return cached;

  const artist = String(track.artist || '').trim();
  const hasArtist = artist && artist !== '未知艺术家';
  let text = '';
  // 只有「服务确实查过、确实没有」才写未命中缓存；超时、限流之类的临时失败不写
  let definitive = true;

  // 精确接口：一次往返就能拿到；不带专辑和时长（对不上会 404 或走服务端慢路径）
  if (hasArtist) {
    try {
      const res = await lyricsApi('get', { track_name: track.title, artist_name: artist }, signal);
      if (res.ok) {
        const item = await res.json();
        text = (item && (item.syncedLyrics || item.plainLyrics)) || '';
      } else if (res.status !== 404) {
        definitive = false;
      }
    } catch (err) {
      if (err && err.name === 'AbortError') throw err;
      definitive = false;
    }
  }

  // 搜索兜底：原始标题和去掉 Remaster 等后缀的标题并发发出去，省一轮往返
  if (!text) {
    const titles = [...new Set([track.title, cleanOnlineTitle(track.title)].filter(Boolean))];
    const groups = await Promise.all(titles.map(async (title) => {
      try {
        const res = await lyricsApi('search', { track_name: title, artist_name: artist }, signal);
        if (!res.ok) { definitive = false; return []; }
        const items = await res.json();
        return Array.isArray(items) ? items : [];
      } catch (err) {
        if (err && err.name === 'AbortError') throw err;
        definitive = false;
        return [];
      }
    }));
    const best = pickBestLyrics(groups.flat(), track);
    text = best ? (best.syncedLyrics || best.plainLyrics || '') : '';
  }

  if (text || definitive) writeLyricsCache(key, text);
  return text;
}

async function loadOnlineLyrics(track, token) {
  if (!state.onlineLyrics) return '';

  const cached = await readLyricsCache(onlineLyricsKey(track));
  if (cached !== null) return cached;
  if (!state.onlineLyrics || token !== state.lyricToken) return '';
  // 本地已经先找到并渲染了歌词，别再用提示盖上去
  if (state.lyrics.lines.length) return '';

  showLyricsMessage('正在查找在线歌词…');

  abortLyricsRequest();
  const ctl = newLyricsController();
  lyricsCtl = ctl;
  try {
    const text = await fetchOnlineLyrics(track, ctl.signal);
    return token === state.lyricToken ? text : '';
  } catch (_) {
    return '';
  } finally {
    ctl.finish();
    if (lyricsCtl === ctl) lyricsCtl = null;
  }
}

/* 后台预取下一首的歌词：切歌时歌词已经在缓存里 */
let prefetchTimer = null;

function cancelLyricsPrefetch() {
  clearTimeout(prefetchTimer);
  if (prefetchCtl) prefetchCtl.abort();
  prefetchCtl = null;
}

function scheduleLyricsPrefetch() {
  clearTimeout(prefetchTimer);
  prefetchTimer = setTimeout(() => {
    if (!state.onlineLyrics) return;
    const index = currentQueueIndex();
    const nextTrack = index >= 0 ? state.queue[index + 1] : null;
    if (!nextTrack || nextTrack._lyrics) return;
    if (nextTrack.lyrics || nextTrack.embeddedLyrics || nextTrack.lyricHandle) return;

    if (prefetchCtl) { try { prefetchCtl.abort(); } catch (_) { /* ignore */ } }
    // 预取在后台跑，可以等久一点，网络慢的时候也能把结果存进缓存
    const ctl = newLyricsController(20000);
    prefetchCtl = ctl;
    fetchOnlineLyrics(nextTrack, ctl.signal)
      .catch(() => '')
      .finally(() => {
        ctl.finish();
        if (prefetchCtl === ctl) prefetchCtl = null;
      });
  }, 1200);
}

function resetLyricsManual() {
  clearTimeout(state.lyricsManualTimer);
  state.lyricsManualTimer = null;
  state.lyricsManualUntil = 0;
  state.lyricsY = 0;
  state.lyricsMinY = 0;
  state.lyricsMaxY = 0;
  if (refs.npLyricsInner) refs.npLyricsInner.classList.remove('manual');
}

function showLyricsMessage(text) {
  resetLyricsManual();
  state.lyrics = { lines: [], synced: false, activeIndex: -1 };
  refs.npLyrics.classList.remove('unsynced');
  refs.npLyricsInner.className = 'np-lyrics-inner message';
  refs.npLyricsInner.style.transform = '';
  refs.npLyricsInner.innerHTML = `<div class="lyrics-empty"><div class="lyrics-empty-title">${esc(text)}</div></div>`;
}

function showLyricsEmpty() {
  resetLyricsManual();
  state.lyrics = { lines: [], synced: false, activeIndex: -1 };
  refs.npLyrics.classList.remove('unsynced');
  refs.npLyricsInner.className = 'np-lyrics-inner message';
  refs.npLyricsInner.style.transform = '';
  refs.npLyricsInner.innerHTML = `
    <div class="lyrics-empty">
      <div class="lyrics-empty-title">暂无歌词</div>
      <div class="lyrics-empty-hint">把同名 .lrc 文件放在歌曲旁边，或写入内嵌歌词</div>
    </div>`;
}

function renderLyrics() {
  resetLyricsManual();
  const { lines, synced } = state.lyrics;
  refs.npLyrics.classList.toggle('unsynced', !synced);
  refs.npLyricsInner.className = 'np-lyrics-inner';
  refs.npLyricsInner.style.transform = '';
  refs.npLyricsInner.innerHTML = lines
    .map((line, index) => `<div class="lyric-line" data-lyric-index="${index}">${esc(line.text)}</div>`)
    .join('');
  replayClass(refs.npLyricsInner, 'lyrics-in');
}

function syncLyrics(force = false) {
  const lyrics = state.lyrics;
  if (!lyrics || !lyrics.synced || !lyrics.lines.length) return;

  const now = playbackTime() + 0.15;
  let index = -1;
  for (let i = 0; i < lyrics.lines.length; i++) {
    if (lyrics.lines[i].time <= now) index = i;
    else break;
  }

  if (index === lyrics.activeIndex && !force) return;
  lyrics.activeIndex = index;

  const elements = refs.npLyricsInner.children;
  for (let i = 0; i < elements.length; i++) {
    if (elements[i].classList.contains('lyric-line')) {
      elements[i].classList.toggle('active', i === index);
      elements[i].classList.toggle('near', index >= 0 && Math.abs(i - index) === 1);
    }
  }

  const containerHeight = refs.npLyrics.clientHeight;
  if (!containerHeight) return;

  const first = elements[0];
  const last = elements[elements.length - 1];
  if (first && last) {
    state.lyricsMaxY = containerHeight / 2 - first.offsetTop - first.offsetHeight / 2;
    state.lyricsMinY = containerHeight / 2 - last.offsetTop - last.offsetHeight / 2;
  }

  if (!force && Date.now() < state.lyricsManualUntil) return;

  if (force) {
    clearTimeout(state.lyricsManualTimer);
    state.lyricsManualTimer = null;
    state.lyricsManualUntil = 0;
    refs.npLyricsInner.classList.remove('manual');
  }

  const target = index >= 0 ? index : 0;
  const element = elements[target];
  if (!element) return;

  const y = containerHeight / 2 - element.offsetTop - element.offsetHeight / 2;
  state.lyricsY = y;
  refs.npLyricsInner.style.transform = `translateY(${y}px)`;
}

function onLyricsWheel(event) {
  if (!state.lyrics.synced || !state.lyrics.lines.length) return;

  const inner = refs.npLyricsInner;
  const containerHeight = refs.npLyrics.clientHeight;
  const innerHeight = inner.offsetHeight;
  if (innerHeight <= containerHeight) return;

  event.preventDefault();

  const minY = Number.isFinite(state.lyricsMinY) ? state.lyricsMinY : Math.min(0, containerHeight - innerHeight);
  const maxY = Number.isFinite(state.lyricsMaxY) ? state.lyricsMaxY : 0;
  const current = Number.isFinite(state.lyricsY) ? state.lyricsY : 0;
  const next = Math.max(minY, Math.min(maxY, current - event.deltaY));

  state.lyricsY = next;
  state.lyricsManualUntil = Date.now() + 5000;
  inner.classList.add('manual');
  inner.style.transform = `translateY(${next}px)`;

  clearTimeout(state.lyricsManualTimer);
  state.lyricsManualTimer = setTimeout(() => {
    state.lyricsManualUntil = 0;
    state.lyricsManualTimer = null;
    inner.classList.remove('manual');
    syncLyrics(true);
  }, 5000);
}

async function loadLyricsFor(track) {
  const token = ++state.lyricToken;

  if (track._lyrics && (track._lyricsSource !== 'online' || state.onlineLyrics)) {
    state.lyrics = { ...track._lyrics, activeIndex: -1 };
    renderLyrics();
    syncLyrics(true);
    scheduleLyricsPrefetch();
    return;
  }

  state.lyrics = { lines: [], synced: false, activeIndex: -1 };
  showLyricsMessage('正在载入歌词…');

  let text = '';
  let fromOnline = false;
  if (track.lyrics) text = track.lyrics;
  if (!text && track.embeddedLyrics) text = track.embeddedLyrics;

  // 桌面版按需读取单曲本地 .lrc / 内嵌歌词
  if (!text && track.nativePath && !track._nativeLyricsChecked
    && window.desktopShell && typeof window.desktopShell.readTrackLyrics === 'function') {
    track._nativeLyricsChecked = true;
    try {
      const localText = await window.desktopShell.readTrackLyrics(track.nativePath);
      if (localText && localText.trim()) {
        text = localText;
        track.lyrics = localText;
      }
    } catch (_) { /* ignore */ }
  }
  if (token !== state.lyricToken) return;

  // 扫描时已经配好同名 .lrc，这里只读那个小文件，很快
  if (!text && track.lyricHandle) {
    try { text = await readLyricHandle(track.lyricHandle); } catch (error) { /* ignore */ }
  }

  // 在线查询和剩下的本地查找同时进行，谁先有结果用谁
  let online = null;
  if (!text && state.onlineLyrics) online = loadOnlineLyrics(track, token);

  // 扫描时已经读过标签、确认没有内嵌歌词，就不必再读一遍整个文件
  if (!text && track.handle && !track.tagsRead) {
    try {
      const raw = await track.handle.getFile();
      const tags = await readTags(raw);
      text = extractEmbeddedLyrics(tags);
      if (!text && /\.flac$/i.test(track.name)) text = await readFlacLyrics(raw);
    } catch (error) { /* ignore */ }
  }
  if (!text && track.dirHandle) {
    try { text = await findLyricInDir(track); } catch (error) { /* ignore */ }
  }

  if (token !== state.lyricToken) return;

  if (text) {
    // 本地已经找到，在线请求不用再等了
    if (online) abortLyricsRequest();
  } else if (online) {
    text = await online;
    fromOnline = !!text;
  }

  if (token !== state.lyricToken) return;
  if (!text || !text.trim()) { showLyricsEmpty(); scheduleLyricsPrefetch(); return; }

  const parsed = parseLRC(text);
  if (!parsed.lines.length) { showLyricsEmpty(); scheduleLyricsPrefetch(); return; }

  track._lyrics = parsed;
  track._lyricsSource = fromOnline ? 'online' : 'local';
  state.lyrics = { ...parsed, activeIndex: -1 };
  renderLyrics();
  syncLyrics(true);
  scheduleLyricsPrefetch();
}

const albumTextKey = (text) => String(text || '').normalize('NFKC').trim().toLowerCase();

function albumLocation(track) {
  const parts = String(track.dirPath || '').split(/[\\/]/).filter(Boolean);
  const discFolder = /^(?:cd|disc|disk|碟)\s*[-_.]?\s*(\d{1,2})$/i.exec(parts.at(-1) || '');
  const leaf = parts.at(-1);
  if (discFolder) parts.pop();
  const album = String(track.album || '').trim();
  const title = (discFolder && albumTextKey(album) === albumTextKey(leaf) ? '' : album)
    || parts.at(-1) || '未知专辑';
  return { title, directory: parts.join('/'), disc: Number(discFolder?.[1]) || 0 };
}

function groupAlbums(tracks) {
  const map = new Map();
  const locations = tracks.map(albumLocation);
  const knownAlbumArtists = new Map();
  const directoryTitle = ({ directory, title }) => JSON.stringify([directory, albumTextKey(title)]);

  // Missing Album Artist tags inherit an unambiguous tag from the same release directory.
  tracks.forEach((track, index) => {
    const artist = String(track.albumArtist || '').trim();
    if (!artist) return;
    const localKey = directoryTitle(locations[index]);
    if (!knownAlbumArtists.has(localKey)) knownAlbumArtists.set(localKey, new Map());
    knownAlbumArtists.get(localKey).set(albumTextKey(artist), artist);
  });

  tracks.forEach((track, index) => {
    const location = locations[index];
    const { title, directory, disc } = location;
    const known = knownAlbumArtists.get(directoryTitle(location));
    const albumArtist = String(track.albumArtist || '').trim()
      || (known?.size === 1 ? known.values().next().value : '');
    const key = albumArtist
      ? JSON.stringify(['tag', albumTextKey(title), albumTextKey(albumArtist)])
      : JSON.stringify(['folder', albumTextKey(title), directory, directory ? '' : albumTextKey(artistNameOf(track))]);
    track.albumKey = key;
    track.albumDiscNo = track.discNo || disc;

    let album = map.get(key);
    if (!album) {
      album = {
        key,
        title,
        artist: cleanArtistName(albumArtist),
        year: track.year || '',
        coverUrl: track.coverUrl || null,
        tracks: []
      };
      map.set(key, album);
    }

    album.tracks.push(track);
    if (!album.coverUrl && track.coverUrl) album.coverUrl = track.coverUrl;
    if (!album.year && track.year) album.year = track.year;
  });

  for (const album of map.values()) {
    // 先按碟号，再按音轨号：多碟专辑不会把两张碟的第 1 首混在一起
    album.tracks.sort((a, b) => (a.albumDiscNo || 0) - (b.albumDiscNo || 0)
      || (a.trackNo || 999) - (b.trackNo || 999)
      || cmpZh(a.name, b.name));

    const artists = [...new Set(album.tracks.map((track) => artistNameOf(track)).filter(Boolean))];
    if (!album.artist) {
      album.artist = artists.length > 1 ? '多位艺术家' : (artists[0] || '未知艺术家');
    }
  }

  return [...map.values()].sort((a, b) => cmpZh(a.title, b.title));
}

function groupArtists(tracks) {
  const map = new Map();

  for (const track of tracks) {
    const name = artistNameOf(track);
    let artist = map.get(name);
    if (!artist) {
      artist = { name, tracks: [], albums: new Set(), imageUrl: null };
      map.set(name, artist);
    }
    artist.tracks.push(track);
    artist.albums.add(track.albumKey);
  }

  for (const artist of map.values()) {
    artist.tracks.sort((a, b) => cmpZh(a.title, b.title));
    artist.albumCount = artist.albums.size;
  }

  return [...map.values()].sort((a, b) => cmpZh(a.name, b.name));
}

/* 在线头像只在选择启用后查询可见歌手，关闭立即停止排队及客户端请求。 */
let artistImageBatch = null;

function cancelArtistImages() {
  if (!artistImageBatch) return;
  artistImageBatch.controller.abort();
  artistImageBatch.observer?.disconnect();
  artistImageBatch = null;
}

function clearArtistImages() {
  cancelArtistImages();
  for (const artist of state.artists) {
    if (artist.imageUrl) URL.revokeObjectURL(artist.imageUrl);
    artist.imageUrl = null;
  }
}

function loadArtistImages() {
  cancelArtistImages();
  if (!nativeMediaBase || !state.onlineArtistImages || state.demo
    || (state.view !== 'artists' && state.view !== 'artist')) return;

  const byName = new Map(state.artists.map((artist) => [artist.name, artist]));
  const entries = $$('.artist-avatar[data-artist-name]', refs.content)
    .map((element) => ({ element, artist: byName.get(element.dataset.artistName) }))
    .filter(({ artist }) => artist && !artist.imageUrl && artist.name !== '未知艺术家');
  if (!entries.length) return;
  const batch = { controller: new AbortController(), observer: null };
  artistImageBatch = batch;
  const { signal } = batch.controller;
  const waiting = [];
  let active = 0;

  const pump = () => {
    while (active < 3 && waiting.length && !signal.aborted && state.onlineArtistImages) {
      const { element, artist } = waiting.shift();
      active++;
      fetch(artistImageUrl(artist.name), { signal })
        .then((response) => response.ok ? response.blob() : null)
        .then((blob) => {
          if (signal.aborted || !state.onlineArtistImages || !element.isConnected
            || !blob?.size || !blob.type.startsWith('image/')) return;
          artist.imageUrl = URL.createObjectURL(blob);
          element.outerHTML = artistAvatarHTML(artist, element.classList.contains('artist-avatar-lg') ? 'artist-avatar-lg' : '');
        })
        .catch(() => { /* 隐藏联网错误，保留歌手首字母 */ })
        .finally(() => { active--; pump(); });
    }
  };

  if (typeof IntersectionObserver === 'function') {
    const byElement = new Map(entries.map((entry) => [entry.element, entry]));
    batch.observer = new IntersectionObserver((changes) => {
      if (signal.aborted) return;
      for (const { target, isIntersecting } of changes) {
        if (!isIntersecting || !byElement.has(target)) continue;
        waiting.push(byElement.get(target));
        byElement.delete(target);
        batch.observer.unobserve(target);
      }
      pump();
    }, { root: refs.main, rootMargin: '120px' });
    entries.forEach(({ element }) => batch.observer.observe(element));
  } else {
    waiting.push(...entries.slice(0, 60));
    pump();
  }
}

function stopAndReset() {
  loadSeq++;
  const shouldStopExclusive = nativeExclusiveLoaded || pendingLoad?.exclusive;
  pendingLoad = null;
  standardSeek = null;
  closeNowPlaying(true);
  closeQueue();

  try { audio.pause(); } catch (_) { /* ignore */ }
  audio.removeAttribute('src');
  try { audio.load(); } catch (_) { /* ignore */ }
  if (shouldStopExclusive) {
    const api = exclusiveApi();
    exclusiveCommand(() => stopExclusive(api)).catch(() => {});
  }
  clearExclusiveState();
  stopProgressLoop();

  if (state.currentURL) {
    try { URL.revokeObjectURL(state.currentURL); } catch (_) { /* ignore */ }
    state.currentURL = null;
  }

  state.currentId = null;
  state.playing = false;
  state.queue = [];
  state.queuePages.drawer = 0;
  state.queuePages.nowPlaying = 0;
  resumeQueueWrite = null;

  refs.pbTitle.textContent = '还没有播放';
  refs.pbArtist.textContent = '选择一首歌开始';
  refs.pbCover.classList.remove('ph');
  refs.pbCover.style.backgroundImage = '';
  refs.pbCover.innerHTML = '';

  refs.npTitle.textContent = '—';
  refs.npArtist.textContent = '—';
  refs.npQuality.textContent = '';
  refs.npCover.classList.remove('ph');
  refs.npCover.style.backgroundImage = '';
  refs.npCover.innerHTML = '';
  setNpBackground('');
  paintedTrackId = null;

  state.lyricToken++;
  abortLyricsRequest();
  cancelLyricsPrefetch();
  showLyricsEmpty();
  closeNpQueuePop();

  document.title = '吗喽音乐 · 本地音乐播放器';

  updatePlayState();
  updateProgress();
  markPlayingAlbum();
  renderQueue();
}

function renderLibraryInfo(label) {
  const status = nativeScanInFlight && !nativeScanInFlight.foreground ? '（正在检查更新）'
    : (state.nativeScanWarning && state.nativeRoot ? '（扫描状态见详情）' : '');
  refs.libFolder.textContent = label || ((state.dirName || '未选择文件夹') + status);
  refs.libFolder.title = state.nativeScanWarning || refs.libFolder.textContent;
  refs.trackCount.textContent = state.tracks.length ? `${state.tracks.length} 首歌曲` : '0 首歌曲';
}

async function loadLibrary(handle) {
  const token = ++state.scanToken;

  stopAndReset();
  resetCovers();
  clearArtistImages();

  state.dirHandle = handle;
  state.webLibraryId = localRecordId();
  state.nativeRoot = null;
  state.dirName = handle.name;
  state.demo = false;
  state.tracks = [];
  state.tracksById.clear();
  state.albums = [];
  state.artists = [];
  state.viewList = [];
  state.scanReport = null;
  state.nativeScanWarning = '';
  state.view = 'albums';
  state.activeAlbumKey = null;
  state.activeArtist = null;
  state.albumReturn = null;
  state.albumReturnArtist = null;
  state.songPages.clear();
  state.idSeq = 0;

  refs.libFolder.classList.remove('restore');
  renderLibraryInfo(handle.name);
  renderEmpty();
  showScan('正在查找音乐文件…', handle.name);

  // 换了音乐库文件夹就丢掉上一份缓存，避免张冠李戴
  try {
    const prevHandle = await idbGet('dirHandle');
    let sameRoot = false;
    if (prevHandle) {
      if (typeof prevHandle.isSameEntry === 'function') sameRoot = await prevHandle.isSameEntry(handle);
      else if (prevHandle.name) sameRoot = prevHandle.name === handle.name;
    }
    if (!sameRoot) {
      await idbStoreClear('lib');
      await idbStoreClear('covers');
    } else {
      const savedId = await idbGet('webLibraryId');
      if (typeof savedId === 'string' && token === state.scanToken) state.webLibraryId = savedId;
    }
  } catch (_) { /* ignore */ }

  try {
    const {
      files, images, lyrics, unsupported,
      totalFiles, unsupportedByExt, unsupportedSamples, skippedDirs
    } = await collectFiles(handle, token);
    if (token !== state.scanToken) return;

    const reportBase = {
      dirName: handle.name,
      totalFiles,
      unsupported,
      byExt: [...unsupportedByExt.entries()].sort((a, b) => b[1] - a[1]),
      samples: unsupportedSamples,
      skippedDirs
    };

    if (!files.length) {
      state.scanReport = { ...reportBase, supported: 0 };
      hideScan();
      toast(`这个文件夹里没有找到支持的音频文件${unsupported ? `，跳过 ${unsupported} 个暂不支持的格式` : ''}`);
      return;
    }

    updateScan(0, `找到 ${files.length} 首歌曲，正在读取标签…`);
    const { tracks, failed, fromCache } = await parseTracks(files, images, lyrics, token);
    if (token !== state.scanToken) return;

    state.tracks = tracks;
    rebuildTrackIndex();
    state.albums = groupAlbums(tracks);
    state.artists = groupArtists(tracks);
    state.viewList = tracks;
    state.scanReport = { ...reportBase, supported: tracks.length, failed };

    try {
      await idbSet('dirHandle', handle);
      await idbSet('webLibraryId', state.webLibraryId);
    } catch (_) { /* ignore */ }

    renderLibraryInfo();
    render();

    const cachedHint = fromCache >= tracks.length ? '（来自索引）' : (fromCache ? `（${fromCache} 首来自索引）` : '');
    toast(`已载入 ${tracks.length} 首歌曲${cachedHint}${failed ? `，${failed} 首读取失败` : ''}${unsupported ? `，跳过 ${unsupported} 个暂不支持的格式` : ''}`);
    fillDurations(tracks, token);
  } catch (err) {
    console.error(err);
    toast('扫描失败：' + (err.message || err));
  } finally {
    if (token === state.scanToken) hideScan();
  }
}

async function fillDurations(tracks, token) {
  const pending = tracks.filter((t) => !t.duration).slice(0, 500);
  if (!pending.length) return;

  let index = 0;
  const learned = new Map();

  const probe = (url) => new Promise((resolve) => {
    const probeAudio = new Audio();
    let finished = false;

    const finish = (value) => {
      if (finished) return;
      finished = true;
      clearTimeout(timer);
      probeAudio.removeAttribute('src');
      try { probeAudio.load(); } catch (_) { /* ignore */ }
      resolve(value);
    };

    const timer = setTimeout(() => finish(0), 6000);
    probeAudio.preload = 'metadata';
    probeAudio.onloadedmetadata = () => finish(Number.isFinite(probeAudio.duration) ? probeAudio.duration : 0);
    probeAudio.onerror = () => finish(0);
    probeAudio.src = url;
  });

  async function worker() {
    while (true) {
      if (token !== state.scanToken) return;
      const i = index++;
      if (i >= pending.length) return;

      const track = pending[i];
      try {
        const url = await getTrackURL(track);
        const duration = await probe(url);
        if (url.startsWith('blob:')) URL.revokeObjectURL(url);
        if (duration > 0 && !track.duration) {
          track.duration = duration;
          updateDurationCell(track);
          if (track.path) learned.set(track.path, duration);
        }
      } catch (_) { /* ignore */ }
    }
  }

  await Promise.all([worker(), worker()]);
  if (learned.size) await patchCachedDurations(learned);
}

/* 探测到的时长写回缓存，下次启动不用再探测 */
async function patchCachedDurations(map) {
  try {
    const database = await db();
    await new Promise((resolve) => {
      const tx = database.transaction('lib', 'readwrite');
      const store = tx.objectStore('lib');
      for (const [path, duration] of map) {
        const req = store.get(path);
        req.onsuccess = () => {
          const record = req.result;
          if (!record || !record.meta) return;
          record.meta.duration = duration;
          store.put(record);
        };
      }
      tx.oncomplete = () => resolve();
      tx.onerror = () => resolve();
    });
  } catch (_) { /* ignore */ }
}

function updateDurationCell(track) {
  $$(`.song-row[data-track="${track.id}"] .dur`).forEach((el) => {
    el.textContent = fmt(track.duration);
  });
  if (track.id === state.currentId) refs.npQuality.textContent = formatQuality(track);
}

/* ---------- 演示音乐库 ---------- */

function loadDemo() {
  state.scanToken++;
  stopAndReset();
  resetCovers();
  clearArtistImages();

  state.demo = true;
  state.dirHandle = null;
  state.webLibraryId = null;
  state.nativeRoot = null;
  state.dirName = '演示音乐库';
  state.idSeq = 0;
  state.artists = [];
  state.scanReport = null;
  state.nativeScanWarning = '';
  state.view = 'albums';
  state.activeAlbumKey = null;
  state.activeArtist = null;
  state.albumReturn = null;
  state.albumReturnArtist = null;
  state.songPages.clear();

  const demoTracks = window.DEMO_TRACKS || [];
  state.tracks = demoTracks.map((item) => ({
    id: ++state.idSeq,
    name: item.src.split('/').pop(),
    path: item.src,
    dirPath: 'demo',
    handle: null,
    src: item.src,
    title: item.title,
    artist: item.artist,
    album: item.album,
    albumArtist: item.artist,
    year: item.year || '',
    trackNo: item.trackNo || 0,
    coverUrl: item.cover ? `${item.cover}?v=2` : null,
    duration: item.duration || 0,
    format: 'MP3',
    size: 0,
    sampleRate: 0,
    bitsPerSample: 0,
    channels: 0,
    lyrics: item.lyrics || '',
    embeddedLyrics: '',
    lyricHandle: null,
    dirHandle: null
  }));

  state.albums = groupAlbums(state.tracks);
  state.artists = groupArtists(state.tracks);
  rebuildTrackIndex();
  state.viewList = state.tracks;

  refs.libFolder.classList.remove('restore');
  renderLibraryInfo();
  render();
  toast('已载入演示音乐库');
}

/* ---------- 交互 ---------- */

function onContentClick(event) {
  const page = event.target.closest('.song-table [data-page-action]');
  if (page) return changeSongPage(page);

  const playAlbumBtn = event.target.closest('[data-play-album]');
  if (playAlbumBtn) {
    const album = state.albums.find((a) => a.key === playAlbumBtn.dataset.playAlbum);
    if (!album || !album.tracks.length) return;

    // 网格上的小播放键只播放，不跳转；详情页的「播放全部」才进全屏
    const isDetailButton = playAlbumBtn.classList.contains('primary-btn');
    if (isDetailButton) {
      // 从详情页左侧那张大封面长成全屏页的封面
      playAllThenOpen(album.tracks, album.tracks[0], $('.detail-cover', refs.content));
    } else {
      startPlayback(album.tracks, album.tracks[0]);
    }
    return;
  }

  const playArtistBtn = event.target.closest('[data-play-artist]');
  if (playArtistBtn) {
    const artist = state.artists.find((a) => a.name === playArtistBtn.dataset.playArtist);
    if (artist && artist.tracks.length) {
      const list = state.view === 'artist' && state.viewList.length ? state.viewList : artist.tracks;
      playAllThenOpen(list, list[0]);
    }
    return;
  }

  const backArtistsBtn = event.target.closest('[data-back-artists]');
  if (backArtistsBtn) {
    const name = state.activeArtist;
    navigateWith(() => {
      state.view = 'artists';
      state.activeArtist = null;
      render();
      refs.main.scrollTop = scrollMemory.artists || 0;
    }, {
      from: $('.artist-avatar-lg', refs.content),
      toSelector: name ? `.artist-card[data-artist="${CSS.escape(name)}"] .artist-avatar` : null
    });
    return;
  }

  const backBtn = event.target.closest('[data-back]');
  if (backBtn) {
    const key = state.activeAlbumKey;
    const returnTo = state.albumReturn;
    navigateWith(() => {
      if (returnTo === 'artist') {
        state.view = 'artist';
        state.activeArtist = state.albumReturnArtist;
        state.activeAlbumKey = null;
        state.albumReturn = null;
        state.albumReturnArtist = null;
      } else if (returnTo === 'artists') {
        state.view = 'artists';
        state.activeAlbumKey = null;
        state.albumReturn = null;
        state.albumReturnArtist = null;
      } else {
        state.view = 'albums';
        state.activeAlbumKey = null;
      }
      render();
      refs.main.scrollTop = returnTo === 'artist'
        ? (scrollMemory.artist || 0)
        : (returnTo === 'artists' ? (scrollMemory.artists || 0) : (scrollMemory.albums || 0));
    }, {
      from: $('.detail-cover', refs.content),
      toSelector: returnTo === 'artists' || !key
        ? null
        : `.album-card[data-album="${CSS.escape(key)}"] .cover-wrap`
    });
    return;
  }

  const albumCard = event.target.closest('[data-album]');
  if (albumCard) {
    if (state.view === 'albums' || state.view === 'artist') scrollMemory[state.view] = refs.main.scrollTop;
    navigateWith(() => {
      state.albumReturn = state.view === 'artist' ? 'artist' : 'albums';
      state.albumReturnArtist = state.view === 'artist' ? state.activeArtist : null;
      state.view = 'album';
      state.activeAlbumKey = albumCard.dataset.album;
      render();
      refs.main.scrollTop = 0;
    }, { from: $('.cover-wrap', albumCard), toSelector: '.detail-cover' });
    return;
  }

  const artistAvatar = event.target.closest('.artist-card .artist-avatar');
  if (artistAvatar) {
    const card = artistAvatar.closest('[data-artist]');
    openArtistPip(card.dataset.artist, artistAvatar);
    return;
  }

  const artistCard = event.target.closest('[data-artist]');
  if (artistCard) {
    if (state.view === 'artists') scrollMemory.artists = refs.main.scrollTop;
    navigateWith(() => {
      state.view = 'artist';
      state.activeArtist = artistCard.dataset.artist;
      state.activeAlbumKey = null;
      state.albumReturn = null;
      state.albumReturnArtist = null;
      render();
      refs.main.scrollTop = 0;
    }, { from: $('.artist-avatar', artistCard), toSelector: '.artist-avatar-lg' });
    return;
  }

  const row = event.target.closest('[data-track]');
  if (row) {
    const id = Number(row.dataset.track);
    const list = state.viewList && state.viewList.length ? state.viewList : state.tracks;
    const track = list.find((t) => t.id === id) || state.tracks.find((t) => t.id === id);
    if (track) startPlayback(list.includes(track) ? list : state.tracks, track);
    return;
  }

  if (event.target.closest('#emptyPick')) {
    pickFolder();
    return;
  }

  if (event.target.closest('#demoBtn')) {
    loadDemo();
  }
}

/* 从详情页返回时回到原来的滚动位置 */
const scrollMemory = { albums: 0, artists: 0, artist: 0 };

function onQueueClick(event) {
  const page = event.target.closest('[data-page-action]');
  if (page) return changeQueuePage(page, 'drawer');
  const item = event.target.closest('[data-queue-index]');
  if (item) playFromQueueIndex(Number(item.dataset.queueIndex));
}

function onNowPlayingClick(event) {
  if (!refs.npQueuePop.classList.contains('show')) return;
  // 用事件派发时记下的路径判断，即使节点在冒泡途中被重绘掉也不会误判
  const path = event.composedPath();
  if (path.includes(refs.npQueuePop) || path.includes(refs.npQueueTopBtn)) return;
  if (path.some((el) => el.classList && el.classList.contains('np-bottom'))) return;
  closeNpQueuePop();
}

function onLyricClick(event) {
  const line = event.target.closest('[data-lyric-index]');
  if (!line || !state.lyrics.synced) return;

  const item = state.lyrics.lines[Number(line.dataset.lyricIndex)];
  if (!item || item.time == null) return;

  seekPlaybackTo(Math.max(0, item.time));
  if (isPlaybackPaused()) playAudio();
  updateProgress(true);
  syncLyrics(true);
}

function onKeydown(event) {
  const target = event.target;
  if (target && (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.tagName === 'SELECT' || target.isContentEditable)) {
    return;
  }

  // 键盘操作也算活跃，别让全屏页的控制栏藏着
  if (refs.nowplaying.classList.contains('show')) showNpChrome();

  // 歌手封面流打开时，方向键用来切换专辑
  if (refs.artistPip.classList.contains('show') && event.code !== 'Escape') {
    if (event.code === 'ArrowLeft' || event.code === 'ArrowRight' || event.code === 'Enter') {
      onPipKey(event);
      return;
    }
  }

  if (event.code === 'Space') {
    if (target && target.closest && target.closest('button')) return;
    event.preventDefault();
    togglePlay();
  } else if (event.code === 'ArrowRight' && state.currentId) {
    seekPlaybackTo(Math.min(playbackDuration(), playbackTime() + 5));
  } else if (event.code === 'ArrowLeft' && state.currentId) {
    seekPlaybackTo(Math.max(0, playbackTime() - 5));
  } else if (event.code === 'ArrowUp') {
    event.preventDefault();
    state.volume = Math.min(1, state.volume + 0.05);
    state.muted = false;
    applyVolume();
    savePrefs();
  } else if (event.code === 'ArrowDown') {
    event.preventDefault();
    state.volume = Math.max(0, state.volume - 0.05);
    state.muted = false;
    applyVolume();
    savePrefs();
  } else if (event.key && event.key.toLowerCase() === 'm' && !event.ctrlKey && !event.metaKey && !event.altKey) {
    toggleMute();
  } else if (event.code === 'Escape') {
    if (refs.artistPip.classList.contains('show')) closeArtistPip();
    else if (!refs.reportOverlay.hidden) closeScanReport();
    else if (refs.npQueuePop.classList.contains('show')) closeNpQueuePop();
    else if (refs.nowplaying.classList.contains('show')) closeNowPlaying();
    else if (refs.queueDrawer.classList.contains('show')) closeQueue();
  }
}

function bindUI() {
  hydrateIcons();

  $$('.sidebar-disclosure').forEach((button) => {
    const panel = document.getElementById(button.getAttribute('aria-controls'));
    button.addEventListener('click', () => {
      const expanded = panel.hidden;
      button.setAttribute('aria-expanded', String(expanded));
      panel.hidden = !expanded;
    });
  });

  $('#pickFolderBtn').addEventListener('click', pickFolder);
  $('#rescanBtn').addEventListener('click', () => {
    if (state.nativeRoot) rescanNative();
    else if (state.dirHandle) loadLibrary(state.dirHandle);
    else pickFolder();
  });
  refs.libFolder.addEventListener('click', restorePermission);
  refs.scanReportBtn.addEventListener('click', openScanReport);
  refs.reportClose.addEventListener('click', closeScanReport);
  refs.reportOverlay.addEventListener('click', (event) => {
    if (event.target === refs.reportOverlay) closeScanReport();
  });

  $$('#nav [data-view]').forEach((button) => {
    button.addEventListener('click', () => {
      closeArtistPip();
      const sameView = state.view === button.dataset.view;
      const update = () => {
        state.view = button.dataset.view;
        state.activeAlbumKey = null;
        state.activeArtist = null;
        state.albumReturn = null;
        state.albumReturnArtist = null;
        render();
        refs.main.scrollTop = 0;
      };
      if (sameView) {
        refs.main.scrollTo({ top: 0, behavior: reduceMotion.matches ? 'auto' : 'smooth' });
        return;
      }
      scrollMemory.albums = 0;
      scrollMemory.artists = 0;
      navigateWith(update);
    });
  });

  let topbarScrolled = false;
  refs.main.addEventListener('scroll', () => {
    const scrolled = refs.main.scrollTop > 6;
    if (scrolled !== topbarScrolled) {
      topbarScrolled = scrolled;
      refs.topbar.classList.toggle('scrolled', scrolled);
    }
  }, { passive: true });

  refs.content.addEventListener('click', onContentClick);

  refs.playBtn.addEventListener('click', togglePlay);
  refs.npPlay.addEventListener('click', togglePlay);
  refs.prevBtn.addEventListener('click', prev);
  refs.npPrev.addEventListener('click', prev);
  refs.nextBtn.addEventListener('click', next);
  refs.npNext.addEventListener('click', next);
  refs.muteBtn.addEventListener('click', toggleMute);
  refs.volume.addEventListener('input', onVolume);
  refs.npVolumeBtn.addEventListener('click', toggleNpVolume);
  refs.npVolume.addEventListener('input', onNpVolume);
  document.addEventListener('pointerdown', (event) => {
    if (!refs.npVolumeWrap.classList.contains('open')) return;
    if (refs.npVolumeWrap.contains(event.target)) return;
    setNpVolumeOpen(false);
  });
  refs.onlineLyricsToggle.addEventListener('change', () => {
    state.onlineLyrics = refs.onlineLyricsToggle.checked;
    if (!state.onlineLyrics) {
      abortLyricsRequest();
      cancelLyricsPrefetch();
    }
    savePrefs();
    const track = currentTrack();
    if (track) loadLyricsFor(track);
  });
  if (refs.onlineArtistImagesToggle) {
    refs.onlineArtistImagesToggle.addEventListener('change', () => {
      state.onlineArtistImages = refs.onlineArtistImagesToggle.checked;
      savePrefs();
      if (state.onlineArtistImages) {
        loadArtistImages();
      } else {
        clearArtistImages();
        for (const el of $$('.artist-avatar[data-artist-name]', refs.content)) {
          if (!$('.cover-img', el)) continue;
          el.outerHTML = artistAvatarHTML({ name: el.dataset.artistName }, el.classList.contains('artist-avatar-lg') ? 'artist-avatar-lg' : '');
        }
      }
    });
  }
  refs.seek.addEventListener('input', onSeek);
  refs.npSeek.addEventListener('input', onSeek);
  [refs.seek, refs.npSeek].forEach((el) => {
    el.addEventListener('pointerdown', () => { seeking = true; });
    el.addEventListener('change', () => {
      seeking = false;
      hideSeekTip(el);
    });
    el.addEventListener('pointercancel', () => { seeking = false; hideSeekTip(el); });
  });
  window.addEventListener('pointerup', () => {
    seeking = false;
    hideSeekTip(refs.seek);
    hideSeekTip(refs.npSeek);
  });

  refs.queueBtn.addEventListener('click', toggleQueue);
  refs.queueClose.addEventListener('click', closeQueue);
  refs.drawerScrim.addEventListener('click', closeQueue);
  refs.queueList.addEventListener('click', onQueueClick);

  refs.artistPip.addEventListener('click', (event) => {
    if (event.target === refs.artistPip || event.target === refs.artistPipScrim) closeArtistPip();
  });
  refs.pipClose.addEventListener('click', closeArtistPip);
  refs.pipTrack.addEventListener('wheel', onPipWheel, { passive: false });
  refs.pipTrack.addEventListener('click', onPipClick);
  refs.pipTrack.addEventListener('pointerdown', onPipPointerDown);
  refs.pipTrack.addEventListener('pointermove', onPipPointerMove);
  refs.pipTrack.addEventListener('pointerup', onPipPointerUp);
  refs.pipTrack.addEventListener('pointercancel', onPipPointerUp);
  refs.pipOpenArtist.addEventListener('click', () => {
    const name = pipArtistName;
    closeArtistPip();
    if (!name) return;
    state.view = 'artist';
    state.activeArtist = name;
    state.activeAlbumKey = null;
    state.albumReturn = null;
    state.albumReturnArtist = null;
    render();
    refs.main.scrollTop = 0;
  });

  refs.expandBtn.addEventListener('click', openNowPlaying);
  refs.pbTrack.addEventListener('click', openNowPlaying);
  refs.npClose.addEventListener('click', () => closeNowPlaying());
  refs.npQueueTopBtn.addEventListener('click', toggleNpQueuePop);
  // 编辑按钮会重绘自己的图标，点击目标可能因此脱离文档；
  // 这里止住冒泡，免得被全屏页的「点空白关闭队列」误判
  refs.npQueueEditBtn.addEventListener('click', (event) => {
    event.stopPropagation();
    toggleQueueEditing();
  });
  refs.npQueuePopList.addEventListener('click', onNpQueueClick);
  refs.npQueuePopList.addEventListener('pointerdown', onQueuePointerDown);
  refs.nowplaying.addEventListener('click', onNowPlayingClick);
  ['pointermove', 'pointerdown', 'wheel'].forEach((type) => {
    refs.nowplaying.addEventListener(type, showNpChrome, { passive: true });
  });
  refs.npLyricsInner.addEventListener('click', onLyricClick);
  refs.npLyrics.addEventListener('wheel', onLyricsWheel, { passive: false });
  window.addEventListener('resize', () => {
    syncLyrics(true);
    moveNavPill();
    if (refs.artistPip.classList.contains('show')) layoutPip(true);
    if (refs.nowplaying.classList.contains('show')) layoutNpVolume();
  });

  document.addEventListener('keydown', onKeydown);
  window.addEventListener('beforeunload', () => {
    saveResume(true);
    if (nativeExclusiveLoaded || pendingLoad?.exclusive) {
      loadSeq++;
      exclusiveCommand(() => stopExclusive(exclusiveApi())).catch(() => {});
    }
  });

  audio.addEventListener('timeupdate', () => { if (!state.exclusiveActive) updateProgress(); });
  audio.addEventListener('seeked', () => { if (!state.exclusiveActive) { updateProgress(true); syncLyrics(true); } });
  audio.addEventListener('loadedmetadata', () => {
    if (state.exclusiveActive) return;
    const jump = standardSeek;
    if (jump?.seq === loadSeq) {
      standardSeek = null;
      const duration = Number.isFinite(audio.duration) ? audio.duration : 0;
      const position = duration ? Math.min(duration, jump.position) : jump.position;
      audio.currentTime = jump.resume && duration > 0 && position > duration - 3 ? 0 : position;
      saveResume(true);
    }
    const track = currentTrack();
    if (track && Number.isFinite(audio.duration) && audio.duration > 0) {
      track.duration = audio.duration;
      updateDurationCell(track);
    }
    updateProgress(true);
  });
  audio.addEventListener('ended', () => { if (!state.exclusiveActive && !pendingLoad && audio.ended) next(); });
  audio.addEventListener('play', () => {
    if (state.exclusiveActive || audio.paused) return;
    state.playing = true;
    updatePlayState();
    startProgressLoop();
  });
  audio.addEventListener('pause', () => {
    if (state.exclusiveActive || pendingLoad || !audio.paused) return;
    state.playing = false;
    updatePlayState();
    stopProgressLoop();
    updateProgress();
    saveResume(true);
  });
  audio.addEventListener('error', () => {
    if (!state.exclusiveActive && state.currentId && audio.src) toast('无法播放这首歌，可能是格式不受支持');
  });

  const ex = exclusiveApi();
  if (ex) {
    ex.onEnded(handleExclusiveEnded);
    ex.onError(handleExclusiveError);
  }

  initMediaSession();
}

/* ---------- 个性化设置 ---------- */

function renderAudioModeStatus() {
  const status = refs.audioModeStatus;
  if (!status || !exclusiveApi()) return;
  let label = state.audioMode === 'exclusive' ? '下一首本地歌曲优先使用耳机独占' : '使用标准输出';
  if (state.currentId) {
    if (state.exclusiveActive) {
      label = state.playing ? '正在使用 WASAPI 独占输出' : '独占播放未运行';
    } else if (state.audioMode === 'exclusive') {
      label = '当前歌曲使用标准输出，后续歌曲仍会尝试独占';
    }
  }
  setText(status, label);
}

function initPreferences() {
  const preferences = [
    ['theme', 'button[data-theme]', 'theme', 'olive'],
    ['themeBg', 'button[data-bg]', 'bg', 'light'],
    ['fullscreenBg', 'button[data-fullscreen-bg]', 'fullscreenBg', 'blur']
  ];

  for (const [key, selector, option, defaultValue] of preferences) {
    const buttons = $$(selector, $('#preferencesPanel'));
    const apply = (value) => {
      document.documentElement.dataset[key] = value;
      buttons.forEach((button) => {
        const selected = button.dataset[option] === value;
        button.classList.toggle('active', selected);
        button.setAttribute('aria-pressed', String(selected));
      });
      if (key === 'themeBg') syncWindowBackground();
    };

    let savedValue;
    try { savedValue = localStorage.getItem(key); } catch (_) { }
    apply(buttons.some((button) => button.dataset[option] === savedValue) ? savedValue : defaultValue);

    buttons.forEach((button) => {
      button.addEventListener('click', () => {
        const value = button.dataset[option];
        apply(value);
        try { localStorage.setItem(key, value); } catch (_) { }
      });
    });
  }

  // 桌面版：耳机独占模式（WASAPI Exclusive）
  const audioModeButtons = $$('button[data-audio-mode]', $('#preferencesPanel'));
  if (audioModeButtons.length) {
    const applyAudioModeUI = (mode) => {
      state.audioMode = mode === 'exclusive' && !!exclusiveApi() ? 'exclusive' : 'shared';
      audioModeButtons.forEach((button) => {
        const selected = button.dataset.audioMode === state.audioMode;
        button.classList.toggle('active', selected);
        button.setAttribute('aria-pressed', String(selected));
      });
      renderAudioModeStatus();
    };

    let savedMode = 'shared';
    try { savedMode = localStorage.getItem('audioMode') || 'shared'; } catch (_) { }
    applyAudioModeUI(savedMode === 'exclusive' ? 'exclusive' : 'shared');

    audioModeButtons.forEach((button) => {
      button.addEventListener('click', async () => {
        const nextMode = button.dataset.audioMode === 'exclusive' ? 'exclusive' : 'shared';
        if (!exclusiveApi() || nextMode === state.audioMode) return;

        const pending = pendingLoad;
        const track = pending?.track || currentTrack();
        const pos = pending?.targetPos ?? playbackTime();
        const wasPlaying = pending?.autoplay ?? state.playing;
        applyAudioModeUI(nextMode);
        try { localStorage.setItem('audioMode', state.audioMode); } catch (_) { }

        if (!track || !track.nativePath) {
          toast(state.audioMode === 'exclusive' ? '已开启耳机独占，播放歌曲时生效' : '已关闭耳机独占');
          return;
        }

        const seq = loadSeq + 1;
        const ok = await loadCurrent(track, { startSecs: pos, autoplay: wasPlaying });
        if (!ok || seq !== loadSeq || state.audioMode !== nextMode) return;
        if (nextMode === 'shared') {
          toast('已切回标准输出');
        } else if (state.exclusiveActive) {
          const info = state.exclusiveInfo;
          if (state.playing && info?.outputRate && info.outputBits) {
            const rate = Number((info.outputRate / 1000).toFixed(3));
            toast(`WASAPI 独占输出 · ${info.outputBits}bit / ${rate}kHz`);
          } else {
            toast('已选择耳机独占，播放时启用');
          }
        }
      });
    });
  }
}

/* ---------- 桌面窗口按钮 ---------- */

/* 窗口底色跟当前页面一致：高 DPI 下窗口边缘可能漏出 1-2px 窗口底色 */
function syncWindowBackground() {
  const shell = window.desktopShell;
  if (!shell) return;
  const npOpen = refs.nowplaying && refs.nowplaying.classList.contains('show');
  const dark = document.documentElement.dataset.themeBg === 'dark';

  if (typeof shell.setBackgroundColor === 'function') {
    shell.setBackgroundColor(npOpen ? '#0f1214' : (dark ? '#0f131c' : '#f3f1ed'));
  }
  // 让系统按深色渲染窗口边缘（最大化时底部那圈细线会跟着变深）
  if (typeof shell.setAppearance === 'function') {
    shell.setAppearance(npOpen || dark ? 'dark' : 'light');
  }
}

function setupWindowControls() {
  const controls = window.desktopShell && window.desktopShell.windowControls;
  if (!controls) return;

  const minBtn = $('#wcMin');
  const maxBtn = $('#wcMax');
  const closeBtn = $('#wcClose');
  if (!minBtn || !maxBtn || !closeBtn) return;

  minBtn.addEventListener('click', () => controls.minimize());
  maxBtn.addEventListener('click', () => controls.toggleMaximize());
  closeBtn.addEventListener('click', () => controls.close());

  if (typeof controls.onStateChange === 'function') {
    controls.onStateChange((maximized) => {
      maxBtn.innerHTML = icon(maximized ? 'restore' : 'maximize', 14);
      maxBtn.title = maximized ? '还原' : '最大化';
      maxBtn.setAttribute('aria-label', maxBtn.title);
    });
  }

  // 双击顶栏空白处 = 最大化 / 还原
  $$('.topbar, .sidebar-brand, .np-top').forEach((el) => {
    el.addEventListener('dblclick', (event) => {
      if (event.target.closest('button, input, a')) return;
      controls.toggleMaximize();
    });
  });
}

/* ---------- 启动 ---------- */

async function restoreNativeLibrary() {
  const shell = window.desktopShell;
  const token = state.scanToken;
  try {
    const [root, cached, formerRoot] = await Promise.all([
      shell.getLibraryRoot(),
      idbGet('nativeLibraryCache').catch(() => null),
      idbGet('nativeRoot').catch(() => null)
    ]);
    const legacy = typeof formerRoot === 'string' && formerRoot ? formerRoot : cached?.root;
    if (typeof legacy === 'string' && legacy) legacyNativeRoot = nativeRootKey(legacy);
    if (token !== state.scanToken || nativeScanInFlight) return;
    if (!root) {
      if (legacyNativeRoot) {
        state.nativeScanWarning = '更新后需要重新选择原来的音乐文件夹，以恢复本地访问权限。';
        renderLibraryInfo('请重新选择原来的音乐文件夹');
        toast(state.nativeScanWarning);
      }
      return;
    }

    // Only show a cache for the directory previously authorised by the native picker.
    // An old renderer database cannot authorise a path on its own.
    const allowLegacy = legacyNativeRoot === nativeRootKey(root);
    if (cached && nativeRootKey(cached.root) === nativeRootKey(root) && Array.isArray(cached.tracks)) {
      applyNativeLibrary(root, cached.tracks, { silent: true, fromCache: true, report: cached.report });
      const appliedToken = state.scanToken;
      await restoreResume({ allowLegacy });
      if (appliedToken === state.scanToken && !state.demo) void rescanNative({ background: true });
    } else {
      state.nativeRoot = root;
      state.dirName = String(root).split(/[\\/]/).filter(Boolean).pop() || root;
      renderLibraryInfo();
      if (await rescanNative()) await restoreResume({ allowLegacy });
    }
  } catch (error) {
    if (token === state.scanToken) {
      state.nativeScanWarning = '无法恢复音乐库，请重新选择音乐文件夹。';
      toast(state.nativeScanWarning);
    }
    console.warn('恢复原生曲库失败', error);
  }
}

async function init() {
  await setupTauriShell();

  // 在桌面壳里运行时打开桌面模式：自绘窗口按钮、拖拽区
  if (window.desktopShell && window.desktopShell.isDesktop) {
    document.documentElement.classList.add('desktop');
    setupWindowControls();
    // A WebView reload can leave the previous document's native session alive.
    const ex = exclusiveApi();
    const oldSession = ex && await ex.state().catch(() => null);
    if (oldSession?.loadId != null) {
      nativeExclusiveLoaded = true;
      await stopExclusive(ex).catch(() => {});
    }
  }

  bindUI();
  restorePrefs();
  initPreferences(); // 初始化个性化设置
  applyVolume();
  applyOnlineLyricsUI();
  renderLibraryInfo();
  renderEmpty();

  const params = new URLSearchParams(location.search);
  if (params.has('demo')) {
    loadDemo();
    return;
  }

  // 先恢复已授权曲库和播放进度，再后台核对磁盘。
  if (window.desktopShell && window.desktopShell.hasNativeScan) {
    await restoreNativeLibrary();
    return;
  }

  try {
    const handle = await idbGet('dirHandle');
    if (!handle) return;

    state.dirHandle = handle;
    state.dirName = handle.name;

    let permission = 'prompt';
    try { permission = await handle.queryPermission({ mode: 'read' }); } catch (_) { /* ignore */ }

    if (permission === 'granted') {
      await loadLibrary(handle);
      await restoreResume();
    } else {
      refs.libFolder.textContent = `${handle.name}（未授权，点击恢复）`;
      refs.libFolder.title = refs.libFolder.textContent;
      refs.libFolder.classList.add('restore');
    }
  } catch (err) {
    console.warn('恢复音乐库失败', err);
  }
}

init();
