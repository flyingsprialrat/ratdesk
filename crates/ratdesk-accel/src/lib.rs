//! RatDesk 帧处理热点的原生实现（C ABI）。
//!
//! 这几个函数在 60fps 下每帧都会被调用，是 Python 端最主要的内存拷贝/比较开销：
//!   - `rd_changed_rects`：64px 瓦片差分，合并成变化矩形（对应 Python `_changed_rects`）
//!   - `rd_extract_rects`：把若干矩形从带行跨度的帧缓冲拷成紧凑块（对应 `_extract_rect` + join）
//!   - `rd_blit_rects`：把紧凑块写回带行跨度的缓冲（控制端收帧，对应 `_blit_rect`）
//!
//! 所有函数都是纯函数、无全局状态；指针为空或尺寸非法时返回 -1，调用方回退到纯 Python。
//! 布局约定：像素为 BGRX（每像素 4 字节），`stride >= sw * 4` 且按行连续。

use std::slice;

mod frame;

const TILE: usize = 64;

/// 比较 cur/prev 两帧（同尺寸同 stride），返回变化矩形 `[x, y, w, h]`（像素，帧空间）。
/// 结果写入 `out`，每 4 个 u32 一条矩形；返回矩形数量，超过 `max_out` 返回 -1。
///
/// 合并策略与 Python 版一致：瓦片按行合并成横向段，上下相邻且列区间重叠的段继续向下生长，
/// 结果矩形互不重叠、不越界。
#[no_mangle]
pub unsafe extern "C" fn rd_changed_rects(
    cur: *const u8,
    prev: *const u8,
    sw: u32,
    sh: u32,
    stride: usize,
    out: *mut u32,
    max_out: usize,
) -> i32 {
    if cur.is_null() || prev.is_null() || out.is_null() || sw == 0 || sh == 0 || stride < sw as usize * 4 {
        return -1;
    }
    let sw = sw as usize;
    let sh = sh as usize;
    let total = match stride.checked_mul(sh) {
        Some(t) => t,
        None => return -1,
    };
    let cur = slice::from_raw_parts(cur, total);
    let prev = slice::from_raw_parts(prev, total);

    let tcols = (sw + TILE - 1) / TILE;
    let trows = (sh + TILE - 1) / TILE;
    let mut rects: Vec<[usize; 4]> = Vec::new();
    // active: [tx0, tx1, y0, y1]
    let mut active: Vec<[usize; 4]> = Vec::new();

    for ty in 0..trows {
        let ya = ty * TILE;
        let yb = (ya + TILE).min(sh);
        let mut row_dirty = false;
        for y in ya..yb {
            let o = y * stride;
            if cur[o..o + stride] != prev[o..o + stride] {
                row_dirty = true;
                break;
            }
        }
        let mut runs: Vec<(usize, usize)> = Vec::new();
        if row_dirty {
            for tx in 0..tcols {
                let x0 = tx * TILE * 4;
                let x1 = ((tx + 1) * TILE).min(sw) * 4;
                let mut hit = false;
                for y in ya..yb {
                    let o = y * stride;
                    if cur[o + x0..o + x1] != prev[o + x0..o + x1] {
                        hit = true;
                        break;
                    }
                }
                if hit {
                    if let Some(last) = runs.last_mut() {
                        if last.1 == tx {
                            last.1 = tx + 1;
                            continue;
                        }
                    }
                    runs.push((tx, tx + 1));
                }
            }
        }

        let mut nxt: Vec<[usize; 4]> = Vec::new();
        let mut used = vec![false; active.len()];
        for &(a, b) in &runs {
            let mut merged = false;
            for i in 0..active.len() {
                if !used[i] && a <= active[i][1] && active[i][0] <= b {
                    let r = &mut active[i];
                    r[0] = r[0].min(a);
                    r[1] = r[1].max(b);
                    r[3] = yb;
                    used[i] = true;
                    nxt.push(*r);
                    merged = true;
                    break;
                }
            }
            if !merged {
                nxt.push([a, b, ya, yb]);
            }
        }
        for i in 0..active.len() {
            if !used[i] {
                let r = active[i];
                let x = r[0] * TILE;
                let right = (r[1] * TILE).min(sw);
                if right > x && r[3] > r[2] {
                    rects.push([x, r[2], right - x, r[3] - r[2]]);
                }
            }
        }
        active = nxt;
    }
    for r in active {
        let x = r[0] * TILE;
        let right = (r[1] * TILE).min(sw);
        if right > x && r[3] > r[2] {
            rects.push([x, r[2], right - x, r[3] - r[2]]);
        }
    }

    if rects.len() > max_out {
        return -1;
    }
    for (i, r) in rects.iter().enumerate() {
        let base = i * 4;
        *out.add(base) = r[0] as u32;
        *out.add(base + 1) = r[1] as u32;
        *out.add(base + 2) = r[2] as u32;
        *out.add(base + 3) = r[3] as u32;
    }
    rects.len() as i32
}

