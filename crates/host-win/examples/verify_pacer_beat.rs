//! 节拍器"拍频"探针（2026-12-18 第三轮，定位"只看不控制时光标仍晃动"）。
//!
//! 前两轮已把采集侧与队列语义修好（网格对齐、丢旧保新），宿主探针显示
//! 送帧节奏均匀、内容年龄均值 27.8ms。但真机仍晃，说明还有一处结构性缺陷：
//!
//! **采集网格与 WebRTC 会话节拍器是两套独立的 33.33ms 时钟。**
//! 两者名义速率相同 → 相位差缓慢漂移 → 队列深度在 0/1/2 之间周期性变化。
//! 一旦某个节拍点队列为空，该拍**不发帧**（接收端看到一次"停顿 + 跳变"），
//! 这正是光标"走走停停/晃动"的观感来源，且无法用 fps 恒定来发现。
//!
//! 本探针只测一件事：**节拍器有多少拍是空的**，以及空拍是否成串出现。
//! 编码器延迟近似常数（上一轮实测标准差 0.53ms），不影响拍频结论，故不入回路。
//!
//! 运行：`source scripts/env.sh && cargo run --release -p remote-screen-host-win --example verify_pacer_beat`

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use remote_screen_host_win::capture::capture_stream;
use remote_screen_host_win::displays::enumerate_displays;
use remote_screen_host_win::input::init_dpi_awareness;
use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;

const DURATION_MS: u64 = 9000;
const WARMUP_MS: u64 = 2000;
const FPS: u32 = 30;
/// 与 webrtc.rs 一致：会话节拍器间隔、队列容量、write_sample 近似耗时。
const PACER_US: u64 = 1_000_000 / FPS as u64;
const QUEUE_CAP: usize = 2;
const WRITE_SAMPLE_US: u64 = 8_000;

fn mean_std(v: &[f64]) -> (f64, f64) {
    if v.is_empty() {
        return (0.0, 0.0);
    }
    let m = v.iter().sum::<f64>() / v.len() as f64;
    let var = v.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / v.len() as f64;
    (m, var.sqrt())
}

