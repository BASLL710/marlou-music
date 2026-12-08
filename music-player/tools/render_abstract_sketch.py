"""Algorithmic Abstract Minimalist Line-Art & SVG Vector Renderer.

Converts raster photographs into abstract minimalist line drawings (简笔画)
using purely deterministic image-processing and computational-geometry
algorithms (no AI image-generation models):

1. Corner Typography/Stamp Suppression (marginal high-saturation filter)
2. Edge-Preserving Guided Filter (removes rivets, grass, halftone grain)
3. Di Zenzo Multi-Channel Color Canny (Sobel + Directional NMS + Hysteresis)
4. Low-Key Dark Silhouette Separation (Multi-Otsu + corner-shadow filtering
   for subtle ink-wash grounding on dark silhouettes)
5. Spur Pruning + Tangent-Continuous Graph Path Linking
6. Ramer-Douglas-Peucker (RDP) Geometric Abstraction + Chaikin B-Spline Smoothing
7. Dual Output: True SVG Vector (<path>) + Calligraphic Anti-Aliased PNG Render
"""

from __future__ import annotations

import argparse
from collections import deque
from dataclasses import dataclass
from pathlib import Path
from typing import Dict, List, Set, Tuple

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.collections import LineCollection
from matplotlib.patches import PathPatch
from matplotlib.path import Path as MplPath
import numpy as np
from PIL import Image


Point = Tuple[float, float]
Polyline = List[Point]


@dataclass
class RenderConfig:
    work_size: int = 600
    output_size: int = 1200
    spur_prune_len: int = 14
    rdp_epsilon: float = 2.8
    chaikin_iters: int = 3
    extract_red_accents: bool = True
    paper_color: str = "#F7F4EC"
    ink_color: str = "#181715"
    accent_color: str = "#B2432F"


# ---------------------------------------------------------------------------
# 1. Separable Filtering & Edge-Preserving Guided Filter (Pure NumPy)
# ---------------------------------------------------------------------------

def box_filter(img: np.ndarray, r: int) -> np.ndarray:
    h, w = img.shape
    padded = np.pad(img, ((r, r), (r, r)), mode="edge")
    cs = np.cumsum(padded, axis=1, dtype=np.float64)
    horiz = np.empty((h + 2 * r, w), dtype=np.float64)
    horiz[:, 0] = cs[:, 2 * r]
    horiz[:, 1:] = cs[:, 2 * r + 1 :] - cs[:, : w - 1]
    cs2 = np.cumsum(horiz, axis=0, dtype=np.float64)
    out = np.empty((h, w), dtype=np.float64)
    out[0, :] = cs2[2 * r, :]
    out[1:, :] = cs2[2 * r + 1 :, :] - cs2[: h - 1, :]
    return out / float((2 * r + 1) ** 2)


def guided_filter(I: np.ndarray, p: np.ndarray, r: int, eps: float) -> np.ndarray:
    mean_I = box_filter(I, r)
    mean_p = box_filter(p, r)
    mean_Ip = box_filter(I * p, r)
    cov_Ip = mean_Ip - mean_I * mean_p
    mean_II = box_filter(I * I, r)
    var_I = np.maximum(mean_II - mean_I * mean_I, 0.0)
    a = cov_Ip / (var_I + eps)
    b = mean_p - a * mean_I
    return box_filter(a, r) * I + box_filter(b, r)


def gaussian_kernel_1d(sigma: float) -> np.ndarray:
    radius = max(1, int(np.ceil(3.0 * sigma)))
    x = np.arange(-radius, radius + 1, dtype=np.float64)
    k = np.exp(-0.5 * (x / sigma) ** 2)
    return k / k.sum()


def gaussian_blur(img: np.ndarray, sigma: float) -> np.ndarray:
    if sigma <= 0.0:
        return img.copy()
    k = gaussian_kernel_1d(sigma)
    r = len(k) // 2
    pad_x = np.pad(img, ((0, 0), (r, r)), mode="edge")
    temp = np.apply_along_axis(lambda row: np.convolve(row, k, mode="valid"), 1, pad_x)
    pad_y = np.pad(temp, ((r, r), (0, 0)), mode="edge")
    return np.apply_along_axis(lambda col: np.convolve(col, k, mode="valid"), 0, pad_y)


# ---------------------------------------------------------------------------
# 2. Multi-Channel Di Zenzo Color Canny (Directional NMS + Hysteresis)
# ---------------------------------------------------------------------------

