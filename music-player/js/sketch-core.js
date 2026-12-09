/* 专辑封面 → 淡墨和线稿（纯 canvas + 手写算法，无依赖、不联网） */

const SKETCH_SIZE = 400;
const IN_WORKER = typeof document === 'undefined';

const PAPER = '#f7f4ec';
const INK = '#181715';
const ACCENT = '#b2432f';

async function loadImage(url) {
  if (IN_WORKER) {
    const response = await fetch(url);
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    return createImageBitmap(await response.blob());
  }
  return new Promise((resolve, reject) => {
    const img = new Image();
    img.crossOrigin = 'anonymous';
    img.onload = () => resolve(img);
    img.onerror = reject;
    img.src = url;
  });
}

/* 主线程和 Worker 里都能建画布 */
function makeCanvas(width, height) {
  if (IN_WORKER) return new OffscreenCanvas(width, height);
  const canvas = document.createElement('canvas');
  canvas.width = width;
  canvas.height = height;
  return canvas;
}

function canvasToBlob(canvas) {
  if (canvas.convertToBlob) return canvas.convertToBlob({ type: 'image/png' });
  return new Promise((resolve) => canvas.toBlob(resolve, 'image/png'));
}

/* ---------- 滤波 ---------- */

/* 可分离盒式滤波 */
function boxFilter(src, w, h, r) {
  const out = new Float32Array(w * h);
  const tmp = new Float32Array(w * h);

  for (let y = 0; y < h; y++) {
    const row = y * w;
    let sum = 0;
    for (let x = -r; x <= r; x++) sum += src[row + Math.min(w - 1, Math.max(0, x))];
    for (let x = 0; x < w; x++) {
      tmp[row + x] = sum;
      sum += src[row + Math.min(w - 1, x + r + 1)] - src[row + Math.max(0, x - r)];
    }
  }

  for (let x = 0; x < w; x++) {
    let sum = 0;
    for (let y = -r; y <= r; y++) sum += tmp[Math.min(h - 1, Math.max(0, y)) * w + x];
    for (let y = 0; y < h; y++) {
      out[y * w + x] = sum;
      sum += tmp[Math.min(h - 1, y + r + 1) * w + x] - tmp[Math.max(0, y - r) * w + x];
    }
  }

  const norm = 1 / ((2 * r + 1) * (2 * r + 1));
  for (let i = 0; i < out.length; i++) out[i] *= norm;
  return out;
}

/* 引导滤波：保边平滑 */
function guidedFilter(I, p, w, h, r, eps) {
  const meanI = boxFilter(I, w, h, r);
  const meanP = boxFilter(p, w, h, r);
  const IP = new Float32Array(w * h);
  const II = new Float32Array(w * h);
  for (let i = 0; i < IP.length; i++) {
    IP[i] = I[i] * p[i];
    II[i] = I[i] * I[i];
  }
  const meanIP = boxFilter(IP, w, h, r);
  const meanII = boxFilter(II, w, h, r);

  const a = new Float32Array(w * h);
  const b = new Float32Array(w * h);
  for (let i = 0; i < a.length; i++) {
    const cov = meanIP[i] - meanI[i] * meanP[i];
    const varr = Math.max(0, meanII[i] - meanI[i] * meanI[i]);
    a[i] = cov / (varr + eps);
    b[i] = meanP[i] - a[i] * meanI[i];
  }
  const meanA = boxFilter(a, w, h, r);
  const meanB = boxFilter(b, w, h, r);

  const out = new Float32Array(w * h);
  for (let i = 0; i < out.length; i++) out[i] = meanA[i] * I[i] + meanB[i];
  return out;
}

function gaussianBlur(src, w, h, sigma) {
  if (sigma <= 0) return Float32Array.from(src);
  // 三次盒式滤波近似高斯，半径越大越接近，但耗时与半径无关
  const passes = sigma < 0.8 ? 1 : 3;
  const r = Math.max(1, Math.round(sigma * 0.75));
  let out = src;
  for (let i = 0; i < passes; i++) out = boxFilter(out, w, h, r);
  return out;
}

/* ---------- 形态学 / 连通域 ---------- */

