'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const appSource = fs.readFileSync(path.join(__dirname, '../js/app.js'), 'utf8');
assert.match(appSource, /\ninit\(\);\s*$/);
const withoutBoot = appSource.replace(/\ninit\(\);\s*$/, '');
const plain = (value) => JSON.parse(JSON.stringify(value));
const flush = () => new Promise((resolve) => setImmediate(resolve));
const root = 'C:\\本地 音乐';

class Element {
  constructor() {
    const classes = new Set();
    this.classList = {
      add: (...names) => names.forEach((name) => classes.add(name)),
      remove: (...names) => names.forEach((name) => classes.delete(name)),
      contains: (name) => classes.has(name),
      toggle: (name, on) => (on ?? !classes.has(name)) ? classes.add(name) : classes.delete(name)
    };
    this.style = { setProperty() {}, removeProperty() {} };
    this.dataset = {};
    this.listeners = new Map();
    this.matches = new Map();
    this.html = '';
    this.textContent = '';
    this.hidden = true;
    this.isConnected = true;
    this.scrollTop = 0;
    this.children = [];
  }
  get innerHTML() { return this.html; }
  set innerHTML(html) { this.html = html; }
  addEventListener(name, fn) { this.listeners.set(name, fn); }
  removeEventListener(name) { this.listeners.delete(name); }
  querySelector() { return null; }
  querySelectorAll(selector) { return this.matches.get(selector) || []; }
  appendChild(element) { this.children.push(element); }
  focus() {}
  setAttribute() {}
  removeAttribute() {}
  getBoundingClientRect() { return { left: 0, top: 0, right: 100, bottom: 100, width: 100, height: 100 }; }
}

class MockAudio extends Element {
  constructor() {
    super();
    this.currentTime = 0;
    this.duration = 180;
    this.readyState = 1;
    this.paused = true;
    this.pauseCount = 0;
    this.loadCount = 0;
  }
  pause() { this.paused = true; this.pauseCount++; }
  load() { this.loadCount++; }
  play() { this.paused = false; return Promise.resolve(); }
}

function fixture({ kv = new Map(), storage = new Map(), commands = {}, fetch } = {}) {
  const dom = new Map();
  const doc = new Element();
  doc.createElement = () => new Element();
  doc.querySelector = (selector) => {
    if (!dom.has(selector)) dom.set(selector, new Element());
    return dom.get(selector);
  };
  doc.documentElement = new Element();
  doc.body = new Element();
  const calls = [];
  const events = new Map();
  const window = new Element();
  window.__TAURI__ = {
    core: { invoke: async (command, args) => {
      calls.push({ command, args });
      if (command in commands) return commands[command](args);
      if (command === 'server_info') return { port: 47317, token: 'fixture-token' };
      if (command === 'get_library_root') return root;
      if (command === 'read_track_lyrics') return '';
      if (command === 'exclusive_state') return { loadId: null, active: false, playing: false };
      return null;
    } },
    event: { listen: async (name, fn) => { events.set(name, fn); } }
  };
  const windowStorage = {
    getItem: (key) => storage.get(key) ?? null,
    setItem: (key, value) => storage.set(key, String(value)),
    removeItem: (key) => storage.delete(key)
  };
  const context = vm.createContext({
    window, document: doc, navigator: {}, localStorage: windowStorage, Audio: MockAudio, URL, URLSearchParams,
    Image: class {}, AbortController, fetch: fetch || (() => Promise.reject(new Error('Fixture does not allow networking'))),
    console, kv, setTimeout: () => 1, clearTimeout() {}, requestAnimationFrame: () => 1, cancelAnimationFrame() {}
  });
  const run = (source) => vm.runInContext(source, context);
  run(withoutBoot + `
    idbGet = async (key) => kv.get(key);
    idbSet = async (key, value) => { kv.set(key, value); };
    preloadLibraryCovers = () => {};
    state.onlineLyrics = false;
  `);
  const input = (name, value) => { context[name] = value; };
  return { run, input, calls, events, context, window, storage, kv };
}

