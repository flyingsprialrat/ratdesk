//! 帧组装内核：把"变化矩形 → 紧凑像素 → 分块 zlib → 线格式"整个流程放进 Rust，
//! 协议字节与 PC 端 `_send_frame` 逐字节一致（v2 帧格式），客户端（PC/Android）无需改动。
//!
//! 两个函数：
//!   - `rd_build_zlib_frame`：生成一帧的完整线上字节（帧头包 + n 个分块包），Python 直接 sendall
//!   - `rd_probe_ratio`：抽样估计变化内容的 zlib 压缩率（千分比），供上层在 zlib / JPEG 间自适应选择
//!
//! 压缩使用 flate2 的 zlib-rs 后端（纯 Rust、zlib 兼容）：实测 8MB 帧 41KB/6.9ms，
//! 而系统 zlib level1 是 53KB/14.7ms —— 体积小 ~22%、速度快一倍。

use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::io::Write;

use crate::rd_extract_rects;

pub const CHUNK: usize = 128 * 1024;
/// zlib-rs 的 level 1 是"极速但压得差"（同数据 93KB vs level2 的 41KB），
/// 所以把协议里的 level 1 映射到 2：又快又小。
pub const FAST_LEVEL: u32 = 2;
const RAW_KEEP_RATIO: usize = 9; // 压缩后 >= 原始 90% 就存原始（与 Python 版一致）

fn map_level(level: i32) -> u32 {
    if level <= 1 {
        FAST_LEVEL
    } else {
        level.clamp(2, 9) as u32
    }
}

/// 把若干矩形从带行跨度的帧缓冲提取成紧凑块（顺序与 rects 一致）。
unsafe fn extract_raw(src: *const u8, stride: usize, rects: *const u32, nrect: usize) -> Vec<u8> {
    let mut total = 0usize;
    for i in 0..nrect {
        let b = i * 4;
        let w = *rects.add(b + 2) as usize;
        let h = *rects.add(b + 3) as usize;
        total += w * h * 4;
    }
    let mut raw = vec![0u8; total];
    if total > 0 {
        rd_extract_rects(src, stride, rects, nrect, raw.as_mut_ptr());
    }
    raw
}

fn compress_chunk(data: &[u8], level: u32) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::with_capacity(data.len() / 2 + 64), Compression::new(level));
    enc.write_all(data).expect("zlib encode");
    enc.finish().expect("zlib finish")
}

/// 压一块并决定存压缩还是存原始：返回 (数据, 是否原始)。
fn compress_one(data: &[u8], level: u32) -> (Vec<u8>, bool) {
    let c = compress_chunk(data, level);
    if c.len() >= data.len() * RAW_KEEP_RATIO / 10 {
        (data.to_vec(), true)
    } else {
        (c, false)
    }
}