def color_canny_nms(
    channels: List[np.ndarray],
    sigma: float,
    low: float,
    high: float,
) -> Tuple[np.ndarray, np.ndarray]:
    """Multi-channel Sobel gradient + directional Non-Maximum Suppression + Hysteresis."""
    mags, gxs, gys = [], [], []
    for ch in channels:
        s = gaussian_blur(ch, sigma)
        p = np.pad(s, 1, mode="edge")
        gx = (
            (p[:-2, 2:] + 2.0 * p[1:-1, 2:] + p[2:, 2:])
            - (p[:-2, :-2] + 2.0 * p[1:-1, :-2] + p[2:, :-2])
        ) * 0.25
        gy = (
            (p[2:, :-2] + 2.0 * p[2:, 1:-1] + p[2:, 2:])
            - (p[:-2, :-2] + 2.0 * p[:-2, 1:-1] + p[:-2, 2:])
        ) * 0.25
        mags.append(np.hypot(gx, gy))
        gxs.append(gx)
        gys.append(gy)

    stack_mag = np.stack(mags, axis=0)
    idx = np.argmax(stack_mag, axis=0)
    mag = np.take_along_axis(stack_mag, idx[None, :, :], axis=0)[0]
    gx = np.take_along_axis(np.stack(gxs, axis=0), idx[None, :, :], axis=0)[0]
    gy = np.take_along_axis(np.stack(gys, axis=0), idx[None, :, :], axis=0)[0]
    ang = np.degrees(np.arctan2(gy, gx)) % 180.0

    m = mag[1:-1, 1:-1]
    a = ang[1:-1, 1:-1]
    keep = (
        (((a < 22.5) | (a >= 157.5)) & (m >= mag[1:-1, 2:]) & (m >= mag[1:-1, :-2]))
        | (((a >= 22.5) & (a < 67.5)) & (m >= mag[2:, 2:]) & (m >= mag[:-2, :-2]))
        | (((a >= 67.5) & (a < 112.5)) & (m >= mag[2:, 1:-1]) & (m >= mag[:-2, 1:-1]))
        | (((a >= 112.5) & (a < 157.5)) & (m >= mag[2:, :-2]) & (m >= mag[:-2, 2:]))
    )
    nms = np.zeros_like(mag)
    nms[1:-1, 1:-1] = np.where(keep, m, 0.0)

    strong = nms >= high
    weak = (nms >= low) & (~strong)
    out = strong.copy()
    h, w = mag.shape
    q = deque(zip(*map(lambda arr: arr.tolist(), np.nonzero(strong))))
    while q:
        y, x = q.popleft()
        for dy in (-1, 0, 1):
            for dx in (-1, 0, 1):
                if dy == 0 and dx == 0:
                    continue
                ny, nx = y + dy, x + dx
                if 0 <= ny < h and 0 <= nx < w and weak[ny, nx] and not out[ny, nx]:
                    out[ny, nx] = True
                    q.append((ny, nx))
    return out, mag


# ---------------------------------------------------------------------------
# 3. Thresholding, Morphology & Connected Components
# ---------------------------------------------------------------------------

def multi_otsu_3(img: np.ndarray) -> Tuple[float, float]:
    nbins = 128
    hist, bin_edges = np.histogram(np.clip(img, 0.0, 1.0), bins=nbins, range=(0.0, 1.0))
    prob = hist.astype(np.float64) / max(1.0, hist.sum())
    centers = 0.5 * (bin_edges[:-1] + bin_edges[1:])
    omega = np.cumsum(prob)
    mu = np.cumsum(prob * centers)
    mu_t = mu[-1]

    best_var = -1.0
    best_t1, best_t2 = 0.33, 0.66
    for i in range(1, nbins - 2):
        w0 = omega[i]
        if w0 < 1e-6:
            continue
        mu0 = mu[i] / w0
        for j in range(i + 1, nbins - 1):
            w1 = omega[j] - w0
            w2 = 1.0 - omega[j]
            if w1 < 1e-6 or w2 < 1e-6:
                continue
            mu1 = (mu[j] - mu[i]) / w1
            mu2 = (mu_t - mu[j]) / w2
            var_b = w0 * (mu0 - mu_t) ** 2 + w1 * (mu1 - mu_t) ** 2 + w2 * (mu2 - mu_t) ** 2
            if var_b > best_var:
                best_var = var_b
                best_t1 = float(centers[i])
                best_t2 = float(centers[j])
    return best_t1, best_t2