const track = (i, extras = {}) => ({
  path: `目录/${i}.flac`, nativePath: `${root}\\目录\\${i}.flac`, name: `${i}.flac`,
  dirPath: '目录', title: `曲目 ${i}`, artist: '某歌手', album: '专辑', albumArtist: '某歌手',
  duration: 180, format: 'FLAC', ...extras
});
const report = (n, unsupported = 0) => ({
  totalFiles: n + unsupported, supported: n, unsupported, failed: 0, metadataFallbacks: 0,
  byExt: unsupported ? [['aiff', unsupported]] : [],
  samples: unsupported ? [{ path: '未支持.aiff', ext: 'aiff' }] : [], skippedDirs: []
});
const seed = (app, tracks, stats = report(tracks.length)) => {
  app.input('fixtureRoot', root);
  app.input('fixtureTracks', tracks);
  app.input('fixtureReport', stats);
  app.run('applyNativeLibrary(fixtureRoot, fixtureTracks, {report: fixtureReport, silent:true})');
};

test('desktop IPC uses authenticated URLs and the scan report shape', async () => {
  const entries = [track(1, { coverPath: 'C:\\本地 音乐\\C++ 封面.png', coverRevision: 'revised' })];
  const app = fixture({ commands: {
    pick_folder: () => root,
    scan_library: ({ root: sentRoot }) => {
      assert.equal(sentRoot, root);
      return { tracks: entries, report: report(1, 2) };
    }
  } });
  await app.run('setupTauriShell()');
  assert.equal(await app.run('pickFolderNative()'), true);
  assert.equal(app.run('state.scanReport.unsupported'), 2);
  const artwork = app.run('state.tracks[0].coverUrl');
  assert.match(artwork, /%20/);
  assert.match(artwork, /C%2B%2B/);
  assert.equal(new URL(artwork).searchParams.get('path'), entries[0].coverPath);
  assert.equal(new URL(artwork).searchParams.get('v'), 'revised');
  assert.equal(new URL(artwork).searchParams.get('token'), 'fixture-token');
  const artist = app.run('artistImageUrl("C++ 乐队")');
  assert.equal(new URL(artist).searchParams.get('name'), 'C++ 乐队');
  assert.ok(!app.calls.some(({ command }) => command === 'set_library_root' || command === 'server_port'));
});

test('same-root rescan preserves playback, current ID, queue order, page and scroll', async () => {
  const original = [track(1), track(2), track(3)];
  const updated = [track(0), track(1), track(2, { title: '改名' }), track(3)];
  const app = fixture({ commands: { scan_library: () => ({ tracks: updated, report: report(4, 1) }) } });
  await app.run('setupTauriShell()');
  seed(app, original);
  await app.run(`state.view='artist'; state.activeArtist='某歌手'; render();
    startPlayback([state.tracks[2],state.tracks[1],state.tracks[0]], state.tracks[1])`);
  app.run(`audio.currentTime = 42; state.playing = true; refs.main.scrollTop = 47;
    globalThis.playingTrack = currentTrack(); globalThis.oldAudioLoads = audio.loadCount;`);
  assert.equal(await app.run('rescanNative()'), true);
  assert.equal(app.run('audio.loadCount === oldAudioLoads && currentTrack() === playingTrack && audio.currentTime === 42'), true);
  assert.equal(app.run('state.playing && state.view === "artist" && refs.main.scrollTop === 47'), true);
  assert.deepEqual(plain(app.run('state.queue.map(t => t.path)')), ['目录/3.flac', '目录/2.flac', '目录/1.flac']);
  assert.equal(app.run('currentTrack().title'), '改名');
  assert.equal(app.run('state.scanReport.unsupported'), 1);
});

test('scan failure and malformed result preserve the last good state and cache', async () => {
  let rejected = true;
  const app = fixture({ commands: { scan_library: () => {
    if (rejected) throw new Error('unavailable');
    return { tracks: [] };
  } } });
  await app.run('setupTauriShell()');
  seed(app, [track(1), track(2)], report(2, 3));
  const cached = app.kv.get('nativeLibraryCache');
  for (const kind of ['unavailable', 'missing report']) {
    assert.equal(await app.run('rescanNative()'), false, kind);
    assert.equal(app.run('state.tracks.length'), 2, kind);
    assert.equal(app.kv.get('nativeLibraryCache'), cached, kind);
    assert.match(app.run('state.nativeScanWarning'), /保留/);
    rejected = false;
  }
});

