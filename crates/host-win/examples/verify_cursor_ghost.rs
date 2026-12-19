//! 光标拖影（ghosting）探针：用**生产编码参数**编码「静态背景 + 匀速移动光标」，
//! 再解码回来，量化「光标走过、现已离开的位置」残留了多少旧像素。
//!
//! 为什么这样设计：
//! - 宿主侧合成是每帧独立重画（干净帧 + 发送时刻的光标位置），不存在跨帧累积，
//!   所以拖影只可能来自编码器的帧间预测（skip / 高 QP / B 帧）；
//! - 用合成画面而不是真实采集，可以精确知道"每一帧光标应该在哪"，
//!   从而把"历史光标位置"与"当前光标位置"分开统计；
//! - 多个参数变体同图对比，直接选出残留最低、码率代价可接受的配置。
//!
//! 判定指标（每帧）：
//! - `残留px/帧`：最近 TRAIL 帧光标位置中、已不被当前光标覆盖的像素里，
//!   与背景差异 > GHOST_THR 的像素数（理想 0）
//! - `最大差异`：这些位置与背景的最大差异（0~255）
//! - `有残留帧占比`：残留 > 0 的帧比例
//! - `尾迹长度`：残留超阈值的像素出现在多早的历史位置上（1 = 只在上一帧，6 = 拖了 6 帧）
//! - `码率`：编码输出实际码率（kbps），用来衡量画质改善的代价

use std::io::{Read, Write};
use std::process::{Command, Stdio};

const W: usize = 1280;
const H: usize = 720;
const FPS: u32 = 60;
const FRAMES: usize = 180; // 3 秒
const STEP_PX: i32 = 8; // 每帧 8px → 480px/s
const CUR: usize = 24; // 光标边长
const GHOST_THR: i32 = 40; // 与背景差异超过它才算"看得见的残留"
const TRAIL: usize = 6; // 回看几帧前的光标位置（拖影长度上限）
const OUT_DIR: &str = "C:/Users/sz-ws016/AppData/Local/Temp/rs-ghost";

struct Variant {
    name: &'static str,
    args: Vec<&'static str>,
}

fn variants() -> Vec<Variant> {
    let qsv_base = [
        "-c:v", "h264_qsv", "-preset", "veryfast", "-async_depth", "1",
        "-look_ahead", "0", "-forced_idr", "1", "-b:v", "1500k", "-g", "60",
    ];
    let mut v = vec![Variant { name: "旧生产参数", args: qsv_base.to_vec() }];
    let mut push = |name: &'static str, extra: &[&'static str]| {
        let mut a = qsv_base.to_vec();
        a.extend_from_slice(extra);
        v.push(Variant { name, args: a });
    };
    push("仅 bf0", &["-bf", "0"]);
    push("bf0+qp28(无限制)", &["-bf", "0", "-max_qp_p", "28"]);
    // 候选 A：限 P 帧 QP 上限（已验证可彻底消除拖影，但破坏码控）
    push("bf0+qp30", &["-bf", "0", "-max_qp_p", "30"]);
    push("bf0+qp32", &["-bf", "0", "-max_qp_p", "32"]);
    push("bf0+qp34", &["-bf", "0", "-max_qp_p", "34"]);
    // 候选 B：渐进帧内刷新 —— 周期性刷新宏块清残影，不动 QP，码控保持有效
    push("bf0+intref_v15", &["-bf", "0", "-int_ref_type", "vertical", "-int_ref_cycle_size", "15"]);
    v.push(Variant {
        name: "x264(对照)",
        args: vec![
            "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
            "-b:v", "1500k", "-g", "60", "-keyint_min", "60", "-sc_threshold", "0",
        ],
    });
    v
}

/// 静态背景：带块状纹理，模拟真实桌面（纯色会让编码器过于轻松）。
fn make_bg() -> Vec<u8> {
    let mut bg = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let o = (y * W + x) * 4;
            let block = ((x / 40) + (y / 40)) % 2;
            let base: u8 = if block == 0 { 96 } else { 104 };
            let v = base.wrapping_add(((x ^ y) & 7) as u8);
            bg[o] = v;
            bg[o + 1] = v;
            bg[o + 2] = v;
            bg[o + 3] = 255;
        }
    }
    bg
}