def binary_dilate(mask: np.ndarray, iterations: int = 1) -> np.ndarray:
    out = mask.astype(bool).copy()
    for _ in range(iterations):
        p = np.pad(out, 1, mode="constant", constant_values=False)
        out = (
            p[:-2, :-2] | p[:-2, 1:-1] | p[:-2, 2:]
            | p[1:-1, :-2] | p[1:-1, 1:-1] | p[1:-1, 2:]
            | p[2:, :-2] | p[2:, 1:-1] | p[2:, 2:]
        )
    return out


def connected_components(mask: np.ndarray) -> List[List[Tuple[int, int]]]:
    h, w = mask.shape
    visited = np.zeros((h, w), dtype=bool)
    comps: List[List[Tuple[int, int]]] = []
    ys, xs = np.nonzero(mask)
    for y0, x0 in zip(ys, xs):
        if visited[y0, x0]:
            continue
        q = deque([(int(y0), int(x0))])
        visited[y0, x0] = True
        comp = []
        while q:
            y, x = q.popleft()
            comp.append((y, x))
            for dy in (-1, 0, 1):
                for dx in (-1, 0, 1):
                    if dy == 0 and dx == 0:
                        continue
                    ny, nx = y + dy, x + dx
                    if 0 <= ny < h and 0 <= nx < w and mask[ny, nx] and not visited[ny, nx]:
                        visited[ny, nx] = True
                        q.append((ny, nx))
        comps.append(comp)
    return comps


def filter_small_components(mask: np.ndarray, min_area: int) -> np.ndarray:
    h, w = mask.shape
    out = np.zeros((h, w), dtype=bool)
    for comp in connected_components(mask):
        if len(comp) >= min_area:
            for y, x in comp:
                out[y, x] = True
    return out


# ---------------------------------------------------------------------------
# 4. Spur Pruning & Tangent-Continuous Path Linking
# ---------------------------------------------------------------------------

def prune_skeleton_spurs(skel: np.ndarray, max_spur_len: int) -> np.ndarray:
    pixels: Set[Tuple[int, int]] = set(zip(*map(lambda a: a.tolist(), np.nonzero(skel))))
    if not pixels:
        return skel

    def nbrs(pt: Tuple[int, int]) -> List[Tuple[int, int]]:
        y, x = pt
        return [
            (y + dy, x + dx)
            for dy in (-1, 0, 1)
            for dx in (-1, 0, 1)
            if (dy != 0 or dx != 0) and (y + dy, x + dx) in pixels
        ]

    changed = True
    while changed:
        changed = False
        endpoints = [pt for pt in pixels if len(nbrs(pt)) == 1]
        for ep in endpoints:
            if ep not in pixels:
                continue
            branch = [ep]
            curr, prev = ep, None
            hit_junction = False
            while len(branch) <= max_spur_len:
                ns = [n for n in nbrs(curr) if n != prev]
                if not ns:
                    break
                if len(ns) > 1 or len(nbrs(ns[0])) > 2:
                    hit_junction = True
                    break
                branch.append(ns[0])
                prev, curr = curr, ns[0]
            if hit_junction and len(branch) <= max_spur_len:
                for p in branch:
                    pixels.discard(p)
                changed = True

    out = np.zeros_like(skel, dtype=bool)
    for y, x in pixels:
        out[y, x] = True
    return out


def trace_skeleton_continuous(skel: np.ndarray) -> List[Tuple[Polyline, bool]]:
    pixels: Set[Tuple[int, int]] = set(zip(*map(lambda a: a.tolist(), np.nonzero(skel))))
    if not pixels:
        return []

    adj: Dict[Tuple[int, int], List[Tuple[int, int]]] = {}
    for y, x in pixels:
        adj[(y, x)] = [
            (y + dy, x + dx)
            for dy in (-1, 0, 1)
            for dx in (-1, 0, 1)
            if (dy != 0 or dx != 0) and (y + dy, x + dx) in pixels
        ]

    visited_edges: Set[Tuple[Tuple[int, int], Tuple[int, int]]] = set()

    def ek(a, b):
        return (a, b) if a <= b else (b, a)

    def choose_best_continuation(chain_pts: List[Tuple[int, int]], curr: Tuple[int, int]):
        cands = [n for n in adj[curr] if ek(curr, n) not in visited_edges]
        if not cands:
            return None
        if len(cands) == 1:
            return cands[0]
        ref = chain_pts[max(0, len(chain_pts) - 6)]
        vx, vy = curr[1] - ref[1], curr[0] - ref[0]
        norm = np.hypot(vx, vy)
        if norm < 1e-6:
            return cands[0]
        ux, uy = vx / norm, vy / norm
        best, best_dot = None, 0.35
        for cand in cands:
            cx, cy = cand[1] - curr[1], cand[0] - curr[0]
            cn = np.hypot(cx, cy)
            dot = (cx * ux + cy * uy) / max(cn, 1e-6)
            if dot > best_dot:
                best_dot = dot
                best = cand
        return best

    paths: List[Tuple[Polyline, bool]] = []
    ordered_starts = (
        [pt for pt, ns in adj.items() if len(ns) == 1]
        + [pt for pt, ns in adj.items() if len(ns) > 2]
        + list(pixels)
    )
    for start in ordered_starts:
        for nxt in adj[start]:
            if ek(start, nxt) in visited_edges:
                continue
            visited_edges.add(ek(start, nxt))
            chain_grid = [start, nxt]
            curr = nxt
            closed = False
            while True:
                if curr == start and len(chain_grid) > 3:
                    closed = True
                    break
                best = choose_best_continuation(chain_grid, curr)
                if best is None:
                    if start in adj[curr] and ek(curr, start) not in visited_edges and len(chain_grid) >= 3:
                        visited_edges.add(ek(curr, start))
                        closed = True
                    break
                visited_edges.add(ek(curr, best))
                if best == start:
                    closed = True
                    break
                chain_grid.append(best)
                curr = best
            poly = [(float(x), float(y)) for y, x in chain_grid]
            paths.append((poly, closed))

    return paths