test('an old IndexedDB root cannot alone authorize media or falsely report zero skipped files', async () => {
  const cache = { root, tracks: [track(1)] };
  const untrusted = fixture({ kv: new Map([['nativeLibraryCache', cache]]), commands: { get_library_root: () => null } });
  await untrusted.run('setupTauriShell()');
  await untrusted.run('restoreNativeLibrary()');
  assert.equal(untrusted.run('state.tracks.length'), 0);
  assert.match(untrusted.run('state.nativeScanWarning'), /重新选择/);
  assert.ok(!untrusted.calls.some(({ command }) => command === 'scan_library'));

  const offline = fixture({ kv: new Map([['nativeLibraryCache', cache]]), commands: {
    scan_library: () => { throw new Error('offline'); }
  } });
  await offline.run('setupTauriShell()');
  await offline.run('restoreNativeLibrary()');
  await flush();
  assert.equal(offline.run('state.tracks.length'), 1);
  assert.equal(offline.run('state.scanReport.unsupported'), null);
  assert.match(offline.run('renderScanReport(); refs.reportBody.innerHTML'), /旧缓存未记录/);
  assert.match(offline.run('refs.reportBody.innerHTML'), /保留上次/);
});

test('missing album artist no longer merges different directories, but CD 1/2 and compilations still group', () => {
  const app = fixture();
  const records = [
    track(1, {album: 'Greatest Hits', artist: 'Alpha', albumArtist: '', dirPath: 'Alpha/Greatest Hits'}),
    track(2, {album: 'Greatest Hits', artist: 'Beta', albumArtist: '', dirPath: 'Beta/Greatest Hits'}),
    track(3, {album: 'Box', artist: 'C', albumArtist: '', dirPath: 'Box/CD2'}),
    track(4, {album: 'CD1', artist: 'D', albumArtist: '', dirPath: 'Box/CD1'}),
    track(5, {album: 'Mixed', artist: 'First', albumArtist: 'Various Artists', dirPath: 'Mix'}),
    track(6, {album: 'Mixed', artist: 'Second', albumArtist: '', dirPath: 'Mix'})
  ];
  seed(app, records);
  assert.equal(app.run('state.albums.filter(a => a.title === "Greatest Hits").length'), 2);
  assert.deepEqual(plain(app.run('state.albums.find(a => a.title === "Box").tracks.map(t => t.name)')), ['4.flac', '3.flac']);
  assert.equal(app.run('state.albums.find(a => a.title === "Mixed").tracks.length'), 2);
  assert.equal(app.run('state.artists.find(a => a.name === "Alpha").albumCount'), 1);
});