/// 把若干矩形（`rects` 每 4 个 u32 = x, y, w, h）从带行跨度的 `src` 按顺序拷成紧凑块写入 `dst`。
/// 返回写入字节数；`dst` 至少要有 sum(w*h*4) 字节。
#[no_mangle]
pub unsafe extern "C" fn rd_extract_rects(
    src: *const u8,
    stride: usize,
    rects: *const u32,
    nrect: usize,
    dst: *mut u8,
) -> usize {
    if src.is_null() || rects.is_null() || dst.is_null() {
        return 0;
    }
    let mut off = 0usize;
    for i in 0..nrect {
        let base = i * 4;
        let x = *rects.add(base) as usize;
        let y = *rects.add(base + 1) as usize;
        let w = *rects.add(base + 2) as usize;
        let h = *rects.add(base + 3) as usize;
        let row_bytes = w * 4;
        if row_bytes == 0 || h == 0 {
            continue;
        }
        if x * 4 + row_bytes > stride {
            continue;
        }
        for row in 0..h {
            let s = src.add((y + row) * stride + x * 4);
            let d = dst.add(off);
            std::ptr::copy_nonoverlapping(s, d, row_bytes);
            off += row_bytes;
        }
    }
    off
}

/// `rd_extract_rects` 的逆操作：把紧凑块按矩形写回带行跨度的 `dst`。返回写入字节数。
#[no_mangle]
pub unsafe extern "C" fn rd_blit_rects(
    dst: *mut u8,
    stride: usize,
    rects: *const u32,
    nrect: usize,
    src: *const u8,
) -> usize {
    if dst.is_null() || rects.is_null() || src.is_null() {
        return 0;
    }
    let mut off = 0usize;
    for i in 0..nrect {
        let base = i * 4;
        let x = *rects.add(base) as usize;
        let y = *rects.add(base + 1) as usize;
        let w = *rects.add(base + 2) as usize;
        let h = *rects.add(base + 3) as usize;
        let row_bytes = w * 4;
        if row_bytes == 0 || h == 0 {
            continue;
        }
        if x * 4 + row_bytes > stride {
            continue;
        }
        for row in 0..h {
            let d = dst.add((y + row) * stride + x * 4);
            let s = src.add(off);
            std::ptr::copy_nonoverlapping(s, d, row_bytes);
            off += row_bytes;
        }
    }
    off
}

/// ABI 版本号，供 Python 侧校验加载的是不是配套的库。
#[no_mangle]
pub extern "C" fn rd_abi_version() -> u32 {
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_rects_detects_and_bounds() {
        let (sw, sh) = (200u32, 100u32);
        let stride = sw as usize * 4;
        let mut a = vec![0u8; stride * sh as usize];
        for (i, v) in a.iter_mut().enumerate() {
            *v = (i % 251) as u8;
        }
        let mut b = a.clone();
        for y in 10..80 {
            for x in 20..90 {
                b[y * stride + x * 4] ^= 0xFF;
            }
        }
        let mut out = vec![0u32; 4096];
        let n = unsafe {
            rd_changed_rects(a.as_ptr(), b.as_ptr(), sw, sh, stride, out.as_mut_ptr(), 1024)
        };
        assert!(n > 0, "should detect change");
        for i in 0..n as usize {
            let x = out[i * 4];
            let y = out[i * 4 + 1];
            let w = out[i * 4 + 2];
            let h = out[i * 4 + 3];
            assert!(x + w <= sw && y + h <= sh, "rect out of bounds");
            assert!(w > 0 && h > 0);
        }
    }

    #[test]
    fn extract_and_blit_roundtrip() {
        let (sw, sh) = (64u32, 32u32);
        let stride = sw as usize * 4;
        let mut a = vec![0u8; stride * sh as usize];
        for (i, v) in a.iter_mut().enumerate() {
            *v = (i * 13 % 251) as u8;
        }
        let rects: [u32; 8] = [4, 2, 10, 6, 30, 10, 20, 8];
        let total: usize = (10 * 6 + 20 * 8) * 4;
        let mut packed = vec![0u8; total];
        let n = unsafe { rd_extract_rects(a.as_ptr(), stride, rects.as_ptr(), 2, packed.as_mut_ptr()) };
        assert_eq!(n, total);
        let mut back = vec![0u8; a.len()];
        let m = unsafe { rd_blit_rects(back.as_mut_ptr(), stride, rects.as_ptr(), 2, packed.as_ptr()) };
        assert_eq!(m, total);
        for (rx, ry, rw, rh) in [(4usize, 2usize, 10usize, 6usize), (30, 10, 20, 8)] {
            for y in ry..ry + rh {
                for x in rx..rx + rw {
                    let o = y * stride + x * 4;
                    assert_eq!(&a[o..o + 4], &back[o..o + 4]);
                }
            }
        }
    }
}