# ---------------------------------------------------------------------------
# 5. Marching Squares Sub-Pixel Isocontour Extraction
# ---------------------------------------------------------------------------

def marching_squares(field: np.ndarray, level: float) -> List[Tuple[Polyline, bool]]:
    padded = np.pad(field, 1, mode="constant", constant_values=0.0)
    h, w = padded.shape

    def interp(v1: float, v2: float) -> float:
        dv = v2 - v1
        if abs(dv) < 1e-12:
            return 0.5
        return float(np.clip((level - v1) / dv, 0.0, 1.0))

    SEG_TABLE = {
        1: [(3, 2)], 2: [(2, 1)], 3: [(3, 1)], 4: [(0, 1)],
        5: [(3, 0), (2, 1)], 6: [(0, 2)], 7: [(3, 0)], 8: [(3, 0)],
        9: [(0, 2)], 10: [(0, 1), (3, 2)], 11: [(0, 1)], 12: [(3, 1)],
        13: [(2, 1)], 14: [(3, 2)],
    }

    segments = []
    for y in range(h - 1):
        for x in range(w - 1):
            tl, tr, br, bl = padded[y, x], padded[y, x + 1], padded[y + 1, x + 1], padded[y + 1, x]
            code = (
                (8 if tl >= level else 0)
                | (4 if tr >= level else 0)
                | (2 if br >= level else 0)
                | (1 if bl >= level else 0)
            )
            if code == 0 or code == 15:
                continue
            if code == 5 or code == 10:
                center = 0.25 * (tl + tr + br + bl)
                if code == 5:
                    pairs = [(3, 0), (2, 1)] if center >= level else [(3, 2), (0, 1)]
                else:
                    pairs = [(0, 1), (3, 2)] if center >= level else [(3, 0), (2, 1)]
            else:
                pairs = SEG_TABLE[code]

            def edge_pt(e: int) -> Tuple[int, int, float, float]:
                if e == 0:
                    return (2 * y, 2 * x + 1, x + interp(tl, tr) - 1.0, y - 1.0)
                if e == 1:
                    return (2 * y + 1, 2 * (x + 1), float(x), y + interp(tr, br) - 1.0)
                if e == 2:
                    return (2 * (y + 1), 2 * x + 1, x + interp(bl, br) - 1.0, float(y))
                return (2 * y + 1, 2 * x, x - 1.0, y + interp(tl, bl) - 1.0)

            for e1, e2 in pairs:
                k1x, k1y, px1, py1 = edge_pt(e1)
                k2x, k2y, px2, py2 = edge_pt(e2)
                segments.append(((k1x, k1y), (px1, py1), (k2x, k2y), (px2, py2)))

    adj: Dict[Tuple[int, int], List[Tuple[int, int]]] = {}
    coords: Dict[Tuple[int, int], Point] = {}
    for k1, p1, k2, p2 in segments:
        coords[k1] = p1
        coords[k2] = p2
        adj.setdefault(k1, []).append(k2)
        adj.setdefault(k2, []).append(k1)

    visited = set()

    def ek(a, b):
        return (a, b) if a <= b else (b, a)

    polylines: List[Tuple[Polyline, bool]] = []
    for k_start in list(adj.keys()):
        for k_next in adj[k_start]:
            if ek(k_start, k_next) in visited:
                continue
            visited.add(ek(k_start, k_next))
            pts = [coords[k_start], coords[k_next]]
            curr = k_next
            closed = False
            while True:
                nbrs = [n for n in adj[curr] if ek(curr, n) not in visited]
                if not nbrs:
                    if k_start in adj[curr] and len(pts) >= 3:
                        closed = True
                    break
                nxt = nbrs[0]
                visited.add(ek(curr, nxt))
                if nxt == k_start:
                    closed = True
                    break
                pts.append(coords[nxt])
                curr = nxt
            pts = [(float(np.clip(px, 0.0, w - 3.0)), float(np.clip(py, 0.0, h - 3.0))) for px, py in pts]
            if len(pts) >= 3:
                polylines.append((pts, closed))
    return polylines


