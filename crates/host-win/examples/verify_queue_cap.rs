//! 队列容量离线 A/B（2026-12-18 第三轮）。
//!
//! 已知：宿主节拍均匀（间隔均值 16.66ms @60fps），接收端零丢帧，
//! 但 60fps 下队列深度均值漂到 ~1.95 —— 意味着发出去的是**两拍前**的内容，
//! 直接抬高"点击 → 看到结果"的延迟。
//!
//! 队列容量该取 1 还是 2，不能靠猜：容量 1 延迟低但可能产生空拍（空洞），
//! 容量 2 延迟高。本探针录一次真实流（送帧时刻 + 节拍时刻 + write_sample 耗时），
//! 然后**离线回放**不同容量，输出各自的丢帧、空拍、内容年龄，可直接对比。
//!
//! 运行：`source scripts/env.sh && cargo run --release -p remote-screen-host-win --example verify_queue_cap`

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use remote_screen_host_win::capture::capture_stream;
use remote_screen_host_win::displays::enumerate_displays;
use remote_screen_host_win::input::init_dpi_awareness;
use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;

const DURATION_MS: u64 = 9000;
const WARMUP_MS: u64 = 2000;
const FPS: u32 = 60;
const PACER_US: u64 = 1_000_000 / FPS as u64;
const WRITE_SAMPLE_US: u64 = 2_000;
const CAPS: [usize; 3] = [1, 2, 3];

fn mean_std(v: &[f64]) -> (f64, f64) {
    if v.is_empty() {
        return (0.0, 0.0);
    }
    let m = v.iter().sum::<f64>() / v.len() as f64;
    let var = v.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / v.len() as f64;
    (m, var.sqrt())
}

/// 用录下来的送帧时刻与节拍时刻，离线回放给定容量的队列（满则丢最旧，pop 取最旧）。
fn simulate(pushes: &[Instant], ticks: &[Instant], cap: usize) -> (usize, usize, Vec<f64>, usize) {
    let mut q: VecDeque<Instant> = VecDeque::new();
    let mut pi = 0usize;
    let mut sent = 0usize;
    let mut empty = 0usize;
    let mut dropped = 0usize;
    let mut ages = Vec::new();
    let mut max_run = 0usize;
    let mut run = 0usize;
    for &tick in ticks {
        while pi < pushes.len() && pushes[pi] <= tick {
            while q.len() >= cap {
                q.pop_front();
                dropped += 1;
            }
            q.push_back(pushes[pi]);
            pi += 1;
        }
        match q.pop_front() {
            Some(p) => {
                sent += 1;
                ages.push(tick.duration_since(p).as_secs_f64() * 1000.0);
                run = 0;
            }
            None => {
                empty += 1;
                run += 1;
                max_run = max_run.max(run);
            }
        }
    }
    (sent, empty, ages, dropped.max(max_run * 0 + dropped))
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

    println!("=== 队列容量离线 A/B ===");
    println!("采集目标: {} {}x{} 位置 ({},{})", t.device_path, w, h, bx, by);
    println!("帧率 {FPS}fps  节拍 {PACER_US}us  时长 {DURATION_MS}ms  预热 {WARMUP_MS}ms\n");

    let pushes = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let stop = Arc::new(Mutex::new(false));
    let mover = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let (x0, x1) = (bx + 100, bx + w as i32 - 100);
            let y = by + h as i32 / 2;
            let mut dir = 1i32;
            let mut x = x0;
            while !*stop.lock().unwrap() {
                x += dir * 6;
                if x >= x1 {
                    dir = -1;
                } else if x <= x0 {
                    dir = 1;
                }
                unsafe {
                    let _ = SetCursorPos(x, y);
                }
                std::thread::sleep(Duration::from_millis(8));
            }
        })
    };

    // 节拍线程：只记录节拍时刻（含 write_sample 占用），不碰队列，回放在分析阶段做。
    let pacer = std::thread::spawn(move || {
        let mut ticks = Vec::new();
        let start = Instant::now();
        let mut n: u64 = 1;
        loop {
            let due = start + Duration::from_micros(n * PACER_US);
            let now = Instant::now();
            if now < due {
                std::thread::sleep(due - now);
            }
            let tick_at = Instant::now();
            ticks.push(tick_at);
            let busy_until = tick_at + Duration::from_micros(WRITE_SAMPLE_US);
            while Instant::now() < busy_until {
                std::hint::spin_loop();
            }
            n += 1;
            if tick_at.duration_since(start).as_millis() as u64 >= DURATION_MS + 200 {
                break;
            }
        }
        ticks
    });

    let ps = pushes.clone();
    let res = capture_stream(bx, by, w, h, DURATION_MS, FPS, true, false, |_bgra| {
        ps.lock().unwrap().push(Instant::now());
        Ok(())
    });

    *stop.lock().unwrap() = true;
    let _ = mover.join();
    let ticks = pacer.join().unwrap();

    if let Err(e) = res {
        println!("采集失败: {e}");
        std::process::exit(1);
    }

    let all_pushes = pushes.lock().unwrap().clone();
    let t0 = ticks.first().copied().unwrap_or_else(Instant::now);
    let steady_ticks: Vec<Instant> = ticks
        .iter()
        .copied()
        .filter(|t| t.duration_since(t0).as_millis() as u64 >= WARMUP_MS)
        .collect();
    let steady_pushes: Vec<Instant> = all_pushes
        .iter()
        .copied()
        .filter(|p| p.duration_since(t0).as_millis() as u64 >= WARMUP_MS)
        .collect();

    println!(
        "稳态样本: 送帧 {} 帧   节拍 {} 拍   送帧率 {:.1}fps",
        steady_pushes.len(),
        steady_ticks.len(),
        steady_pushes.len() as f64 / (DURATION_MS - WARMUP_MS) as f64 * 1000.0
    );
    println!("\n容量 | 发出帧 | 空拍 | 丢旧帧 | 内容年龄均值 | 最大 | 标准差");
    for cap in CAPS {
        let (sent, empty, ages, dropped) = simulate(&steady_pushes, &steady_ticks, cap);
        let (mean, sd) = mean_std(&ages);
        let max = ages.iter().cloned().fold(0.0f64, f64::max);
        println!(
            "  {cap}  |  {sent:5}  | {empty:4} |  {dropped:5}  |   {mean:6.2}ms   | {max:6.2}ms | {sd:5.2}ms"
        );
    }
    println!("\n判读：优先选「空拍为 0 且内容年龄最小」的容量；");
    println!("      空拍 > 0 会在接收端表现为停顿+跳变（光标晃动），代价高于多等一拍。");
}