/// 场景 C：整屏内容滚动。`realistic=true` 模拟真实高负载（网页/文档滚动：
/// 平滑渐变 + 网格线 + 文字块，帧间有大量冗余）；`false` 为理论最坏情况
/// （伪随机噪声每帧全变、零帧间可预测性）。
fn with_scrolling_detail(bg: &[u8], k: usize, realistic: bool) -> Vec<u8> {
    let mut f = bg.to_vec();
    let shift = k * 8; // 8px/帧 ≈ 480px/s 滚动
    if realistic {
        for y in 0..H {
            for x in 0..W {
                let o = (y * W + x) * 4;
                let sx = (x + shift) % W;
                // 平滑渐变底
                let g = (120 + (sx / 8) as u32 % 40) as u8;
                // 网格线（每 64px）
                let grid = sx % 64 < 2 || y % 64 < 2;
                // 文字块：每行一段段的高对比横条
                let line = y % 24;
                let text = line >= 6 && line < 18 && (sx % 96) < 70 && ((sx / 7) % 3 != 0);
                let v = if grid {
                    70u8
                } else if text {
                    20u8
                } else {
                    g
                };
                f[o] = v;
                f[o + 1] = v;
                f[o + 2] = v;
            }
        }
        return f;
    }
    for y in 0..H {
        for x in 0..W {
            let o = (y * W + x) * 4;
            let sx = (x + shift) % W;
            // 伪随机高频纹理：零帧间冗余，理论最坏
            let n = ((sx.wrapping_mul(2654435761)) ^ (y.wrapping_mul(40503))) >> 13;
            let v = (n & 0xFF) as u8;
            f[o] = v;
            f[o + 1] = v.wrapping_add(20);
            f[o + 2] = v.wrapping_sub(20);
        }
    }
    f
}

/// 在背景上叠一块移动的"窗口"（模拟真实桌面有内容变化）。
/// `k` 为帧序号；`moving=false` 时等价于静态背景。
fn with_moving_window(bg: &[u8], k: usize, moving: bool) -> Vec<u8> {
    if !moving {
        return bg.to_vec();
    }
    let mut f = bg.to_vec();
    let wx = 60 + (k as i32 * 3) % 700;
    let wy = 80;
    for y in 0..220usize {
        for x in 0..320usize {
            let tx = (wx as usize + x).min(W - 1);
            let ty = wy + y;
            let o = (ty * W + tx) * 4;
            // 窗口：浅色底 + 细条纹（高频细节，最吃码率）
            let stripe = if (x / 3 + y / 5) % 2 == 0 { 210u8 } else { 170u8 };
            let border = x < 3 || y < 3 || x >= 317 || y >= 217;
            let v = if border { 30 } else { stripe };
            f[o] = v;
            f[o + 1] = v;
            f[o + 2] = v;
        }
    }
    f
}

/// 光标主体掩码（箭头，尖端锐利）。
fn cursor_main() -> Vec<bool> {
    let mut m = vec![false; CUR * CUR];
    for y in 0..CUR {
        for x in 0..CUR {
            m[y * CUR + x] = x <= y && x < 13 && y < 21;
        }
    }
    m
}

/// 光标绘制掩码 = 主体 + 1px 黑色描边。
fn cursor_mask(main: &[bool]) -> Vec<bool> {
    let mut out = main.to_vec();
    for y in 0..CUR {
        for x in 0..CUR {
            if main[y * CUR + x] {
                continue;
            }
            let mut near = false;
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx >= 0 && ny >= 0 && (nx as usize) < CUR && (ny as usize) < CUR {
                        if main[ny as usize * CUR + nx as usize] {
                            near = true;
                        }
                    }
                }
            }
            out[y * CUR + x] = near;
        }
    }
    out
}

/// 光标在第 k 帧的左上角坐标（水平往返扫）。
fn cursor_pos(k: usize) -> (i32, i32) {
    let span = (W as i32 - CUR as i32 - 40) / STEP_PX;
    let i = k as i32 % (span * 2);
    let x = if i < span {
        20 + i * STEP_PX
    } else {
        20 + (span * 2 - i) * STEP_PX
    };
    (x, 300)
}