# ---------------------------------------------------------------------------
# 6. Geometry Abstraction: RDP Simplification & Chaikin Smoothing
# ---------------------------------------------------------------------------

def polyline_length(pts: Polyline, closed: bool) -> float:
    if len(pts) < 2:
        return 0.0
    arr = np.asarray(pts, dtype=np.float64)
    diffs = np.diff(arr, axis=0)
    total = float(np.hypot(diffs[:, 0], diffs[:, 1]).sum())
    if closed:
        total += float(np.hypot(arr[0, 0] - arr[-1, 0], arr[0, 1] - arr[-1, 1]))
    return total


def _rdp_open(pts: Polyline, eps: float) -> Polyline:
    if len(pts) <= 2:
        return pts
    arr = np.asarray(pts, dtype=np.float64)
    p0, p1 = arr[0], arr[-1]
    v = p1 - p0
    v_len = np.hypot(v[0], v[1])
    if v_len < 1e-9:
        dists = np.hypot(arr[:, 0] - p0[0], arr[:, 1] - p0[1])
    else:
        dists = np.abs(v[0] * (arr[:, 1] - p0[1]) - v[1] * (arr[:, 0] - p0[0])) / v_len
    idx = int(np.argmax(dists))
    if dists[idx] > eps:
        left = _rdp_open(pts[: idx + 1], eps)
        right = _rdp_open(pts[idx:], eps)
        return left[:-1] + right
    return [pts[0], pts[-1]]


def simplify_rdp(pts: Polyline, eps: float, closed: bool) -> Polyline:
    if len(pts) <= 3:
        return pts
    if not closed:
        return _rdp_open(pts, eps)
    arr = np.asarray(pts, dtype=np.float64)
    d0 = np.hypot(arr[:, 0] - arr[0, 0], arr[:, 1] - arr[0, 1])
    split = int(np.argmax(d0))
    if split == 0 or split == len(pts) - 1:
        split = len(pts) // 2
    part1 = _rdp_open(pts[: split + 1], eps)
    part2 = _rdp_open(pts[split:] + [pts[0]], eps)
    merged = part1[:-1] + part2[:-1]
    return merged if len(merged) >= 3 else pts[:3]


def chaikin_smooth(pts: Polyline, iters: int, closed: bool) -> Polyline:
    if len(pts) < 3 or iters <= 0:
        return pts
    cur = list(pts)
    for _ in range(iters):
        nxt: Polyline = []
        n = len(cur)
        if closed:
            for i in range(n):
                p0, p1 = cur[i], cur[(i + 1) % n]
                nxt.append((0.75 * p0[0] + 0.25 * p1[0], 0.75 * p0[1] + 0.25 * p1[1]))
                nxt.append((0.25 * p0[0] + 0.75 * p1[0], 0.25 * p0[1] + 0.75 * p1[1]))
        else:
            nxt.append(cur[0])
            for i in range(n - 1):
                p0, p1 = cur[i], cur[i + 1]
                nxt.append((0.75 * p0[0] + 0.25 * p1[0], 0.75 * p0[1] + 0.25 * p1[1]))
                nxt.append((0.25 * p0[0] + 0.75 * p1[0], 0.25 * p0[1] + 0.75 * p1[1]))
            nxt.append(cur[-1])
        cur = nxt
    return cur


# ---------------------------------------------------------------------------
# 7. Core Algorithmic Pipeline
# ---------------------------------------------------------------------------