function dilateMask(mask, w, h, iterations) {
  let cur = Uint8Array.from(mask);
  for (let it = 0; it < iterations; it++) {
    const next = new Uint8Array(w * h);
    for (let y = 0; y < h; y++) {
      for (let x = 0; x < w; x++) {
        if (!cur[y * w + x]) continue;
        for (let dy = -1; dy <= 1; dy++) {
          const yy = y + dy;
          if (yy < 0 || yy >= h) continue;
          for (let dx = -1; dx <= 1; dx++) {
            const xx = x + dx;
            if (xx < 0 || xx >= w) continue;
            next[yy * w + xx] = 1;
          }
        }
      }
    }
    cur = next;
  }
  return cur;
}

function connectedComponents(mask, w, h) {
  const labels = new Int32Array(w * h).fill(-1);
  const comps = [];
  const stack = new Int32Array(w * h);

  for (let start = 0; start < mask.length; start++) {
    if (!mask[start] || labels[start] >= 0) continue;
    const id = comps.length;
    const comp = { size: 0, minX: w, maxX: -1, minY: h, maxY: -1, sumX: 0, sumY: 0 };
    let top = 0;
    stack[top++] = start;
    labels[start] = id;

    while (top) {
      const i = stack[--top];
      const x = i % w;
      const y = (i / w) | 0;
      comp.size++;
      comp.sumX += x;
      comp.sumY += y;
      if (x < comp.minX) comp.minX = x;
      if (x > comp.maxX) comp.maxX = x;
      if (y < comp.minY) comp.minY = y;
      if (y > comp.maxY) comp.maxY = y;

      for (let dy = -1; dy <= 1; dy++) {
        const yy = y + dy;
        if (yy < 0 || yy >= h) continue;
        for (let dx = -1; dx <= 1; dx++) {
          const xx = x + dx;
          if (xx < 0 || xx >= w) continue;
          const j = yy * w + xx;
          if (mask[j] && labels[j] < 0) {
            labels[j] = id;
            stack[top++] = j;
          }
        }
      }
    }
    comps.push(comp);
  }
  return { labels, comps };
}

function filterSmallComponents(mask, w, h, minArea) {
  const { labels, comps } = connectedComponents(mask, w, h);
  const out = new Uint8Array(w * h);
  for (let i = 0; i < mask.length; i++) {
    if (mask[i] && labels[i] >= 0 && comps[labels[i]].size >= minArea) out[i] = 1;
  }
  return out;
}

/* ---------- 彩色 Canny ---------- */

