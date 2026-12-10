//! 文件分段规则（spec §4.5）。

/// 分段的最小粒度：每段至少 8 MiB（决定段数上限）。
pub const RANGE_UNIT: u64 = 8 * 1024 * 1024;

/// 把 `size` 字节拆成最多 `k` 段，返回 `(offset, len)`；`size == 0` 返回 `[(0, 0)]`。
/// 必须和 Python `split_ranges` 逐项一致（黄金向量 `split_ranges`）。
pub fn split_ranges(size: u64, k: u32) -> Vec<(u64, u64)> {
    if size == 0 {
        return vec![(0, 0)];
    }
    let max_s = size.div_ceil(RANGE_UNIT).max(1);
    let k = u64::from(k).clamp(1, max_s);
    let step = size.div_ceil(k);
    let mut ranges = Vec::new();
    let mut off = 0;
    while off < size {
        // 用饱和加法：size 接近 u64::MAX 且 k >= 2 时 `off + step` 会超过 u64::MAX，
        // 避免 Debug panic 或 Release 回绕死循环。
        let end = off.saturating_add(step).min(size);
        ranges.push((off, end - off));
        off = end;
    }
    ranges
}

/// 控制端自动选择的并发流数（spec §4.5）。
pub fn auto_streams(size: u64) -> u32 {
    if size >= 256 * 1024 * 1024 {
        6
    } else if size >= 64 * 1024 * 1024 {
        4
    } else if size >= 8 * 1024 * 1024 {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_ranges_handles_u64_max_without_overflow() {
        for k in [1u32, 2, 6, 17] {
            let ranges = split_ranges(u64::MAX, k);
            assert_eq!(ranges.len(), k as usize, "k={k}");
            let mut cursor = 0u64;
            for (offset, len) in ranges {
                assert_eq!(offset, cursor, "k={k}");
                assert!(len > 0, "k={k}");
                cursor = cursor.checked_add(len).expect("段长之和不应溢出 u64");
            }
            assert_eq!(cursor, u64::MAX, "k={k}");
        }
    }
}