def suppress_corner_typography_mask(rgb: np.ndarray) -> np.ndarray:
    h, w, _ = rgb.shape
    cmax = rgb.max(axis=2)
    cmin = rgb.min(axis=2)
    sat = np.where(cmax > 1e-6, (cmax - cmin) / (cmax + 1e-6), 0.0)
    redness = rgb[:, :, 0] - np.maximum(rgb[:, :, 1], rgb[:, :, 2])
    vivid_red = (sat > 0.55) & (redness > 0.22)

    yy, xx = np.mgrid[0:h, 0:w]
    in_corner_band = (
        ((yy < 0.12 * h) & ((xx < 0.40 * w) | (xx > 0.60 * w)))
        | ((yy > 0.85 * h) & ((xx < 0.30 * w) | (xx > 0.75 * w)))
    )
    ignore_mask = np.zeros((h, w), dtype=bool)
    for comp in connected_components(vivid_red):
        if len(comp) < 8:
            continue
        ys = [p[0] for p in comp]
        xs = [p[1] for p in comp]
        cy, cx = np.mean(ys), np.mean(xs)
        if in_corner_band[int(cy), int(cx)]:
            for y, x in comp:
                ignore_mask[y, x] = True
    return binary_dilate(ignore_mask, 5)


def extract_abstract_geometry(image_path: Path, cfg: RenderConfig):
    im = Image.open(image_path).convert("RGB")
    im_work = im.resize((cfg.work_size, cfg.work_size), Image.Resampling.LANCZOS)
    rgb = np.asarray(im_work, dtype=np.float64) / 255.0
    h, w, _ = rgb.shape

    corner_stamp_mask = suppress_corner_typography_mask(rgb)
    rgb_clean = rgb.copy()
    if np.any(corner_stamp_mask):
        ring = binary_dilate(corner_stamp_mask, 6) & (~corner_stamp_mask)
        for comp in connected_components(corner_stamp_mask):
            ys = [p[0] for p in comp]
            xs = [p[1] for p in comp]
            y0, y1 = max(0, min(ys) - 8), min(h, max(ys) + 9)
            x0, x1 = max(0, min(xs) - 8), min(w, max(xs) + 9)
            lr = ring[y0:y1, x0:x1]
            if np.any(lr):
                for c in range(3):
                    fv = float(np.median(rgb_clean[y0:y1, x0:x1, c][lr]))
                    for y, x in comp:
                        rgb_clean[y, x, c] = fv

    lum_std = 0.299 * rgb_clean[:, :, 0] + 0.587 * rgb_clean[:, :, 1] + 0.114 * rgb_clean[:, :, 2]

    # Detect low-key dark-silhouette imagery (e.g. heavy black airship + halftone sky)
    st_fine = gaussian_blur(guided_filter(lum_std, lum_std, 2, 0.006), 0.5)
    t1_st, _ = multi_otsu_3(st_fine)
    is_low_key = (np.median(st_fine) < 0.22) and (float((st_fine < t1_st).mean()) > 0.35)

    wash_polys: List[Tuple[Polyline, bool]] = []
    corner_shadow_mask = np.zeros((h, w), dtype=bool)

    if is_low_key:
        # Low-key pipeline: preserve thin bright rims, isolate primary dark silhouette
        # for subtle wash grounding, and extract clean Canny contours for hull/smoke/tower.
        t_dark = min(0.145, 0.70 * t1_st)
        fg_raw = st_fine < t_dark
        comps = [
            c for c in sorted(connected_components(fg_raw), key=len, reverse=True)
            if len(c) >= int(0.036 * h * w)
        ]
        fg_mask = np.zeros_like(fg_raw)
        for comp in comps:
            ys = np.array([p[0] for p in comp])
            xs = np.array([p[1] for p in comp])
            cy, cx = float(ys.mean()), float(xs.mean())
            touches_bottom_corner = (ys.max() >= h - 3) and (xs.min() <= 2 or xs.max() >= w - 3)
            in_lower_corner = (cy > 0.65 * h) and (cx < 0.40 * w or cx > 0.60 * w)
            if touches_bottom_corner and in_lower_corner and len(comps) >= 2:
                for y, x in comp:
                    corner_shadow_mask[y, x] = True
                continue
            for y, x in comp:
                fg_mask[y, x] = True

        for pts, closed in marching_squares(gaussian_blur(fg_mask.astype(np.float64), 1.4), 0.5):
            if polyline_length(pts, closed) >= 80.0:
                s = simplify_rdp(pts, 3.2, closed)
                if len(s) >= 3:
                    wash_polys.append((chaikin_smooth(s, cfg.chaikin_iters, closed), closed))

        gf2 = guided_filter(lum_std, lum_std, 3, 0.022)
        gf2 = guided_filter(lum_std, gf2, 3, 0.022)
        edges, mag = color_canny_nms([gf2], sigma=1.4, low=0.038, high=0.105)
        if np.any(corner_stamp_mask):
            edges = edges & (~binary_dilate(corner_stamp_mask, 8))
        if np.any(corner_shadow_mask):
            # Keep the upper boundary separating shadow from airship, suppress stray specks deep inside corner shadow
            deep_shadow = np.zeros((h, w), dtype=bool)
            deep_shadow[int(0.82 * h) :, : int(0.45 * w)] = True
            edges = edges & (~deep_shadow)
        min_comp_px = 42
        min_path_len = 32.0
    else:
        # Full-color photographic pipeline: 2-pass guided filter removes rivets/grass/clouds
        # while Di Zenzo multi-channel Canny preserves full domes, eyes, noses, mouths & collars.
        gf = np.stack([guided_filter(rgb_clean[:, :, c], rgb_clean[:, :, c], 5, 0.016) for c in range(3)], axis=2)
        gf = np.stack([guided_filter(rgb_clean[:, :, c], gf[:, :, c], 5, 0.016) for c in range(3)], axis=2)
        lum_rf = np.clip(0.65 * gf[:, :, 0] + 0.45 * gf[:, :, 1] - 0.10 * gf[:, :, 2], 0.0, 1.0)
        channels = [gf[:, :, 0], gf[:, :, 1], gf[:, :, 2], lum_rf]
        edges, mag = color_canny_nms(channels, sigma=1.4, low=0.024, high=0.065)
        min_comp_px = 30
        min_path_len = 26.0

    edges[:4, :] = False
    edges[-4:, :] = False
    edges[:, :4] = False
    edges[:, -4:] = False
    edges = filter_small_components(edges, min_comp_px)
    edges = prune_skeleton_spurs(edges, cfg.spur_prune_len)
    raw_paths = trace_skeleton_continuous(edges)

    styled_paths: List[Tuple[Polyline, bool, float]] = []
    for pts, closed in raw_paths:
        length = polyline_length(pts, closed)
        if length < min_path_len:
            continue
        gvals = [mag[int(np.clip(y, 0, h - 1)), int(np.clip(x, 0, w - 1))] for x, y in pts]
        base_w = 2.45 if (length > 140.0 or float(np.mean(gvals)) > 0.085) else 1.50
        simp = simplify_rdp(pts, cfg.rdp_epsilon, closed)
        if len(simp) >= (3 if closed else 2):
            styled_paths.append((chaikin_smooth(simp, cfg.chaikin_iters, closed), closed, base_w))

    # Selective saturated warm-red accent extraction (rejects brown dirt & corner stamps)
    accents: List[Tuple[Polyline, bool]] = []
    if cfg.extract_red_accents:
        r_ch, g_ch, b_ch = rgb[:, :, 0], rgb[:, :, 1], rgb[:, :, 2]
        red_mask_raw = (
            (r_ch > 0.45) & ((r_ch - g_ch) > 0.16) & ((r_ch - b_ch) > 0.24) & (b_ch < 0.28)
        )
        red_mask_raw = red_mask_raw & (~corner_stamp_mask)
        red_mask = filter_small_components(red_mask_raw, max(20, int(0.00035 * h * w)))
        if np.any(red_mask):
            red_field = gaussian_blur(red_mask.astype(np.float64), 1.1)
            for pts, closed in marching_squares(red_field, 0.5):
                if polyline_length(pts, closed) < 12.0:
                    continue
                simp = simplify_rdp(pts, 1.8, closed)
                if len(simp) >= 3:
                    accents.append((chaikin_smooth(simp, 2, closed), closed))

    return styled_paths, accents, wash_polys