function colorCannyNMS(channels, w, h, sigma, low, high) {
  const n = channels.length;
  const mags = channels.map((ch) => {
    const s = gaussianBlur(ch, w, h, sigma);
    const gx = new Float32Array(w * h);
    const gy = new Float32Array(w * h);
    const at = (x, y) => s[Math.min(h - 1, Math.max(0, y)) * w + Math.min(w - 1, Math.max(0, x))];

    for (let y = 0; y < h; y++) {
      for (let x = 0; x < w; x++) {
        const i = y * w + x;
        gx[i] = ((at(x + 1, y - 1) + 2 * at(x + 1, y) + at(x + 1, y + 1))
          - (at(x - 1, y - 1) + 2 * at(x - 1, y) + at(x - 1, y + 1))) * 0.25;
        gy[i] = ((at(x - 1, y + 1) + 2 * at(x, y + 1) + at(x + 1, y + 1))
          - (at(x - 1, y - 1) + 2 * at(x, y - 1) + at(x + 1, y - 1))) * 0.25;
      }
    }
    const mag = new Float32Array(w * h);
    for (let i = 0; i < mag.length; i++) mag[i] = Math.hypot(gx[i], gy[i]);
    return { mag, gx, gy };
  });

  const mag = new Float32Array(w * h);
  const gx = new Float32Array(w * h);
  const gy = new Float32Array(w * h);
  for (let i = 0; i < mag.length; i++) {
    let best = 0;
    for (let c = 1; c < n; c++) if (mags[c].mag[i] > mags[best].mag[i]) best = c;
    mag[i] = mags[best].mag[i];
    gx[i] = mags[best].gx[i];
    gy[i] = mags[best].gy[i];
  }

  const nms = new Float32Array(w * h);
  for (let y = 1; y < h - 1; y++) {
    for (let x = 1; x < w - 1; x++) {
      const i = y * w + x;
      const m = mag[i];
      if (m === 0) continue;
      let ang = (Math.atan2(gy[i], gx[i]) * 180) / Math.PI;
      if (ang < 0) ang += 180;
      let a;
      let b;
      if (ang < 22.5 || ang >= 157.5) { a = mag[i + 1]; b = mag[i - 1]; }
      else if (ang < 67.5) { a = mag[i + w + 1]; b = mag[i - w - 1]; }
      else if (ang < 112.5) { a = mag[i + w]; b = mag[i - w]; }
      else { a = mag[i + w - 1]; b = mag[i - w + 1]; }
      if (m >= a && m >= b) nms[i] = m;
    }
  }

  const out = new Uint8Array(w * h);
  const weak = new Uint8Array(w * h);
  const stack = new Int32Array(w * h);
  let top = 0;
  for (let i = 0; i < nms.length; i++) {
    if (nms[i] >= high) { out[i] = 1; stack[top++] = i; }
    else if (nms[i] >= low) weak[i] = 1;
  }
  while (top) {
    const i = stack[--top];
    const x = i % w;
    const y = (i / w) | 0;
    for (let dy = -1; dy <= 1; dy++) {
      const yy = y + dy;
      if (yy < 0 || yy >= h) continue;
      for (let dx = -1; dx <= 1; dx++) {
        const xx = x + dx;
        if (xx < 0 || xx >= w) continue;
        const j = yy * w + xx;
        if (weak[j] && !out[j]) { out[j] = 1; stack[top++] = j; }
      }
    }
  }
  return { edges: out, mag };
}

/* ---------- 骨架修剪与路径追踪 ---------- */

function pruneSkeletonSpurs(skel, w, h, maxSpurLen) {
  const pixels = new Set();
  for (let i = 0; i < skel.length; i++) if (skel[i]) pixels.add(i);

  const nbrs = (i) => {
    const out = [];
    const x = i % w;
    const y = (i / w) | 0;
    for (let dy = -1; dy <= 1; dy++) {
      const yy = y + dy;
      if (yy < 0 || yy >= h) continue;
      for (let dx = -1; dx <= 1; dx++) {
        const xx = x + dx;
        if (xx < 0 || xx >= w || (dx === 0 && dy === 0)) continue;
        const j = yy * w + xx;
        if (pixels.has(j)) out.push(j);
      }
    }
    return out;
  };

  let changed = true;
  while (changed) {
    changed = false;
    const endpoints = [...pixels].filter((i) => nbrs(i).length === 1);
    for (const ep of endpoints) {
      if (!pixels.has(ep)) continue;
      const branch = [ep];
      let cur = ep;
      let prev = -1;
      let hitJunction = false;
      while (branch.length <= maxSpurLen) {
        const ns = nbrs(cur).filter((n) => n !== prev);
        if (!ns.length) break;
        if (ns.length > 1 || nbrs(ns[0]).length > 2) { hitJunction = true; break; }
        branch.push(ns[0]);
        prev = cur;
        cur = ns[0];
      }
      if (hitJunction && branch.length <= maxSpurLen) {
        for (const p of branch) pixels.delete(p);
        changed = true;
      }
    }
  }

  const out = new Uint8Array(w * h);
  for (const i of pixels) out[i] = 1;
  return out;
}