fn compose(base: &[u8], main: &[bool], mask: &[bool], pos: (i32, i32)) -> Vec<u8> {
    let mut f = base.to_vec();
    for y in 0..CUR {
        for x in 0..CUR {
            if !mask[y * CUR + x] {
                continue;
            }
            let tx = pos.0 + x as i32;
            let ty = pos.1 + y as i32;
            if tx < 0 || ty < 0 || tx >= W as i32 || ty >= H as i32 {
                continue;
            }
            let o = (ty as usize * W + tx as usize) * 4;
            let v: u8 = if main[y * CUR + x] { 255 } else { 0 };
            f[o] = v;
            f[o + 1] = v;
            f[o + 2] = v;
        }
    }
    f
}

struct Result {
    ghost_px_per_frame: f64,
    ghost_max: i32,
    ghost_frame_ratio: f64,
    trail_len: usize,
    noise_px: i32,
    kbps: f64,
}

fn run_variant(
    idx: usize,
    v: &Variant,
    bg: &[u8],
    main: &[bool],
    mask: &[bool],
    ffmpeg: &str,
    scenario: u8,
) -> Option<Result> {
    std::fs::create_dir_all(OUT_DIR).ok()?;
    let out = format!("{OUT_DIR}/v{idx}_s{scenario}.h264");

    // 1) 编码
    let mut enc_args: Vec<String> = vec![
        "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-f".into(), "rawvideo".into(), "-pix_fmt".into(), "bgra".into(),
        "-s".into(), format!("{W}x{H}"), "-r".into(), FPS.to_string(), "-i".into(), "-".into(),
    ];
    for a in &v.args {
        enc_args.push((*a).to_string());
    }
    enc_args.extend([
        "-bsf:v".into(), "h264_mp4toannexb".into(),
        "-f".into(), "h264".into(), "-y".into(), out.clone(),
    ]);
    let mut child = Command::new(ffmpeg)
        .args(&enc_args)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    {
        let mut si = child.stdin.take()?;
        for k in 0..FRAMES {
            let base = match scenario {
                0 => bg.to_vec(),
                1 => with_moving_window(bg, k, true),
                2 => with_scrolling_detail(bg, k, true),
                _ => with_scrolling_detail(bg, k, false),
            };
            let f = compose(&base, main, mask, cursor_pos(k));
            if si.write_all(&f).is_err() {
                return None;
            }
        }
    }
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    let bytes = std::fs::metadata(&out).ok()?.len();
    let kbps = bytes as f64 * 8.0 / (FRAMES as f64 / FPS as f64) / 1000.0;

    // 场景 C/D（整屏滚动）下背景本身每帧都变，"历史光标位置 vs 背景"无意义，
    // 只测码率代价，直接返回。
    if scenario >= 2 {
        return Some(Result {
            ghost_px_per_frame: 0.0,
            ghost_max: 0,
            ghost_frame_ratio: 0.0,
            trail_len: 0,
            noise_px: 0,
            kbps,
        });
    }

    // 2) 解码回 BGRA
    let mut dec = Command::new(ffmpeg)
        .args([
            "-hide_banner", "-loglevel", "error", "-i", &out,
            "-f", "rawvideo", "-pix_fmt", "bgra", "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = dec.stdout.take()?;
    let frame_len = W * H * 4;
    let mut buf = vec![0u8; frame_len];

    let mut ghost_px_total = 0u64;
    let mut ghost_max_all = 0i32;
    let mut frames_with_ghost = 0u64;
    let mut noise_px_total = 0u64;
    let mut decoded = 0usize;
    let mut trail_len = 0usize;

    for k in 0..FRAMES {
        let mut got = 0usize;
        while got < frame_len {
            match stdout.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => break,
            }
        }
        if got < frame_len {
            break;
        }
        decoded += 1;
        let cur = cursor_pos(k);

        // 回看最近 TRAIL 帧的光标位置：这些位置此刻应已恢复成背景
        let mut frame_ghost = 0u64;
        for back in 1..=TRAIL {
            if k < back {
                break;
            }
            let prev = cursor_pos(k - back);
            for y in 0..CUR {
                for x in 0..CUR {
                    let tx = prev.0 + x as i32;
                    let ty = prev.1 + y as i32;
                    // 仍被当前光标覆盖的像素不算
                    if tx >= cur.0
                        && tx < cur.0 + CUR as i32
                        && ty >= cur.1
                        && ty < cur.1 + CUR as i32
                    {
                        continue;
                    }
                    let o = (ty as usize * W + tx as usize) * 4;
                    let d = (buf[o] as i32 - bg[o] as i32)
                        .abs()
                        .max((buf[o + 1] as i32 - bg[o + 1] as i32).abs())
                        .max((buf[o + 2] as i32 - bg[o + 2] as i32).abs());
                    if d > ghost_max_all {
                        ghost_max_all = d;
                    }
                    if d > GHOST_THR {
                        frame_ghost += 1;
                        if back > trail_len {
                            trail_len = back;
                        }
                    }
                }
            }
        }
        if frame_ghost > 0 {
            frames_with_ghost += 1;
        }
        ghost_px_total += frame_ghost;

        // 对照区：光标从不经过（y 500..620），给编码噪声一个基线
        let mut npx = 0u64;
        for y in 500..620 {
            for x in 0..W {
                let o = (y * W + x) * 4;
                let d = (buf[o] as i32 - bg[o] as i32)
                    .abs()
                    .max((buf[o + 1] as i32 - bg[o + 1] as i32).abs())
                    .max((buf[o + 2] as i32 - bg[o + 2] as i32).abs());
                if d > GHOST_THR {
                    npx += 1;
                }
            }
        }
        noise_px_total += npx;
    }
    let _ = dec.wait();

    let n = decoded.max(1) as f64;
    Some(Result {
        ghost_px_per_frame: ghost_px_total as f64 / n,
        ghost_max: ghost_max_all,
        ghost_frame_ratio: frames_with_ghost as f64 * 100.0 / n,
        trail_len,
        noise_px: (noise_px_total as f64 / n) as i32,
        kbps,
    })
}

fn main() {
    let ffmpeg = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "tools/ffmpeg/bin/ffmpeg.exe".to_string());
    println!("=== 光标拖影探针（{W}x{H}@{FPS}，{FRAMES} 帧，{STEP_PX}px/帧） ===");
    println!("ffmpeg : {ffmpeg}");
    println!("阈值   : 与背景差异 > {GHOST_THR} 记为可见残留；回看 {TRAIL} 帧历史位置\n");

    let bg = make_bg();
    let main_mask = cursor_main();
    let mask = cursor_mask(&main_mask);

    for (title, scenario) in [
        ("场景 A：静态桌面（只有光标在动）", 0u8),
        ("场景 B：桌面有内容变化（窗口在移动）", 1u8),
        ("场景 C：整屏滚动·真实高负载（网页/文档）", 2u8),
        ("场景 D：整屏滚动·理论最坏（伪随机噪声）", 3u8),
    ] {
        println!("\n--- {title} ---");
        println!(
            "{:<20} {:>11} {:>9} {:>12} {:>9} {:>9} {:>8}",
            "变体", "残留px/帧", "最大差异", "有残留帧%", "尾迹帧数", "对照噪声", "码率kbps"
        );
        println!("{}", "-".repeat(86));
        for (i, v) in variants().iter().enumerate() {
            match run_variant(i, v, &bg, &main_mask, &mask, &ffmpeg, scenario) {
                Some(r) => {
                    if scenario >= 2 {
                        println!("{:<20} {:>11} {:>9} {:>12} {:>9} {:>9} {:>8.0}",
                            v.name, "-", "-", "-", "-", "-", r.kbps);
                    } else {
                        println!(
                            "{:<20} {:>11.1} {:>9} {:>11.1}% {:>9} {:>9} {:>8.0}",
                            v.name,
                            r.ghost_px_per_frame,
                            r.ghost_max,
                            r.ghost_frame_ratio,
                            r.trail_len,
                            r.noise_px,
                            r.kbps
                        );
                    }
                }
                None => println!("{:<20} 失败（参数不被支持或编码出错）", v.name),
            }
        }
    }
    println!("\n说明：残留px/帧 = 最近 {TRAIL} 帧光标位置里与背景差异超阈值的像素数（理想 0）；");
    println!("      尾迹帧数 = 残留最远出现在几帧前的位置（1=只脏一帧，6=拖了 6 帧 ≈ 100ms）；");
    println!("      对照噪声 = 光标从不经过区域的超阈值像素数（编码噪声基线）；");
    println!("      码率kbps = 该配置的实际输出码率（目标 1500k），用来衡量画质改善的代价。");
}