# ---------------------------------------------------------------------------
# 8. SVG Vector Exporter & Anti-Aliased PNG Renderer
# ---------------------------------------------------------------------------

def _to_svg_path(pts: Polyline, closed: bool, scale: float) -> str:
    if not pts:
        return ""
    coords = [(x * scale, y * scale) for x, y in pts]
    parts = [f"M {coords[0][0]:.2f},{coords[0][1]:.2f}"]
    for x, y in coords[1:]:
        parts.append(f"L {x:.2f},{y:.2f}")
    if closed:
        parts.append("Z")
    return " ".join(parts)


def save_svg(out_svg: Path, styled_paths, accents, wash_polys, cfg: RenderConfig) -> None:
    s = cfg.output_size / float(cfg.work_size)
    size = cfg.output_size
    lines = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" width="{size}" height="{size}">',
        f'  <rect width="100%" height="100%" fill="{cfg.paper_color}"/>',
    ]
    if wash_polys:
        lines.append('  <g id="tonal-wash">')
        for pts, closed in wash_polys:
            d = _to_svg_path(pts, closed, s)
            if d:
                lines.append(f'    <path d="{d}" fill="{cfg.ink_color}" fill-opacity="0.13" stroke="none"/>')
        lines.append("  </g>")
    if accents:
        lines.append('  <g id="accents">')
        for pts, closed in accents:
            d = _to_svg_path(pts, closed, s)
            if d:
                lines.append(f'    <path d="{d}" fill="{cfg.accent_color}" fill-opacity="0.86" stroke="none"/>')
        lines.append("  </g>")
    lines.append('  <g id="line-art" fill="none" stroke-linecap="round" stroke-linejoin="round">')
    for pts, closed, base_w in styled_paths:
        d = _to_svg_path(pts, closed, s)
        if d:
            lines.append(f'    <path d="{d}" stroke="{cfg.ink_color}" stroke-width="{base_w * 2.0:.2f}"/>')
    lines.append("  </g>")
    lines.append("</svg>")
    out_svg.write_text("\n".join(lines), encoding="utf-8")


