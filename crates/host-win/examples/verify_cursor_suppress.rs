//! 验证「控制模式下宿主停止合成光标」机制（2026-12-17）。
//!
//! 背景：控制模式由接收端画零延迟本地光标，宿主必须**停止**把系统光标画进
//! 画面，否则屏幕上出现两个光标（视频那个滞后 150~300ms 一直在追赶）。
//! 该开关由 `capture::SUPPRESS_CURSOR` 控制，本探针走**生产采集路径**
//! （`capture_stream`，含自绘光标与静止保活）验证它真的生效：
//!
//!   阶段 1（抑制关，生产默认）：光标先后停在 A、B 两点，各取最后一帧，
//!     A/B 邻域应出现明显像素差（自绘光标画上去了）。
//!   阶段 2（抑制开 = 控制模式）：同样操作，A/B 邻域应**无**像素差
//!     （画面里没有光标）。
//!
//! 运行：`source scripts/env.sh && cargo run --release -p remote-screen-host-win --example verify_cursor_suppress`

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remote_screen_host_win::capture::{capture_stream, SUPPRESS_CURSOR};
use remote_screen_host_win::displays::enumerate_displays;
use remote_screen_host_win::input::init_dpi_awareness;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

/// 邻域半边长（像素）。光标位图通常 32x32。
const HALF: i32 = 40;
/// 单通道差异阈值。
const DIFF_THRESHOLD: i32 = 24;
/// 判定"邻域内出现了光标"的差异像素数阈值。
const CURSOR_PIXELS: usize = 20;

fn region_diff(a: &[u8], b: &[u8], w: usize, h: usize, cx: i32, cy: i32) -> usize {
    let mut n = 0;
    let y0 = (cy - HALF).max(0);
    let y1 = (cy + HALF).min(h as i32 - 1);
    let x0 = (cx - HALF).max(0);
    let x1 = (cx + HALF).min(w as i32 - 1);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let o = (y as usize * w + x as usize) * 4;
            if o + 3 >= a.len() || o + 3 >= b.len() {
                continue;
            }
            let d = (a[o] as i32 - b[o] as i32)
                .abs()
                .max((a[o + 1] as i32 - b[o + 1] as i32).abs())
                .max((a[o + 2] as i32 - b[o + 2] as i32).abs());
            if d > DIFF_THRESHOLD {
                n += 1;
            }
        }
    }
    n
}

/// 把光标放到帧内 (cx,cy)，跑一段生产采集，取最后一帧。
fn grab(
    bx: i32,
    by: i32,
    w: u32,
    h: u32,
    suppress: bool,
    cx: i32,
    cy: i32,
) -> Result<Vec<u8>, String> {
    SUPPRESS_CURSOR.store(suppress, Ordering::Relaxed);
    unsafe {
        let _ = SetCursorPos(bx + cx, by + cy);
    }
    std::thread::sleep(Duration::from_millis(150));

    let last = Arc::new(Mutex::new(None::<Vec<u8>>));
    let sink = last.clone();
    capture_stream(bx, by, w, h, 500, 30, true, false, move |bgra| {
        *sink.lock().unwrap() = Some(bgra.to_vec());
        Ok(())
    })?;
    let out = last.lock().unwrap().take();
    out.ok_or_else(|| "采集期间没有送出任何帧".to_string())
}

fn main() {
    init_dpi_awareness();

    let displays = enumerate_displays();
    let target = displays
        .iter()
        .filter(|d| d.is_virtual && d.is_active && d.mode.width > 0 && d.mode.height > 0)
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
    println!("=== 宿主光标抑制探针 ===");
    println!("采集目标: {} {}x{} 位置 ({},{})", t.device_path, w, h, bx, by);

    let origin = {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        p
    };

    let (ax, ay) = (w as i32 / 4, h as i32 / 4);
    let (bxx, byy) = (w as i32 * 3 / 4, h as i32 * 3 / 4);
    let (cx, cy) = (w as i32 / 2, h as i32 / 2);

    let mut verdict = "无法判定";
    for (suppress, label) in [(false, "抑制关（默认：宿主自绘光标）"), (true, "抑制开（控制模式：宿主不画光标）")] {
        println!("\n--- 阶段：{label} ---");
        let fa = grab(bx, by, w, h, suppress, ax, ay);
        let fb = grab(bx, by, w, h, suppress, bxx, byy);
        match (fa, fb) {
            (Ok(a), Ok(b)) => {
                let da = region_diff(&a, &b, w as usize, h as usize, ax, ay);
                let db = region_diff(&a, &b, w as usize, h as usize, bxx, byy);
                let dc = region_diff(&a, &b, w as usize, h as usize, cx, cy);
                println!("  A 邻域差异像素: {da}");
                println!("  B 邻域差异像素: {db}");
                println!("  对照区差异像素: {dc}（背景是否静止）");
                let has_cursor = da > CURSOR_PIXELS && db > CURSOR_PIXELS;
                let bg_static = dc < CURSOR_PIXELS;
                println!(
                    "  判定: {}",
                    if has_cursor { "画面里**有**光标" } else { "画面里**没有**光标" }
                );
                if !bg_static {
                    println!("  ⚠ 对照区也在变（背景非静止），本阶段结论不可靠");
                }
                if suppress {
                    verdict = if has_cursor {
                        "抑制失效：控制模式下宿主仍在画光标"
                    } else if bg_static {
                        "抑制生效：控制模式下宿主不画光标"
                    } else {
                        "背景非静止，结论不可靠"
                    };
                }
            }
            (Err(e), _) | (_, Err(e)) => {
                println!("  阶段失败: {e}");
            }
        }
    }

    // 恢复默认与鼠标位置，避免打断用户
    SUPPRESS_CURSOR.store(false, Ordering::Relaxed);
    unsafe {
        let _ = SetCursorPos(origin.x, origin.y);
    }

    println!("\n=== 结论 ===");
    println!("{verdict}");
    if verdict.starts_with("抑制生效") {
        println!("→ 控制模式下宿主不画光标，接收端可安全画零延迟本地光标，不会出现双光标。");
    } else if verdict.starts_with("抑制失效") {
        println!("→ 控制模式会与接收端本地光标构成双光标，必须先修这个开关。");
    }
}