test('10,000 tracks are paged, move globally, and the whole ordered queue comes back paused', async () => {
  const entries = Array.from({ length: 10000 }, (_, index) => track(index));
  const original = fixture();
  await original.run('setupTauriShell()');
  seed(original, entries);
  const markup = original.run('state.view = "songs"; songTable(state.tracks, false)');
  assert.equal((markup.match(/class="song-row /g) || []).length, 150);
  assert.match(markup, /<button type="button" class="song-row/);
  const laterMarkup = original.run(`
    state.songPages.set(songPageKey(), requestedPage(pageRange(state.tracks.length, 0, SONG_PAGE_SIZE), "last"));
    songTable(state.tracks, false)
  `);
  assert.match(laterMarkup, /第 9901–10000 首/);
  assert.equal((laterMarkup.match(/class="song-row /g) || []).length, 100);
  await original.run('startPlayback(state.tracks, state.tracks[6499])');
  original.run('audio.currentTime = 42; moveQueueTrack(99, 100); saveResume(true)');
  assert.equal(original.run('state.queue.length'), 10000);
  assert.equal(original.run('state.queue[100].path'), '目录/99.flac');
  const drawer = original.run('openQueue(); refs.queueList.innerHTML');
  assert.equal((drawer.match(/class="q-item /g) || []).length, 100);
  assert.match(drawer, /第 6401–6500 首/);
  const compact = original.storage.get('liusheng.resume');
  assert.ok(compact.length < 512, 'localStorage cursor stays small');
  assert.equal(Array.from(original.kv.values()).find((value) => value.paths)?.paths.length, 10000);

  const restarted = fixture({ kv: original.kv, storage: original.storage });
  await restarted.run('setupTauriShell();'); // the same public IPC adapter after a fresh WebView startup
  seed(restarted, entries);
  assert.equal(await restarted.run('restoreResume()'), true);
  assert.equal(restarted.run('state.queue.length'), 10000);
  assert.equal(restarted.run('state.queue[100].path'), '目录/99.flac');
  assert.equal(restarted.run('currentTrack().path'), '目录/6499.flac');
  assert.equal(restarted.run('state.playing === false && standardSeek.position === 42'), true);
});

test('migrates the legacy cursor and stored portion of a queue without inventing missing entries', async () => {
  const storage = new Map([['liusheng.resume', JSON.stringify({ path: '目录/2.flac', position: 20, queue: ['目录/3.flac', '目录/2.flac'] })]]);
  const app = fixture({ storage });
  await app.run('setupTauriShell()');
  seed(app, [track(1), track(2), track(3)]);
  assert.equal(await app.run('restoreResume({allowLegacy: false})'), false);
  assert.equal(await app.run('restoreResume({allowLegacy: true})'), true);
  assert.equal(plain(app.run('readResume()')).version, 2);
  assert.deepEqual(plain(app.run('state.queue.map(t => t.path)')), ['目录/3.flac', '目录/2.flac']);
});

test('avatar lookups require opt-in and switching off stops pending and queued requests', async () => {
  const requests = [];
  const storage = new Map([['liusheng.prefs', '{"onlineArtistImages":true}']]);
  const app = fixture({ storage, fetch: (url, { signal }) => {
    requests.push({ url, signal });
    return new Promise((resolve, reject) => signal.addEventListener('abort', () => reject(new Error('aborted'))));
  } });
  await app.run('setupTauriShell()');
  app.run('restorePrefs(); bindUI()');
  seed(app, Array.from({ length: 10 }, (_, index) => track(index, { artist: `歌手 ${index}` })));
  const avatars = Array.from({ length: 10 }, (_, index) => {
    const element = new Element();
    element.dataset.artistName = `歌手 ${index}`;
    return element;
  });
  app.input('avatars', avatars);
  app.run(`state.view = 'artists'; refs.content.matches.set('.artist-avatar[data-artist-name]', avatars);
    loadArtistImages()`);
  assert.equal(requests.length, 0);
  app.run('refs.onlineArtistImagesToggle.checked = true; refs.onlineArtistImagesToggle.listeners.get("change")()');
  assert.equal(requests.length, 3);
  app.run('refs.onlineArtistImagesToggle.checked = false; refs.onlineArtistImagesToggle.listeners.get("change")()');
  await flush();
  assert.ok(requests.every(({ signal }) => signal.aborted));
  assert.equal(requests.length, 3);
  assert.equal(JSON.parse(storage.get('liusheng.prefs')).artistImagesOptIn, false);
});

test('exclusive IPC serializes superseded loads and only accepts confirmed seeks and current events', async () => {
  let finishFirst;
  let started;
  const firstStarted = new Promise((resolve) => { started = resolve; });
  let refuseSeek = true;
  const open = (args) => ({ loadId: args.loadId, duration: 180, currentTime: 13, outputRate: 48000, outputBits: 24 });
  const app = fixture({ commands: {
    exclusive_load: (args) => {
      if (args.path.endsWith('\\1.flac')) return new Promise((resolve) => {
        started();
        finishFirst = () => resolve(open(args));
      });
      return open(args);
    },
    exclusive_seek: ({ secs }) => {
      if (refuseSeek) throw new Error('not seekable');
      return secs - 0.25;
    }
  } });
  await app.run('setupTauriShell()');
  app.run('bindUI()');
  seed(app, [track(1), track(2)]);
  app.run('state.audioMode = "exclusive"');
  const first = app.run('startPlayback(state.tracks, state.tracks[0])');
  await firstStarted;
  const second = app.run('playQueueAt(1)');
  await flush();
  assert.equal(app.calls.filter((call) => call.command === 'exclusive_load').length, 1);
  finishFirst();
  assert.equal(await first, false);
  assert.equal(await second, true);
  const loads = app.calls.filter((call) => call.command === 'exclusive_load').map((call) => call.args.loadId);
  assert.equal(app.run('currentTrack().name'), '2.flac');
  assert.equal(app.run('playbackTime()'), 13);
  assert.equal(app.run('state.exclusiveLoadId'), loads[1]);
  await app.run('seekPlaybackTo(42)');
  assert.equal(app.run('playbackTime()'), 13);
  refuseSeek = false;
  await app.run('seekPlaybackTo(42)');
  assert.equal(app.run('playbackTime()'), 41.75);
  app.events.get('exclusive-error')({ payload: { loadId: loads[0], message: 'stale' } });
  assert.equal(app.run('state.playing'), true);
  app.events.get('exclusive-error')({ payload: { loadId: loads[1], message: 'disconnected' } });
  assert.equal(app.run('state.playing'), false);
});