def save_png(out_png: Path, styled_paths, accents, wash_polys, cfg: RenderConfig) -> None:
    dpi = 200
    fig_in = cfg.output_size / float(dpi)
    fig = plt.figure(figsize=(fig_in, fig_in), dpi=dpi)
    ax = fig.add_axes([0.0, 0.0, 1.0, 1.0])
    ax.set_xlim(0, cfg.work_size)
    ax.set_ylim(cfg.work_size, 0)
    ax.set_aspect("equal")
    ax.axis("off")
    fig.patch.set_facecolor(cfg.paper_color)
    ax.set_facecolor(cfg.paper_color)

    for pts, closed in wash_polys:
        arr = np.asarray(pts, dtype=np.float64)
        if closed:
            arr = np.vstack([arr, arr[0]])
        codes = [MplPath.MOVETO] + [MplPath.LINETO] * (len(arr) - 1)
        if closed:
            codes[-1] = MplPath.CLOSEPOLY
        ax.add_patch(PathPatch(MplPath(arr, codes), facecolor=cfg.ink_color, alpha=0.13, edgecolor="none"))

    for pts, closed in accents:
        arr = np.asarray(pts, dtype=np.float64)
        if closed:
            arr = np.vstack([arr, arr[0]])
        codes = [MplPath.MOVETO] + [MplPath.LINETO] * (len(arr) - 1)
        if closed:
            codes[-1] = MplPath.CLOSEPOLY
        ax.add_patch(PathPatch(MplPath(arr, codes), facecolor=cfg.accent_color, alpha=0.86, edgecolor="none"))

    for pts, closed, base_w in styled_paths:
        arr = np.asarray(pts, dtype=np.float64)
        if closed:
            arr = np.vstack([arr, arr[0]])
        segs = np.stack([arr[:-1], arr[1:]], axis=1)
        n = len(segs)
        if n == 0:
            continue
        t = np.linspace(0.0, 2.0 * np.pi if closed else np.pi, n, endpoint=closed)
        widths = base_w * (0.75 + 0.35 * np.sin(2.0 * t if closed else t))
        ax.add_collection(
            LineCollection(segs, colors=cfg.ink_color, linewidths=widths, capstyle="round", joinstyle="round")
        )

    fig.savefig(out_png, dpi=dpi, facecolor=cfg.paper_color)
    plt.close(fig)


def main():
    parser = argparse.ArgumentParser(description="Algorithmic abstract line-art renderer.")
    parser.add_argument("input", type=Path, help="Input image path")
    parser.add_argument("out_prefix", type=Path, help="Output path prefix (without extension)")
    args = parser.parse_args()

    cfg = RenderConfig()
    styled_paths, accents, wash_polys = extract_abstract_geometry(args.input, cfg)
    out_svg = args.out_prefix.with_suffix(".svg")
    out_png = args.out_prefix.with_suffix(".png")
    out_svg.parent.mkdir(parents=True, exist_ok=True)
    save_svg(out_svg, styled_paths, accents, wash_polys, cfg)
    save_png(out_png, styled_paths, accents, wash_polys, cfg)
    print(
        f"Rendered {args.input.name}: "
        f"{len(styled_paths)} strokes, {len(accents)} accents, {len(wash_polys)} wash regions -> "
        f"{out_png} & {out_svg}"
    )


if __name__ == "__main__":
    main()