function traceSkeleton(skel, w, h) {
  const pixels = new Set();
  for (let i = 0; i < skel.length; i++) if (skel[i]) pixels.add(i);

  const adj = new Map();
  for (const i of pixels) {
    const list = [];
    const x = i % w;
    const y = (i / w) | 0;
    for (let dy = -1; dy <= 1; dy++) {
      const yy = y + dy;
      if (yy < 0 || yy >= h) continue;
      for (let dx = -1; dx <= 1; dx++) {
        const xx = x + dx;
        if (xx < 0 || xx >= w || (dx === 0 && dy === 0)) continue;
        const j = yy * w + xx;
        if (pixels.has(j)) list.push(j);
      }
    }
    adj.set(i, list);
  }

  const used = new Set();
  const N = w * h;
  const ekey = (a, b) => (a < b ? a * N + b : b * N + a);
  const paths = [];

  const ordered = [
    ...[...pixels].filter((i) => adj.get(i).length === 1),
    ...[...pixels].filter((i) => adj.get(i).length > 2),
    ...pixels
  ];

  for (const start of ordered) {
    for (const next of adj.get(start)) {
      if (used.has(ekey(start, next))) continue;
      used.add(ekey(start, next));
      const chain = [start, next];
      let cur = next;
      let closed = false;

      for (let guard = 0; guard < pixels.size * 2; guard++) {
        if (cur === start && chain.length > 3) { closed = true; break; }

        const cands = (adj.get(cur) || []).filter((n) => !used.has(ekey(cur, n)));
        if (!cands.length) {
          if ((adj.get(cur) || []).includes(start) && chain.length >= 3) {
            used.add(ekey(cur, start));
            closed = true;
          }
          break;
        }

        let best = null;
        if (cands.length === 1) {
          best = cands[0];
        } else {
          const ref = chain[Math.max(0, chain.length - 6)];
          const rx = ref % w;
          const ry = (ref / w) | 0;
          const cx = cur % w;
          const cy = (cur / w) | 0;
          const vx = cx - rx;
          const vy = cy - ry;
          const norm = Math.hypot(vx, vy) || 1;
          let bestDot = 0.35;
          for (const cand of cands) {
            const dx = (cand % w) - cx;
            const dy = ((cand / w) | 0) - cy;
            const dn = Math.hypot(dx, dy) || 1;
            const dot = (dx * vx + dy * vy) / (dn * norm);
            if (dot > bestDot) { bestDot = dot; best = cand; }
          }
        }
        if (best === null) break;

        used.add(ekey(cur, best));
        if (best === start) { closed = true; break; }
        chain.push(best);
        cur = best;
      }

      paths.push({ pts: chain.map((i) => [i % w, (i / w) | 0]), closed });
    }
  }
  return paths;
}

/* ---------- 几何简化 ---------- */

function polylineLength(pts, closed) {
  let total = 0;
  for (let i = 1; i < pts.length; i++) {
    total += Math.hypot(pts[i][0] - pts[i - 1][0], pts[i][1] - pts[i - 1][1]);
  }
  if (closed && pts.length > 1) {
    total += Math.hypot(pts[0][0] - pts[pts.length - 1][0], pts[0][1] - pts[pts.length - 1][1]);
  }
  return total;
}

function rdpOpen(pts, eps) {
  if (pts.length <= 2) return pts;
  const [ax, ay] = pts[0];
  const [bx, by] = pts[pts.length - 1];
  const dx = bx - ax;
  const dy = by - ay;
  const len = Math.hypot(dx, dy);
  let idx = -1;
  let maxD = eps;
  for (let i = 1; i < pts.length - 1; i++) {
    const d = len < 1e-9
      ? Math.hypot(pts[i][0] - ax, pts[i][1] - ay)
      : Math.abs(dy * (pts[i][0] - ax) - dx * (pts[i][1] - ay)) / len;
    if (d > maxD) { maxD = d; idx = i; }
  }
  if (idx < 0) return [pts[0], pts[pts.length - 1]];
  const left = rdpOpen(pts.slice(0, idx + 1), eps);
  const right = rdpOpen(pts.slice(idx), eps);
  return left.slice(0, -1).concat(right);
}

function simplifyRDP(pts, eps, closed) {
  if (pts.length <= 3) return pts;
  if (!closed) return rdpOpen(pts, eps);
  let split = 0;
  let best = -1;
  for (let i = 0; i < pts.length; i++) {
    const d = Math.hypot(pts[i][0] - pts[0][0], pts[i][1] - pts[0][1]);
    if (d > best) { best = d; split = i; }
  }
  if (split === 0 || split === pts.length - 1) split = pts.length >> 1;
  const p1 = rdpOpen(pts.slice(0, split + 1), eps);
  const p2 = rdpOpen(pts.slice(split).concat([pts[0]]), eps);
  const merged = p1.slice(0, -1).concat(p2.slice(0, -1));
  return merged.length >= 3 ? merged : pts.slice(0, 3);
}