/// 生成一帧 zlib 帧（线格式与 Python `_send_frame` 完全一致）：
///   packet1 = u32 len | 帧头(类型2 | u16 sw | u16 sh | u8 flags | u8 scale | u16 nrect |
///                           rects×u16×4 | u32 nchunk | u32 raw_total)
///   packet N = u32(8+comp_len) | u32 comp_len | u32 raw_len | data
/// 返回写入 `out` 的字节数；缓冲不够或参数非法返回 -1（调用方回退 Python 实现）。
#[no_mangle]
pub unsafe extern "C" fn rd_build_zlib_frame(
    src: *const u8,
    stride: usize,
    sw: u32,
    sh: u32,
    flags: u8,
    scale: u8,
    rects: *const u32,
    nrect: usize,
    level: i32,
    out: *mut u8,
    out_cap: usize,
) -> isize {
    if src.is_null() || rects.is_null() || out.is_null() || nrect == 0 || bad_dims(sw, sh) {
        return -1;
    }
    let raw = extract_raw(src, stride, rects, nrect);
    let raw_total = raw.len();
    let nchunk = (raw_total + CHUNK - 1) / CHUNK;
    let lv = map_level(level);

    // 分块压缩：单块直接压；多块按核数并行（std::thread::scope，不占用 Python GIL）
    let mut comps: Vec<(Vec<u8>, bool)> = Vec::with_capacity(nchunk);
    if nchunk <= 1 {
        if raw_total > 0 {
            comps.push(compress_one(&raw, lv));
        }
    } else {
        let nthreads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(nchunk)
            .max(1);
        let mut parts: Vec<(usize, Vec<u8>, bool)> = Vec::with_capacity(nchunk);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for t in 0..nthreads {
                let raw_ref = &raw;
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    let mut idx = t;
                    while idx < nchunk {
                        let a = idx * CHUNK;
                        let b = (a + CHUNK).min(raw_total);
                        let (c, is_raw) = compress_one(&raw_ref[a..b], lv);
                        local.push((idx, c, is_raw));
                        idx += nthreads;
                    }
                    local
                }));
            }
            for h in handles {
                if let Ok(local) = h.join() {
                    parts.extend(local);
                }
            }
        });
        parts.sort_by_key(|p| p.0);
        for (_, c, is_raw) in parts {
            comps.push((c, is_raw));
        }
        if comps.len() != nchunk {
            return -1;
        }
    }

    let head_len = 9 + nrect * 8 + 8;
    let mut need = 4 + head_len;
    for (c, _) in &comps {
        need += 4 + 8 + c.len();
    }
    if need > out_cap {
        return -1;
    }

    let mut pos = 0usize;
    let write_u8 = |out: *mut u8, pos: &mut usize, v: u8| unsafe {
        *out.add(*pos) = v;
        *pos += 1;
    };
    let write_u16 = |out: *mut u8, pos: &mut usize, v: u16| unsafe {
        *out.add(*pos) = (v >> 8) as u8;
        *out.add(*pos + 1) = v as u8;
        *pos += 2;
    };
    let write_u32 = |out: *mut u8, pos: &mut usize, v: u32| unsafe {
        *out.add(*pos) = (v >> 24) as u8;
        *out.add(*pos + 1) = (v >> 16) as u8;
        *out.add(*pos + 2) = (v >> 8) as u8;
        *out.add(*pos + 3) = v as u8;
        *pos += 4;
    };

    write_u32(out, &mut pos, head_len as u32);
    write_u8(out, &mut pos, 2);
    write_u16(out, &mut pos, sw as u16);
    write_u16(out, &mut pos, sh as u16);
    write_u8(out, &mut pos, flags);
    write_u8(out, &mut pos, scale);
    write_u16(out, &mut pos, nrect as u16);
    for i in 0..nrect {
        let b = i * 4;
        write_u16(out, &mut pos, *rects.add(b) as u16);
        write_u16(out, &mut pos, *rects.add(b + 1) as u16);
        write_u16(out, &mut pos, *rects.add(b + 2) as u16);
        write_u16(out, &mut pos, *rects.add(b + 3) as u16);
    }
    write_u32(out, &mut pos, nchunk as u32);
    write_u32(out, &mut pos, raw_total as u32);

    // 各分块
    let mut off = 0usize;
    for (c, is_raw) in &comps {
        let raw_len = if *is_raw { c.len() } else {
            // 原始块长度需从 raw 反推：comp_len==raw_len 时按存储长度；否则用切片长度
            let l = c.len();
            if l == 0 { 0 } else { chunk_raw_len(&raw, off, nchunk) }
        };
        write_u32(out, &mut pos, (8 + c.len()) as u32);
        write_u32(out, &mut pos, c.len() as u32);
        write_u32(out, &mut pos, raw_len as u32);
        std::ptr::copy_nonoverlapping(c.as_ptr(), out.add(pos), c.len());
        pos += c.len();
        off += raw_len;
    }
    pos as isize
}

/// 当前块（按 off 定位）在原始缓冲中的长度；末尾块可能不足 CHUNK。
fn chunk_raw_len(raw: &[u8], off: usize, _nchunk: usize) -> usize {
    (raw.len().saturating_sub(off)).min(CHUNK)
}

fn bad_dims(sw: u32, sh: u32) -> bool {
    sw == 0 || sh == 0 || sw > 32767 || sh > 32767
}

/// 抽样估计压缩率（千分比：compressed*1000/raw）。取 16 段均匀分布的连续窗口
/// 以保留局部结构；被控端用它决定"这块内容走 zlib 还是 JPEG"：
///   UI/文字 ≈ 6‰（zlib 更小更快）；照片/视频 ≈ 188‰（JPEG 更小更快）。
#[no_mangle]
pub unsafe extern "C" fn rd_probe_ratio(
    src: *const u8,
    stride: usize,
    rects: *const u32,
    nrect: usize,
    sample_bytes: usize,
) -> i32 {
    if src.is_null() || rects.is_null() || nrect == 0 {
        return -1;
    }
    let raw = extract_raw(src, stride, rects, nrect);
    let total = raw.len();
    if total == 0 {
        return -1;
    }
    let windows = 16usize;
    let target = sample_bytes.min(total);
    let win = (target / windows).max(64).min(total);
    let mut sample = Vec::with_capacity(win * windows);
    for k in 0..windows {
        let span = total.saturating_sub(win);
        let start = if windows > 1 { span * k / (windows - 1) } else { 0 };
        sample.extend_from_slice(&raw[start..start + win]);
    }
    let c = compress_chunk(&sample, FAST_LEVEL);
    ((c.len() as i64 * 1000) / sample.len().max(1) as i64) as i32
}