fn report(title: &str, v: &[f64]) {
    if v.is_empty() {
        println!("{title}: 无样本");
        return;
    }
    let (mean, sd) = mean_std(v);
    let min = v.iter().cloned().fold(f64::MAX, f64::min);
    let max = v.iter().cloned().fold(0.0, f64::max);
    println!(
        "{title}\n    均值 {mean:.2}ms  标准差 {sd:.2}ms（{:.0}%）  最小 {min:.2}  最大 {max:.2}",
        if mean > 0.0 { sd / mean * 100.0 } else { 0.0 }
    );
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

    println!("=== 节拍器拍频探针 ===");
    println!("采集目标: {} {}x{} 位置 ({},{})", t.device_path, w, h, bx, by);
    println!("采集网格: {PACER_US}us   节拍器: {PACER_US}us   队列容量: {QUEUE_CAP}");
    println!("时长: {DURATION_MS}ms   预热: {WARMUP_MS}ms   模拟 write_sample: {WRITE_SAMPLE_US}us\n");

    // 送帧队列：与 webrtc.rs 的 FrameQueue 同语义（满则丢最旧，pop 取最旧）。
    let queue: Arc<Mutex<VecDeque<Instant>>> = Arc::new(Mutex::new(VecDeque::new()));
    let dropped = Arc::new(Mutex::new(0u64));
    let pushes = Arc::new(Mutex::new(Vec::<Instant>::new()));

    // 模拟用户"服务端鼠标在虚拟屏内移动"：光标在区域内来回走。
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
                std::thread::sleep(Duration::from_millis(16));
            }
        })
    };

    // 节拍器线程：绝对时间网格，每拍取一帧（取不到就是"空拍"）。
    let pacer = {
        let queue = queue.clone();
        std::thread::spawn(move || {
            let mut ticks: Vec<(Instant, Option<Instant>)> = Vec::new();
            let start = Instant::now();
            let mut n: u64 = 1;
            loop {
                let due = start + Duration::from_micros(n * PACER_US);
                let now = Instant::now();
                if now < due {
                    std::thread::sleep(due - now);
                }
                let tick_at = Instant::now();
                let got = queue.lock().unwrap().pop_front();
                ticks.push((tick_at, got));
                // write_sample 近似耗时：占用节拍内的 CPU，但不移动网格。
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
        })
    };

    let (q, dr, ps) = (queue.clone(), dropped.clone(), pushes.clone());
    let res = capture_stream(bx, by, w, h, DURATION_MS, FPS, true, false, |_bgra| {
        let now = Instant::now();
        ps.lock().unwrap().push(now);
        let mut guard = q.lock().unwrap();
        while guard.len() >= QUEUE_CAP {
            guard.pop_front();
            *dr.lock().unwrap() += 1;
        }
        guard.push_back(now);
        Ok(())
    });

    *stop.lock().unwrap() = true;
    let _ = mover.join();
    let ticks = pacer.join().unwrap();

    let stats = match res {
        Ok(s) => s,
        Err(e) => {
            println!("采集失败: {e}");
            std::process::exit(1);
        }
    };

    let t_start = ticks.first().map(|x| x.0).unwrap_or_else(Instant::now);
    let steady: Vec<&(Instant, Option<Instant>)> = ticks
        .iter()
        .filter(|(at, _)| at.duration_since(t_start).as_millis() as u64 >= WARMUP_MS)
        .collect();

    let total = steady.len();
    let empty: Vec<&&(Instant, Option<Instant>)> = steady.iter().filter(|(_, g)| g.is_none()).collect();
    let sent: Vec<(Instant, Instant)> = steady
        .iter()
        .filter_map(|(at, g)| g.map(|p| (*at, p)))
        .collect();

    // 空拍成串统计：连续空拍的最大长度与出现次数。
    let mut max_run = 0usize;
    let mut runs = 0usize;
    let mut cur = 0usize;
    for (_, g) in steady.iter() {
        if g.is_none() {
            cur += 1;
            if cur == 1 {
                runs += 1;
            }
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }

    let ages: Vec<f64> = sent
        .iter()
        .map(|(at, p)| at.duration_since(*p).as_secs_f64() * 1000.0)
        .collect();
    let send_iv: Vec<f64> = sent
        .windows(2)
        .map(|w| w[1].0.duration_since(w[0].0).as_secs_f64() * 1000.0)
        .collect();
    let push_all: Vec<Instant> = ps.lock().unwrap().clone();
    let push_iv: Vec<f64> = push_all
        .windows(2)
        .map(|w| w[1].duration_since(w[0]).as_secs_f64() * 1000.0)
        .collect();

    println!("采集统计: 帧 {}  保活 {}  平均间隔 {:.2}ms", stats.frames, stats.keepalive_frames, stats.avg_interval_ms);
    println!("送帧入队: {} 帧   队列满丢旧帧: {}", push_all.len(), *dropped.lock().unwrap());
    report("采集送帧间隔", &push_iv);
    println!();
    println!("节拍器总拍数: {total}");
    println!("  发出帧    : {}（{:.1}%）", sent.len(), sent.len() as f64 / total.max(1) as f64 * 100.0);
    println!("  **空拍**  : {}（{:.1}%）  成串 {} 次，最长连续 {} 拍", empty.len(), empty.len() as f64 / total.max(1) as f64 * 100.0, runs, max_run);
    report("实际发送间隔（仅发出帧）", &send_iv);
    report("内容年龄（发送时刻 − 采集时刻）", &ages);

    println!("\n判读：");
    println!("  空拍 > 0 即证明两套时钟拍频 → 接收端看到停顿+跳变（光标晃动）。");
    println!("  空拍为 0 且内容年龄稳定 → 宿主侧已无结构性抖动，需转向接收端解码/渲染。");
}
