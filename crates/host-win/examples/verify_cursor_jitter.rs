//! 光标晃动时序探针（2026-12-17）。
//!
//! 已知：`verify_frame_cursor` 证明生产配置下帧内**不含**光标，自绘是唯一来源，
//! 因此晃动不是双光标。本探针进一步定位晃动来自**位置采样**还是**帧时序**。
//!
//! 方法：在虚拟屏内用 SendInput 相对移动模拟"匀速真实鼠标"，
//! 同时按生产配置采集，逐帧记录：
//!   - 帧到达时刻（WGC）
//!   - 该帧发送前一刻 GetCursorInfo 读到的光标位置
//!   - 相邻帧的光标位移（应等于 速度×帧间隔；偏离即为抖动）
//! 输出三组指标：
//!   1. 帧间隔分布（真实帧/保活帧混合后是否均匀）
//!   2. 光标位移是否出现**回退**（位置序列非单调 = 视觉抖动）
//!   3. 光标位置与"帧时刻"的时间差（采样滞后）
//!
//! 运行：`source scripts/env.sh && cargo run --release -p remote-screen-host-win --example verify_cursor_jitter`

use std::time::{Duration, Instant};

use remote_screen_host_win::capture::capture_stream;
use remote_screen_host_win::displays::enumerate_displays;
use remote_screen_host_win::input::{self, init_dpi_awareness};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

/// 匀速移动速度（像素/秒）。真实鼠标快速移动的量级。
const SPEED_PX_S: i32 = 600;
/// 采集时长。
const DURATION_MS: u64 = 4000;
/// 目标帧率（与生产一致）。
const FPS: u32 = 30;

fn cursor_pos() -> POINT {
    let mut p = POINT::default();
    unsafe { let _ = GetCursorPos(&mut p); }
    p
}

