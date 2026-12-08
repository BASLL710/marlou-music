/* 简笔画入口：优先丢给 Worker 在后台生成，浏览器不支持时退回主线程。
   算法本体在 sketch-core.js，和 Worker 共用同一份代码。 */

const SKETCH_BASE = (document.currentScript && document.currentScript.src) || location.href;
const sketchCache = new Map();

let sketchWorker = null;
let sketchWorkerBroken = false;
let sketchJobId = 0;
const sketchJobs = new Map();

function canUseWorker() {
  return !sketchWorkerBroken
    && typeof Worker !== 'undefined'
    && typeof OffscreenCanvas !== 'undefined'
    && typeof createImageBitmap !== 'undefined';
}

function getSketchWorker() {
  if (sketchWorker || !canUseWorker()) return sketchWorker;
  try {
    const workerURL = new URL('sketch-worker.js', SKETCH_BASE);
    workerURL.search = new URL(SKETCH_BASE).search;
    sketchWorker = new Worker(workerURL);
    sketchWorker.onmessage = (event) => {
      const job = sketchJobs.get(event.data.id);
      if (!job) return;
      sketchJobs.delete(event.data.id);
      if (event.data.error) job.reject(new Error(event.data.error));
      else job.resolve(event.data.blob);
    };
    sketchWorker.onerror = () => {
      // Worker 起不来就永久退回主线程，不让整个功能挂掉
      sketchWorkerBroken = true;
      sketchWorker = null;
      for (const job of sketchJobs.values()) job.reject(new Error('worker failed'));
      sketchJobs.clear();
    };
  } catch (_) {
    sketchWorkerBroken = true;
    sketchWorker = null;
  }
  return sketchWorker;
}

function runInWorker(url, size) {
  return new Promise((resolve, reject) => {
    const worker = getSketchWorker();
    if (!worker) {
      reject(new Error('no worker'));
      return;
    }
    const id = ++sketchJobId;
    sketchJobs.set(id, { resolve, reject });
    worker.postMessage({ id, url, size });
  });
}

async function generateSketch(url) {
  if (canUseWorker()) {
    try {
      return await runInWorker(url);
    } catch (_) {
      // 落到主线程
    }
  }
  return sketchCoverBlob(url);
}

/* 返回可以直接塞进 <img src> 的地址 */
function sketchCover(url) {
  if (!url) return Promise.resolve(null);
  if (sketchCache.has(url)) return sketchCache.get(url);

  const promise = generateSketch(url)
    .then((blob) => (blob ? URL.createObjectURL(blob) : null))
    .catch(() => null);

  sketchCache.set(url, promise);
  return promise;
}