function chaikin(pts, iters, closed) {
  if (pts.length < 3 || iters <= 0) return pts;
  let cur = pts;
  for (let it = 0; it < iters; it++) {
    const next = [];
    const n = cur.length;
    if (closed) {
      for (let i = 0; i < n; i++) {
        const a = cur[i];
        const b = cur[(i + 1) % n];
        next.push([0.75 * a[0] + 0.25 * b[0], 0.75 * a[1] + 0.25 * b[1]]);
        next.push([0.25 * a[0] + 0.75 * b[0], 0.25 * a[1] + 0.75 * b[1]]);
      }
    } else {
      next.push(cur[0]);
      for (let i = 0; i < n - 1; i++) {
        const a = cur[i];
        const b = cur[i + 1];
        next.push([0.75 * a[0] + 0.25 * b[0], 0.75 * a[1] + 0.25 * b[1]]);
        next.push([0.25 * a[0] + 0.75 * b[0], 0.25 * a[1] + 0.75 * b[1]]);
      }
      next.push(cur[n - 1]);
    }
    cur = next;
  }
  return cur;
}

function hasDistinctContours(edges, coarseEdges, tone, width, height) {
  const tiles = new Uint32Array(36);
  let fineCount = 0;
  let coarseCount = 0;
  let deepShadowCount = 0;
  for (let y = 0; y < height; y++) {
    const row = Math.floor(y * 6 / height) * 6;
    for (let x = 0; x < width; x++) {
      const index = y * width + x;
      fineCount += edges[index];
      coarseCount += coarseEdges[index];
      if (tone[index] < 0.13) deepShadowCount++;
      tiles[row + Math.floor(x * 6 / width)] += edges[index];
    }
  }

  const pixels = width * height;
  const crowdedTiles = tiles.filter((count) => count > pixels / 36 * 0.095).length;
  const coarseFraction = coarseCount / Math.max(1, fineCount);
  const hasStrongSilhouette = deepShadowCount > pixels * 0.22;
  const distributedTexture = crowdedTiles >= 16 && coarseFraction > 0.60 && !hasStrongSilhouette;
  return fineCount > pixels * 0.006 && coarseFraction > 0.32 && crowdedTiles < 26 && !distributedTexture;
}

function drawInkStroke(context, stroke) {
  const { pts: path, closed, width, alpha } = stroke;
  const pts = [path[0]];
  const segments = closed ? path.length : path.length - 1;
  for (let index = 0; index < segments; index++) {
    const start = path[index];
    const end = path[(index + 1) % path.length];
    const dx = end[0] - start[0];
    const dy = end[1] - start[1];
    const steps = Math.ceil(Math.hypot(dx, dy) / 4);
    const limit = closed && index === segments - 1 ? steps - 1 : steps;
    for (let step = 1; step <= limit; step++) {
      pts.push([start[0] + dx * step / steps, start[1] + dy * step / steps]);
    }
  }
  const distance = [0];
  for (let index = 1; index < pts.length; index++) {
    const previous = pts[index - 1];
    distance.push(distance[index - 1] + Math.hypot(pts[index][0] - previous[0], pts[index][1] - previous[1]));
  }
  if (pts.length < 2) return;
  const total = distance[distance.length - 1];
  const last = pts[pts.length - 1];
  const perimeter = total + Math.hypot(pts[0][0] - last[0], pts[0][1] - last[1]);
  const pressureFrequency = closed ? 2 * Math.PI * Math.max(1, Math.round(perimeter / 112)) / perimeter : 0.056;
  const phase = (pts[0][0] + pts[0][1]) * 0.08;
  const sides = [[], []];
  for (let index = 0; index < pts.length; index++) {
    const point = pts[index];
    const before = pts[index === 0 && closed ? pts.length - 1 : Math.max(0, index - 1)];
    const after = pts[index === pts.length - 1 && closed ? 0 : Math.min(pts.length - 1, index + 1)];
    const dx = after[0] - before[0];
    const dy = after[1] - before[1];
    const tangentLength = Math.hypot(dx, dy) || 1;
    const pressure = 0.92 + 0.24 * Math.sin(distance[index] * pressureFrequency + phase);
    const taper = closed ? 1 : 0.22 + 0.78 * Math.min(1, Math.min(distance[index], total - distance[index]) / 11);
    const radius = width * pressure * taper / (2 * tangentLength);
    sides[0].push([point[0] - dy * radius, point[1] + dx * radius]);
    sides[1].push([point[0] + dy * radius, point[1] - dx * radius]);
  }

  context.globalAlpha = alpha;
  context.beginPath();
  const trace = (points, reverse) => {
    const first = points[reverse ? points.length - 1 : 0];
    if (!reverse || closed) context.moveTo(first[0], first[1]);
    else context.lineTo(first[0], first[1]);
    for (let index = 1; index < points.length; index++) {
      const point = points[reverse ? points.length - 1 - index : index];
      context.lineTo(point[0], point[1]);
    }
    if (closed) context.closePath();
  };
  trace(sides[0], false);
  trace(sides[1], true);
  if (!closed) context.closePath();
  context.fill('evenodd');
}

