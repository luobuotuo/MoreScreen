//! 宿主全链路节拍探针（2026-12-17 第二轮，定位"真机仍卡顿"）。
//!
//! 上轮 `verify_cursor_jitter` 的 `on_frame` 是空回调，**没有把编码器和
//! WebRTC 节拍器放进回路**，只证明了"采集侧发帧节奏均匀"。真机仍卡顿，
//! 说明抖动在下游。本探针按生产配置串起完整宿主链路：
//!
//!   采集(30ms 网格) → push_frame(sync_channel 容量 2，满则丢**新**帧)
//!     → 写线程 → ffmpeg(QSV) → 读线程 → read_chunks → rtc.push_frame
//!     → 会话节拍器(33.3ms 绝对节拍，每拍取一帧)
//!
//! 关键指标不是"fps 是否恒定"，而是**内容年龄**（发送时刻 − 该帧采集时刻）：
//! fps 恒定但内容年龄忽大忽小 → 屏幕上光标移动速度不均匀 = 卡顿。
//!
//! 首轮实测发现编码器启动后有约 2.5s 的预热停顿（期间 100% 丢帧），
//! 因此本版把**预热期与稳态分开统计**，并按 FIFO 把每个 AU 与真正产生它的
//! 那一帧配对（QSV async_depth=1 会让输出滞后一帧）。
//!
//! 运行：`source scripts/env.sh && cargo run --release -p remote-screen-host-win --example verify_pipeline_cadence`

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use remote_screen_host_win::capture::capture_stream;
use remote_screen_host_win::displays::enumerate_displays;
use remote_screen_host_win::encode::{detect_encoder, EncodeConfig, FfmpegEncoder};
use remote_screen_host_win::input::init_dpi_awareness;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

const SPEED_PX_S: i32 = 600;
const DURATION_MS: u64 = 9000;
/// 预热期：编码器（QSV）启动后要初始化并吐首帧，这段时间的丢帧属于启动成本，
/// 不代表稳态。首轮实测把预热算进去，得出"41% 丢帧"的错误结论。
const WARMUP_MS: u64 = 3000;
const FPS: u32 = 30;
const BITRATE_KBPS: u32 = 1500;
/// 与 webrtc.rs 一致：会话节拍器间隔与送帧队列容量。
const PACER_MS: f64 = 1000.0 / FPS as f64;
const QUEUE_CAP: usize = 2;

fn cursor_pos() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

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

fn resolve_ffmpeg() -> String {
    if let Ok(p) = std::env::var("RS_FFMPEG") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    let local = "tools/ffmpeg/bin/ffmpeg.exe";
    if std::path::Path::new(local).exists() {
        return local.to_string();
    }
    "ffmpeg".to_string()
}