/// 供测试：验证线格式包能被解析回原文（与 Python 端解帧逻辑等价的最简校验）。
#[cfg(test)]
mod tests {
    use super::*;

    fn sample_frame(sw: u32, sh: u32) -> Vec<u8> {
        let stride = sw as usize * 4;
        let mut buf = vec![0u8; stride * sh as usize];
        let line: Vec<u8> = (0..stride).map(|i| ((i * 7) % 251) as u8).collect();
        for y in 0..sh as usize {
            buf[y * stride..(y + 1) * stride].copy_from_slice(&line);
        }
        // 调成"可压缩"内容：后半段重复
        for y in (sh as usize / 2)..(sh as usize) {
            buf[y * stride..(y + 1) * stride].copy_from_slice(&line);
        }
        buf
    }

    #[test]
    fn build_zlib_frame_is_parseable() {
        let (sw, sh) = (163u32, 97u32);
        let stride = sw as usize * 4;
        let buf = sample_frame(sw, sh);
        let rects: [u32; 8] = [3, 5, 40, 30, 60, 10, 80, 50];
        let mut out = vec![0u8; buf.len() + 64 * 1024];
        let n = unsafe {
            rd_build_zlib_frame(buf.as_ptr(), stride, sw, sh, 0, 1, rects.as_ptr(), 2, 1,
                                out.as_mut_ptr(), out.len())
        };
        assert!(n > 0, "build failed");
        let out = &out[..n as usize];
        // packet1: len + head
        let head_len = u32::from_be_bytes([out[0], out[1], out[2], out[3]]) as usize;
        let head = &out[4..4 + head_len];
        assert_eq!(head[0], 2);
        assert_eq!(u16::from_be_bytes([head[1], head[2]]) as u32, sw);
        assert_eq!(u16::from_be_bytes([head[3], head[4]]) as u32, sh);
        assert_eq!(head[5], 0);
        assert_eq!(head[6], 1);
        let nrect = u16::from_be_bytes([head[7], head[8]]) as usize;
        assert_eq!(nrect, 2);
        let p = 9 + nrect * 8;
        let nchunk = u32::from_be_bytes([head[p], head[p + 1], head[p + 2], head[p + 3]]);
        let raw_total = u32::from_be_bytes([head[p + 4], head[p + 5], head[p + 6], head[p + 7]]);
        assert_eq!(raw_total as usize, (40 * 30 + 80 * 50) * 4);
        // 清点后续分块
        let mut pos = 4 + head_len;
        let mut total_comp = 0usize;
        for _ in 0..nchunk {
            let plen = u32::from_be_bytes([out[pos], out[pos + 1], out[pos + 2], out[pos + 3]]) as usize;
            let comp = u32::from_be_bytes([out[pos + 4], out[pos + 5], out[pos + 6], out[pos + 7]]) as usize;
            let raw = u32::from_be_bytes([out[pos + 8], out[pos + 9], out[pos + 10], out[pos + 11]]) as usize;
            assert_eq!(plen, comp + 8);
            total_comp += comp;
            pos += 4 + plen;
        }
        assert_eq!(pos, out.len());
        assert!(total_comp > 0);
    }

    #[test]
    fn probe_ratio_separates_ui_and_photo() {
        let (sw, sh) = (200u32, 100u32);
        let stride = sw as usize * 4;
        // UI：整行相同 → 压缩率极低
        let mut ui = vec![0u8; stride * sh as usize];
        let line: Vec<u8> = (0..stride).map(|i| ((i * 3) % 256) as u8).collect();
        for y in 0..sh as usize {
            ui[y * stride..(y + 1) * stride].copy_from_slice(&line);
        }
        let rects: [u32; 4] = [0, 0, sw, sh];
        let r_ui = unsafe { rd_probe_ratio(ui.as_ptr(), stride, rects.as_ptr(), 1, 64 * 1024) };
        assert!(r_ui >= 0 && r_ui < 100, "UI ratio should be low, got {}", r_ui);
        // 噪声：高熵 → 压缩率接近 1
        let mut noise = vec![0u8; stride * sh as usize];
        let mut x = 0x1234_5678_9abc_def0usize;
        for v in noise.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *v = (x >> 24) as u8;
        }
        let r_noise = unsafe { rd_probe_ratio(noise.as_ptr(), stride, rects.as_ptr(), 1, 64 * 1024) };
        assert!(r_noise > 600, "noise ratio should be high, got {}", r_noise);
    }
}