/* ---------- 主流程 ---------- */

async function sketchCoverBlob(url, options) {
  if (!url) return null;

  const opt = Object.assign({
    size: SKETCH_SIZE,
    accents: true,
    paper: PAPER,
    ink: INK,
    accent: ACCENT
  }, options || {});

  const img = await loadImage(url);
  const S = opt.size;
  const w = S;
  const h = S;

  const work = makeCanvas(w, h);
  work.width = w;
  work.height = h;
  const wctx = work.getContext('2d', { willReadFrequently: true });
  wctx.fillStyle = '#ffffff';
  wctx.fillRect(0, 0, w, h);
  wctx.drawImage(img, 0, 0, w, h);

  const data = wctx.getImageData(0, 0, w, h).data;
  const R = new Float32Array(w * h);
  const G = new Float32Array(w * h);
  const B = new Float32Array(w * h);
  for (let i = 0, p = 0; i < R.length; i++, p += 4) {
    R[i] = data[p] / 255;
    G[i] = data[p + 1] / 255;
    B[i] = data[p + 2] / 255;
  }

  // 1. 角落印章：高饱和红块，用周围中值色盖掉
  const sat = new Float32Array(w * h);
  const redMask = new Uint8Array(w * h);
  for (let i = 0; i < sat.length; i++) {
    const mx = Math.max(R[i], G[i], B[i]);
    const mn = Math.min(R[i], G[i], B[i]);
    sat[i] = mx > 1e-6 ? (mx - mn) / (mx + 1e-6) : 0;
    if (sat[i] > 0.55 && R[i] - Math.max(G[i], B[i]) > 0.22) redMask[i] = 1;
  }

  const redComps = connectedComponents(redMask, w, h);
  const stampMask = new Uint8Array(w * h);
  const stampIds = new Uint8Array(redComps.comps.length);
  for (let id = 0; id < redComps.comps.length; id++) {
    const c = redComps.comps[id];
    if (c.size < 8 || c.maxX - c.minX > 0.12 * w || c.maxY - c.minY > 0.08 * h) continue;
    const cy = c.sumY / c.size;
    const cx = c.sumX / c.size;
    const inCorner = (cy < 0.12 * h && (cx < 0.4 * w || cx > 0.6 * w))
      || (cy > 0.85 * h && (cx < 0.3 * w || cx > 0.75 * w));
    if (inCorner) stampIds[id] = 1;
  }
  for (let i = 0; i < stampMask.length; i++) {
    const id = redComps.labels[i];
    if (id >= 0 && stampIds[id]) stampMask[i] = 1;
  }

  const cleanR = Float32Array.from(R);
  const cleanG = Float32Array.from(G);
  const cleanB = Float32Array.from(B);
  if (stampMask.some((v) => v)) {
    const ring = dilateMask(stampMask, w, h, 6);
    const ringOnly = new Uint8Array(w * h);
    for (let i = 0; i < ring.length; i++) ringOnly[i] = ring[i] && !stampMask[i] ? 1 : 0;

    const stampComps = connectedComponents(stampMask, w, h);
    for (let id = 0; id < stampComps.comps.length; id++) {
      const c = stampComps.comps[id];
      const y0 = Math.max(0, c.minY - 8);
      const y1 = Math.min(h, c.maxY + 9);
      const x0 = Math.max(0, c.minX - 8);
      const x1 = Math.min(w, c.maxX + 9);

      const vals = [[], [], []];
      for (let y = y0; y < y1; y++) {
        for (let x = x0; x < x1; x++) {
          const i = y * w + x;
          if (!ringOnly[i]) continue;
          vals[0].push(cleanR[i]);
          vals[1].push(cleanG[i]);
          vals[2].push(cleanB[i]);
        }
      }
      if (!vals[0].length) continue;
      const median = (arr) => {
        arr.sort((a, b) => a - b);
        return arr[arr.length >> 1];
      };
      const fr = median(vals[0]);
      const fg = median(vals[1]);
      const fb = median(vals[2]);

      for (let y = y0; y < y1; y++) {
        for (let x = x0; x < x1; x++) {
          const i = y * w + x;
          if (stampComps.labels[i] !== id) continue;
          cleanR[i] = fr;
          cleanG[i] = fg;
          cleanB[i] = fb;
        }
      }
    }
  }

  const lum = new Float32Array(w * h);
  for (let i = 0; i < lum.length; i++) lum[i] = 0.299 * cleanR[i] + 0.587 * cleanG[i] + 0.114 * cleanB[i];

  const filtered = [cleanR, cleanG, cleanB].map((channel) =>
    guidedFilter(channel, channel, w, h, 3, 0.010));
  const tone = boxFilter(guidedFilter(lum, lum, w, h, 5, 0.012), w, h, 1);
  const sortedTone = Float32Array.from(tone).sort();
  const shadow = Math.min(0.24, sortedTone[Math.floor(tone.length * 0.03)]);
  const highlight = sortedTone[Math.floor(tone.length * 0.97)];
  const tonalRange = Math.max(0.24, highlight - shadow);
  const sensitivity = Math.min(1, 0.55 + tonalRange * 0.55);
  const { edges, mag } = colorCannyNMS(filtered, w, h, 0.7, 0.022 * sensitivity, 0.057 * sensitivity);
  const coarse = colorCannyNMS([tone], w, h, 1.4, 0.020 * sensitivity, 0.047 * sensitivity);
  const coarseHalo = dilateMask(coarse.edges, w, h, 3);
  const stampHalo = dilateMask(stampMask, w, h, 2);

  for (let y = 0; y < h; y++) {
    for (let x = 0; x < w; x++) {
      const index = y * w + x;
      if (x < 2 || y < 2 || x >= w - 2 || y >= h - 2 || stampHalo[index]) edges[index] = 0;
    }
  }

  const scale = S / SKETCH_SIZE;
  const lineArt = hasDistinctContours(edges, coarse.edges, tone, w, h);
  const contourShading = lineArt ? boxFilter(coarseHalo, w, h, Math.max(1, Math.round(8 * scale))) : null;
  const edgeDensity = boxFilter(edges, w, h, Math.max(1, Math.round(13 * scale)));
  const cleanEdges = filterSmallComponents(edges, w, h, Math.max(4, Math.round(8 * scale)));
  const rawPaths = traceSkeleton(pruneSkeletonSpurs(cleanEdges, w, h, Math.round(4 * scale)), w, h);
  const strokes = [];
  for (const { pts, closed } of rawPaths) {
    const length = polylineLength(pts, closed) / scale;
    if (length < 8) continue;

    let coarseHits = 0;
    let strength = 0;
    let density = 0;
    for (const [x, y] of pts) {
      const index = y * w + x;
      coarseHits += coarseHalo[index];
      strength += mag[index];
      density += edgeDensity[index];
    }
    const meanStrength = strength / (pts.length * sensitivity);
    const structure = coarseHits / pts.length * Math.min(1, length / 55);
    const contrast = Math.min(1, meanStrength / 0.14);
    const emphasis = 0.57 * structure + 0.43 * contrast;
    const texture = Math.min(1, Math.max(0, (density / pts.length - 0.045) / 0.09));
    const weight = 1 - 0.52 * texture * (1 - 0.60 * structure);
    const detail = Math.min(1, length / 19) * (0.58 * contrast + 0.42 * coarseHits / pts.length);
    if (lineArt && detail < 0.18 + 0.32 * texture * (1 - structure)) continue;
    const simple = simplifyRDP(pts, Math.max(0.6, (lineArt ? 1.1 : 1.35) * scale), closed);
    if (simple.length >= (closed ? 3 : 2)) {
      strokes.push({
        pts: chaikin(simple, lineArt ? 2 : 1, closed), closed, emphasis,
        width: (lineArt ? 0.66 + 3.6 * emphasis ** 1.55 : 0.8 + 1.65 * emphasis)
          * scale * (0.7 + 0.3 * weight),
        alpha: lineArt ? (0.40 + 0.60 * emphasis) * weight : (0.16 + 0.74 * emphasis) * weight
      });
    }
  }

  const out = makeCanvas(S, S);
  out.width = S;
  out.height = S;
  const ctx = out.getContext('2d');
  ctx.fillStyle = opt.paper;
  ctx.fillRect(0, 0, S, S);
  const readColor = (color) => {
    wctx.fillStyle = '#000';
    wctx.fillStyle = color;
    wctx.fillRect(0, 0, 1, 1);
    return wctx.getImageData(0, 0, 1, 1).data;
  };
  const ink = readColor(opt.ink);
  const accent = readColor(opt.accent);
  const wash = wctx.createImageData(w, h);
  const redAccents = opt.accents ? boxFilter(Float32Array.from(filtered[0], (red, index) =>
    Math.max(0, red - Math.max(filtered[1][index], filtered[2][index]))), w, h, 2) : null;

  for (let index = 0, pixel = 0; index < tone.length; index++, pixel += 4) {
    const darkness = Math.min(1, Math.max(0, (highlight - tone[index]) / tonalRange));
    const band = darkness * 4;
    const fraction = band - Math.floor(band);
    const stepped = (Math.floor(band) + fraction * fraction * (3 - 2 * fraction)) / 4;
    const redStrength = redAccents ? Math.min(1, Math.max(0, (redAccents[index] - 0.10) / 0.24)) : 0;
    const accentWeight = (lineArt ? 0.85 : 0.46) * redStrength * redStrength * (3 - 2 * redStrength);
    const shade = lineArt ? stepped ** 2 * (0.10 + 0.22 * contourShading[index]) + 0.21 * accentWeight
      : 0.53 * (0.55 * stepped + 0.45 * darkness);
    for (let channel = 0; channel < 3; channel++) {
      wash.data[pixel + channel] = ink[channel] + (accent[channel] - ink[channel]) * accentWeight;
    }
    wash.data[pixel + 3] = 255 * shade;
  }
  wctx.putImageData(wash, 0, 0);
  ctx.drawImage(work, 0, 0);

  ctx.strokeStyle = opt.ink;
  ctx.fillStyle = opt.ink;
  ctx.lineCap = 'round';
  ctx.lineJoin = 'round';
  strokes.sort((first, second) => first.emphasis - second.emphasis);
  for (const stroke of strokes) {
    if (lineArt) {
      drawInkStroke(ctx, stroke);
      continue;
    }
    ctx.globalAlpha = stroke.alpha;
    ctx.lineWidth = stroke.width;
    ctx.beginPath();
    ctx.moveTo(stroke.pts[0][0], stroke.pts[0][1]);
    for (let i = 1; i < stroke.pts.length; i++) ctx.lineTo(stroke.pts[i][0], stroke.pts[i][1]);
    if (stroke.closed) ctx.closePath();
    ctx.stroke();
  }

  return canvasToBlob(out);
}