/// 相对移动（不带 ABSOLUTE），模拟真实鼠标的相对输入。
fn move_rel(dx: i32, dy: i32) {
    unsafe {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

struct Sample {
    t: Instant,
    cursor: POINT,
}

fn main() {
    init_dpi_awareness();

    let displays = enumerate_displays();
    let target = displays
        .iter()
        .filter(|d| d.is_virtual && d.is_active && d.mode.width > 0)
        .max_by_key(|d| {
            let mtt = d.adapter_device_id.to_ascii_uppercase().contains("MTTVD") as u64;
            mtt * 1_000_000_000 + d.mode.width as u64 * d.mode.height as u64
        })
        .cloned();

    let Some(t) = target else {
        println!("未找到已点亮的虚拟屏，探针无法运行。");
        std::process::exit(2);
    };

    let (bx, by, w, h) = (t.bounds.x, t.bounds.y, t.mode.width, t.mode.height);
    println!("=== 光标晃动时序探针 ===");
    println!("采集目标: {} {}x{} 位置 ({},{})", t.device_path, w, h, bx, by);
    println!("模拟速度: {SPEED_PX_S} px/s  时长: {DURATION_MS}ms  目标帧率: {FPS}fps");

    let origin = cursor_pos();
    println!("原始鼠标位置 ({},{})，结束后恢复\n", origin.x, origin.y);

    // 把光标放到虚拟屏左上角内侧，作为起点
    unsafe { let _ = SetCursorPos(bx + 60, by + h as i32 / 2); }
    std::thread::sleep(Duration::from_millis(200));

    // 采集线程：通过回调记录"发送前一刻"的光标位置
    let samples = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Sample>::new()));
    let samples_cb = samples.clone();
    let start = Instant::now();

    // 移动线程：按 8ms 节拍做匀速相对移动
    let mover = std::thread::spawn(move || {
        let tick = Duration::from_millis(8);
        let t0 = Instant::now();
        let mut carry = 0.0f64;
        loop {
            if t0.elapsed() > Duration::from_millis(DURATION_MS) {
                break;
            }
            let dt = tick.as_secs_f64();
            carry += SPEED_PX_S as f64 * dt;
            let step = carry.floor() as i32;
            if step > 0 {
                move_rel(step, 0);
                carry -= step as f64;
            }
            std::thread::sleep(tick);
        }
    });

    let res = capture_stream(bx, by, w, h, DURATION_MS, FPS, true, false, |_bgra| {
        // 与生产一致：发送前一刻读光标
        let c = cursor_pos();
        samples_cb.lock().unwrap().push(Sample { t: Instant::now(), cursor: c });
        Ok(())
    });

    let _ = mover.join();
    unsafe { let _ = SetCursorPos(origin.x, origin.y); }

    match res {
        Ok(stats) => {
            println!(
                "采集完成：真实帧 {} / 保活帧 {} / 平均间隔 {:.2}ms",
                stats.frames, stats.keepalive_frames, stats.avg_interval_ms
            );
        }
        Err(e) => println!("采集失败: {e}"),
    }

    let samples = samples.lock().unwrap();
    println!("\n共记录 {} 个发送样本（每个样本 = 一帧发送前一刻的光标位置）", samples.len());
    if samples.len() < 10 {
        println!("样本过少，无法分析。");
        std::process::exit(3);
    }

    // ---- 指标 1：帧间隔分布 ----
    let mut intervals = Vec::new();
    for i in 1..samples.len() {
        intervals.push(samples[i].t.duration_since(samples[i - 1].t).as_secs_f64() * 1000.0);
    }
    let n = intervals.len() as f64;
    let mean = intervals.iter().sum::<f64>() / n;
    let var = intervals.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / n;
    let min = intervals.iter().cloned().fold(f64::MAX, f64::min);
    let max = intervals.iter().cloned().fold(0.0, f64::max);
    let mut sorted = intervals.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = sorted[sorted.len() / 2];
    let p95 = sorted[sorted.len() * 95 / 100];
    println!("\n[1] 帧间隔（ms）");
    println!("    均值 {mean:.2}  标准差 {:.2}  最小 {min:.2}  最大 {max:.2}", var.sqrt());
    println!("    p50 {p50:.2}  p95 {p95:.2}  目标 {:.2}", 1000.0 / FPS as f64);

    // ---- 指标 2：光标位移回退（关键） ----
    let mut back_steps = 0;
    let mut back_total = 0i32;
    let mut stalls = 0;
    let mut max_back = 0i32;
    for i in 1..samples.len() {
        let d = samples[i].cursor.x - samples[i - 1].cursor.x;
        if d < 0 {
            back_steps += 1;
            back_total += -d;
            max_back = max_back.max(-d);
        } else if d == 0 {
            stalls += 1;
        }
    }
    println!("\n[2] 光标位移（X 方向，匀速右移中）");
    println!("    回退次数: {back_steps} / {} 帧", samples.len() - 1);
    println!("    回退累计: {back_total} px   单次最大回退: {max_back} px");
    println!("    原地停顿次数: {stalls}");

    // ---- 指标 3：位移与帧间隔的一致性 ----
    // 匀速下，每帧位移应 ≈ SPEED × 间隔；偏差大说明位置采样与帧时刻脱节
    let mut dev_sum = 0.0f64;
    let mut dev_max = 0.0f64;
    let mut dev_n = 0usize;
    for i in 1..samples.len() {
        let dt = samples[i].t.duration_since(samples[i - 1].t).as_secs_f64();
        let expected = SPEED_PX_S as f64 * dt;
        let actual = (samples[i].cursor.x - samples[i - 1].cursor.x) as f64;
        let dev = (actual - expected).abs();
        dev_sum += dev;
        dev_max = dev_max.max(dev);
        dev_n += 1;
    }
    println!("\n[3] 位移与帧间隔一致性");
    println!("    平均偏差 {:.2} px/帧   最大偏差 {dev_max:.2} px", dev_sum / dev_n as f64);

    // ---- 指标 4：光标是否离开虚拟屏 ----
    let inside = samples
        .iter()
        .filter(|s| {
            s.cursor.x >= bx
                && s.cursor.x < bx + w as i32
                && s.cursor.y >= by
                && s.cursor.y < by + h as i32
        })
        .count();
    println!("\n[4] 光标落在虚拟屏内的样本: {inside} / {}", samples.len());

    // ---- 判定 ----
    println!("\n=== 判定 ===");
    let jitter_pos = back_steps > 0;
    let jitter_time = var.sqrt() > mean * 0.35;
    if jitter_pos {
        println!("→ 位置序列出现**回退**（{back_steps} 次，累计 {back_total}px）");
        println!("  这是视觉抖动的直接来源：光标位置在相邻帧之间来回跳。");
    } else {
        println!("→ 位置序列单调，无回退（位置采样本身不抖）。");
    }
    if jitter_time {
        println!("→ 帧间隔标准差 {:.2}ms 相对均值 {mean:.2}ms 偏大（>{:.0}%）", var.sqrt(), 35.0);
        println!("  帧到达不均匀 → 光标移动观感不匀速（卡顿型抖动）。");
    } else {
        println!("→ 帧间隔均匀（标准差占比 {:.0}%，阈值 35%）。", var.sqrt() / mean * 100.0);
    }
    let _ = start;
}
