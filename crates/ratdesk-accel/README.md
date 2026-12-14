# ratdesk-accel

远程桌面每帧热点的 Rust 实现（C ABI，供 `pc/ratdesk.py` 通过 ctypes 调用）。

| 函数 | 作用 | 对应 Python |
|---|---|---|
| `rd_changed_rects` | 64px 瓦片差分，合并成变化矩形 | `_changed_rects` |
| `rd_extract_rects` | 把矩形从带行跨度的帧缓冲拷成紧凑块 | `_extract_rect` + `b"".join` |
| `rd_blit_rects` | 把紧凑块写回带行跨度的帧缓冲 | `_blit_rect` 循环 |

无第三方依赖（纯 `std`），不引入任何 crate；编译产物约 320KB。

## 实测（1080p）

| 项 | 纯 Python | Rust | 备注 |
|---|---|---|---|
| 差分 `changed_rects` | 1.86 ms | 0.51 ms | Rust 结果更精确（Python 有 `probes > 300` 保守近似） |
| 提取 `extract_rects`（3.5MB） | 6.18 ms | 1.30 ms | 输出逐字节一致 |
| 60fps 场景端到端 | 57.3 fps / 9.15 MB/s | 60.5 fps / 7.14 MB/s | 带宽少 22%（矩形更贴合真实变化） |

## 构建

Windows（需要 Rust 工具链，gnu 或 msvc 均可）：

```powershell
cd crates/ratdesk-accel
cargo build --release
copy target\release\ratdesk_accel.dll ..\..\pc\ratdesk_accel.dll
```

Linux（需要 Rust 工具链）：

```bash
cd crates/ratdesk-accel
cargo build --release
cp target/release/libratdesk_accel.so ../../pc/ratdesk_accel.so
```

`pc/ratdesk.py` 启动时按 `ratdesk_accel.dll` / `ratdesk_accel.so` 查找并加载；
找不到或 ABI 不符时自动回退纯 Python 实现，不影响功能。

单文件 exe 包通过 PyInstaller 的 `--add-binary "ratdesk_accel.dll;."` 打入，
运行时从 `sys._MEIPASS` 加载。

## 测试

```bash
cargo test --release
```