fn intervals_ms(times: &[Instant]) -> Vec<f64> {
    times
        .windows(2)
        .map(|w| w[1].duration_since(w[0]).as_secs_f64() * 1000.0)
        .collect()
}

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
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = s[s.len() / 2];
    let p95 = s[(s.len() * 95 / 100).min(s.len() - 1)];
    println!(
        "{title}\n    均值 {mean:.2}  标准差 {sd:.2}（{:.0}%）  最小 {min:.2}  最大 {max:.2}  p50 {p50:.2}  p95 {p95:.2}",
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
    let ffmpeg = resolve_ffmpeg();
    let encoder = detect_encoder(&ffmpeg);

    println!("=== 宿主全链路节拍探针 ===");
    println!("采集目标: {} {}x{} 位置 ({},{})", t.device_path, w, h, bx, by);
    println!("编码器  : {encoder}  {FPS}fps / {BITRATE_KBPS}kbps / GOP {FPS}");
    println!("模拟速度: {SPEED_PX_S} px/s   时长: {DURATION_MS}ms   预热: {WARMUP_MS}ms\n");

    let cfg = EncodeConfig {
        width: w,
        height: h,
        fps: FPS,
        bitrate_kbps: BITRATE_KBPS,
        gop: FPS,
        pix_fmt: "bgra".into(),
    };
    let mut enc = match FfmpegEncoder::start(&cfg, &ffmpeg, &encoder) {
        Ok(e) => e,
        Err(e) => {
            println!("编码器启动失败: {e}");
            std::process::exit(4);
        }
    };

    let origin = cursor_pos();
    unsafe {
        let _ = SetCursorPos(bx + 60, by + h as i32 / 2);
    }
    std::thread::sleep(Duration::from_millis(200));

    let attempt_times = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Instant>::new()));
    let queued_times = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Instant>::new()));
    let au_times = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Instant>::new()));
    let au_per_push = std::sync::Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));

    let mover = std::thread::spawn(move || {
        let tick = Duration::from_millis(8);
        let t0 = Instant::now();
        let mut carry = 0.0f64;
        loop {
            if t0.elapsed() > Duration::from_millis(DURATION_MS) {
                break;
            }
            carry += SPEED_PX_S as f64 * tick.as_secs_f64();
            let step = carry.floor() as i32;
            if step > 0 {
                move_rel(step, 0);
                carry -= step as f64;
            }
            std::thread::sleep(tick);
        }
    });

    let (at, qt, au, app) = (
        attempt_times.clone(),
        queued_times.clone(),
        au_times.clone(),
        au_per_push.clone(),
    );
    let res = capture_stream(bx, by, w, h, DURATION_MS, FPS, true, false, |bgra| {
        let now = Instant::now();
        at.lock().unwrap().push(now);
        if enc.push_frame(bgra)? {
            qt.lock().unwrap().push(now);
        }
        let chunks = enc.read_chunks()?;
        app.lock().unwrap().push(chunks.len());
        for _ in 0..chunks.len() {
            au.lock().unwrap().push(Instant::now());
        }
        Ok(())
    });

    let _ = mover.join();
    unsafe {
        let _ = SetCursorPos(origin.x, origin.y);
    }

    let attempts = attempt_times.lock().unwrap().clone();
    let queued = queued_times.lock().unwrap().clone();
    let aus = au_times.lock().unwrap().clone();
    let au_per_push = au_per_push.lock().unwrap().clone();

    match res {
        Ok(stats) => println!(
            "采集完成：WGC 真实帧 {} / 保活帧 {} / 送帧尝试 {} / 入队 {} / 编码输出 {} AU",
            stats.frames,
            stats.keepalive_frames,
            attempts.len(),
            queued.len(),
            aus.len()
        ),
        Err(e) => println!("采集失败: {e}"),
    }
    if attempts.is_empty() {
        println!("无送帧样本。");
        return;
    }

    // ---- 时间线：定位预热停顿发生在哪一段 ----
    let t0 = attempts[0];
    let total_ms = attempts
        .last()
        .unwrap()
        .duration_since(t0)
        .as_secs_f64()
        * 1000.0;
    let bucket_ms = 500.0;
    let n_buckets = (total_ms / bucket_ms).ceil() as usize + 1;
    let mut b_att = vec![0usize; n_buckets];
    let mut b_au = vec![0usize; n_buckets];
    for t in &attempts {
        let i = (t.duration_since(t0).as_secs_f64() * 1000.0 / bucket_ms) as usize;
        if i < n_buckets {
            b_att[i] += 1;
        }
    }
    for t in &aus {
        let i = (t.duration_since(t0).as_secs_f64() * 1000.0 / bucket_ms) as usize;
        if i < n_buckets {
            b_au[i] += 1;
        }
    }
    println!("\n[0] 时间线（每 {bucket_ms:.0}ms 一格：送帧尝试 / 编码输出 AU）");
    for i in 0..n_buckets {
        let tag = if (i as f64 * bucket_ms) < WARMUP_MS as f64 {
            "预热"
        } else {
            "稳态"
        };
        println!(
            "    {:>5.0}ms [{tag}]  送帧 {:>3}  AU {:>3}",
            i as f64 * bucket_ms,
            b_att[i],
            b_au[i]
        );
    }

    // ---- 稳态窗口 ----
    let steady_from = t0 + Duration::from_millis(WARMUP_MS);
    let s_att: Vec<Instant> = attempts.iter().copied().filter(|t| *t >= steady_from).collect();
    let s_queued: Vec<Instant> = queued.iter().copied().filter(|t| *t >= steady_from).collect();
    let s_au: Vec<Instant> = aus.iter().copied().filter(|t| *t >= steady_from).collect();
    let steady_secs = (total_ms - WARMUP_MS as f64).max(1.0) / 1000.0;

    println!("\n===== 稳态（{WARMUP_MS}ms 之后，约 {steady_secs:.1}s）=====");
    println!("\n[1] 采集送帧节拍（ms）");
    report("    送帧尝试间隔", &intervals_ms(&s_att));
    let dropped = s_att.len().saturating_sub(s_queued.len());
    println!(
        "    尝试 {} 次 / 入队 {} 次 / **编码器背压丢帧 {} 次（{:.1}%）**",
        s_att.len(),
        s_queued.len(),
        dropped,
        if s_att.is_empty() {
            0.0
        } else {
            dropped as f64 / s_att.len() as f64 * 100.0
        }
    );
    println!(
        "    实际送帧率 {:.1} fps（目标 {FPS}）",
        s_queued.len() as f64 / steady_secs
    );

    println!("\n[2] 编码器输出节拍（ms）");
    report("    AU 间隔", &intervals_ms(&s_au));
    println!(
        "    实际编码帧率 {:.1} fps",
        s_au.len() as f64 / steady_secs
    );

    // FIFO 配对：第 i 个 AU 对应第 i 个入队帧（QSV async_depth=1 输出滞后一帧）
    let pair_n = s_au.len().min(s_queued.len());
    let enc_delay: Vec<f64> = (0..pair_n)
        .map(|i| s_au[i].duration_since(s_queued[i]).as_secs_f64() * 1000.0)
        .collect();
    println!("\n[3] 编码延迟（AU 时刻 − 产生它的帧入队时刻，ms）");
    report("    延迟", &enc_delay);

    let mut hist = [0usize; 4];
    for &n in &au_per_push {
        hist[n.min(3)] += 1;
    }
    println!(
        "    每次送帧读到的 AU 数分布: 0个={} 1个={} 2个={} 3+个={}",
        hist[0], hist[1], hist[2], hist[3]
    );

    // ---- [4] 节拍器模拟：内容年龄 ----
    if pair_n < 5 {
        println!("\n[4] AU 样本不足，跳过节拍器模拟。");
        return;
    }
    let p0 = s_au[0];
    let mut queue: VecDeque<Instant> = VecDeque::new();
    let mut next_au = 0usize;
    let mut sends: Vec<(Instant, f64)> = Vec::new();
    let mut pacer_dropped = 0usize;
    let mut empty_ticks = 0usize;
    let mut ticks = 0usize;
    let end_ms = s_au[pair_n - 1].duration_since(p0).as_secs_f64() * 1000.0;
    let mut k = 1u64;
    loop {
        let tick_ms = k as f64 * PACER_MS;
        if tick_ms > end_ms {
            break;
        }
        let tick_t = p0 + Duration::from_secs_f64(tick_ms / 1000.0);
        while next_au < pair_n && s_au[next_au] <= tick_t {
            if queue.len() >= QUEUE_CAP {
                queue.pop_front(); // 生产语义：满了丢**最旧**帧（保留最新）
                pacer_dropped += 1;
            }
            queue.push_back(s_queued[next_au]);
            next_au += 1;
        }
        ticks += 1;
        match queue.pop_front() {
            Some(content_t) => {
                let age = tick_t.duration_since(content_t).as_secs_f64() * 1000.0;
                sends.push((tick_t, age));
            }
            None => empty_ticks += 1,
        }
        k += 1;
    }

    let send_times: Vec<Instant> = sends.iter().map(|s| s.0).collect();
    let ages: Vec<f64> = sends.iter().map(|s| s.1).collect();
    println!("\n[4] 会话节拍器模拟（{PACER_MS:.2}ms 绝对节拍，队列容量 {QUEUE_CAP}，每拍取一帧）");
    report("    发送间隔", &intervals_ms(&send_times));
    report("    **内容年龄**（发送时刻 − 该帧采集时刻）", &ages);
    println!(
        "    节拍 {ticks} 次：发出 {} 帧 / 空拍 {empty_ticks} 次 / 队列满丢弃 {pacer_dropped} 帧（{:.1}%）",
        sends.len(),
        if ticks > 0 {
            pacer_dropped as f64 / ticks as f64 * 100.0
        } else {
            0.0
        }
    );

    println!("\n=== 判定 ===");
    let (_, send_sd) = mean_std(&intervals_ms(&send_times));
    let (age_mean, age_sd) = mean_std(&ages);
    println!(
        "→ 发送节拍标准差 {send_sd:.2}ms：{}",
        if send_sd < 3.0 { "均匀" } else { "**不均匀**" }
    );
    println!(
        "→ 内容年龄 均值 {age_mean:.1}ms / 标准差 {age_sd:.2}ms：{}",
        if age_sd < 8.0 {
            "稳定（运动速度均匀）"
        } else {
            "**波动大 → 屏幕上光标移动忽快忽慢 = 卡顿**"
        }
    );
    if dropped > 0 {
        println!("→ 编码器背压丢帧 {dropped} 次：编码器吞吐跟不上目标帧率");
    }
}
