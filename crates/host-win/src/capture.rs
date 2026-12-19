
//! Windows 屏幕采集（Windows.Graphics.Capture / D3D11）。
//!
//! 目标：只抓"指定的那一块显示器"，并且从第一帧开始就带时间戳，
//! 这样后面的编码、网络、解码耗时才能分段归因。
//!
//! 关键点：
//! - 每块屏独立 CaptureItem / FramePool / Session，不共享；
//! - 用 `TryGetNextFrame` 轮询而非事件回调，避免跨线程事件复杂度（首版）；
//! - 帧面保持在 GPU（D3D11 表面），需要像素时才回读；
//! - 记录 `SystemRelativeTime`（系统时钟）与本地 QPC 两套时间戳。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::cursor::CursorPainter;
use crate::latency_probe;
use crate::readback::{analyze_surface, read_surface_bgra, FrameContent};
use windows::core::{factory, Interface};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_12_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

const D3D11_SDK_VERSION: u32 = 7;

/// 有客户端处于「控制本机」模式时，宿主**停止**把光标合成进画面。
///
/// 为什么：控制模式下接收端自己画零延迟本地光标（跟手，不随编码/网络抖动）。
/// 若宿主同时把系统光标画进视频，屏幕上会出现两个光标——视频里那个滞后
/// 150~300ms 一直在"追赶"，观感就是光标晃动/卡顿（2026-12-17 用户实测）。
/// 商用远控（ToDesk/Parsec）同样是在控制时隐藏远端光标、只画本地光标。
///
/// 由 `main.rs` 在收到 `hello-input` / `ctl-mode` / `stat.ctl` 时更新。
pub static SUPPRESS_CURSOR: AtomicBool = AtomicBool::new(false);

/// 采集统计：一次采集会话的实测结果。
#[derive(Debug, Clone, Default)]
pub struct CaptureStats {
    pub frames: u64,
    /// 静止保活补帧数：画面无变化时按目标帧率重复上一帧，**不计入 frames**，
    /// 以免「采集结束: N 帧 / X fps」被保活帧虚高。
    pub keepalive_frames: u64,
    pub first_frame_delay_ms: f64,
    pub avg_interval_ms: f64,
    pub max_interval_ms: f64,
    pub content_width: u32,
    pub content_height: u32,
    pub min_interval_ms: f64,
    /// 首帧内容自检（亮度）
    pub content: Option<FrameContent>,
    /// 实时链路的平均亮度（抽样）
    pub luma_avg: f64,
    /// 实时链路的非黑占比（抽样）
    pub non_black_ratio: f64,
    /// 导出的 NV12 帧路径（若请求）
    pub nv12_path: Option<String>,
}

/// 采集帧率诊断：抓取指定时长，把每一帧的到达时刻与帧间隔落盘，
/// 用于定位"丢帧发生在采集侧还是传输侧"。
///
/// 这是独立于 stream 链路的纯采集测量：跳过编码与 WebRTC，
/// 只记录 `TryGetNextFrame` 拿到帧的时刻。若这里就出现大间隔/丢帧，
/// 问题在 WGC 采集；若这里平滑，问题在后面的编码/传输。
pub fn diagnose_capture(
    bounds_x: i32,
    bounds_y: i32,
    width: u32,
    height: u32,
    duration_ms: u64,
    target_fps: u32,
    out_path: &Path,
) -> Result<String, String> {
    unsafe {
        let hmonitor = monitor_from_bounds(bounds_x, bounds_y, width, height);
        if hmonitor.0.is_null() {
            return Err("MonitorFromPoint 未返回有效 HMONITOR".into());
        }
        let (d3d_device, d3d_context, winrt_device) = create_device()?;
        let interop: IGraphicsCaptureItemInterop =
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| format!("获取 IGraphicsCaptureItemInterop 失败: {e}"))?;
        let item: GraphicsCaptureItem = interop
            .CreateForMonitor(hmonitor)
            .map_err(|e| format!("CreateForMonitor 失败: {e}"))?;
        let size = SizeInt32 { Width: width as i32, Height: height as i32 };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| format!("创建帧池失败: {e}"))?;
        let session = pool.CreateCaptureSession(&item).map_err(|e| format!("创建会话失败: {e}"))?;
        session.StartCapture().map_err(|e| format!("StartCapture 失败: {e}"))?;

        let start = Instant::now();
        let mut last_ts: Option<Instant> = None;
        let mut last_push: Option<Instant> = None;
        let mut accepted = 0u64;
        let mut skipped = 0u64;
        let min_interval = std::time::Duration::from_micros(1_000_000 / target_fps.max(1) as u64 * 9 / 10);
        let mut lines: Vec<String> = Vec::new();
        lines.push("idx\tarrival_ms\tinterval_ms\taccepted".to_string());

        while (start.elapsed().as_millis() as u64) < duration_ms {
            match pool.TryGetNextFrame() {
                Ok(_frame) => {
                    let now = Instant::now();
                    let interval = last_ts
                        .map(|t| now.duration_since(t).as_secs_f64() * 1000.0)
                        .unwrap_or(0.0);
                    last_ts = Some(now);
                    let accept = match last_push {
                        Some(lp) if now.duration_since(lp) < min_interval => false,
                        _ => true,
                    };
                    if accept {
                        last_push = Some(now);
                        accepted += 1;
                    } else {
                        skipped += 1;
                    }
                    lines.push(format!(
                        "{}\t{:.2}\t{:.2}\t{}",
                        accepted + skipped,
                        now.duration_since(start).as_secs_f64() * 1000.0,
                        interval,
                        accept
                    ));
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
        }
        let _ = session.Close();
        let _ = d3d_context;
        let _ = d3d_device;
        std::fs::write(out_path, lines.join("\n")).map_err(|e| format!("写诊断文件失败: {e}"))?;
        Ok(format!(
            "采集诊断完成：共拿到 {} 帧，接受 {accepted}，限速跳过 {skipped}，已写入 {}",
            accepted + skipped,
            out_path.display()
        ))
    }
}

/// 创建一个 D3D11 设备 + 立即上下文，并包装成 WinRT `IDirect3DDevice`（WGC 需要）。
unsafe fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice), String> {
    let feature_levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_12_0,
    ];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        Some(&feature_levels),
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        Some(&mut context),
    )
    .map_err(|e| format!("D3D11CreateDevice 失败: {e}"))?;
    let device = device.ok_or_else(|| "D3D11CreateDevice 未返回设备".to_string())?;
    let context = context.ok_or_else(|| "D3D11CreateDevice 未返回上下文".to_string())?;

    // D3D11 设备 -> DXGI 设备 -> WinRT IDirect3DDevice
    let dxgi_device = device
        .cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice>()
        .map_err(|e| format!("转换为 IDXGIDevice 失败: {e}"))?;
    let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
        .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice 失败: {e}"))?;
    let winrt_device = inspectable
        .cast::<IDirect3DDevice>()
        .map_err(|e| format!("转换为 IDirect3DDevice 失败: {e}"))?;
    Ok((device, context, winrt_device))
}

/// 按显示区域中心点定位 HMONITOR。
pub unsafe fn monitor_from_bounds(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> windows::Win32::Graphics::Gdi::HMONITOR {
    let cx = x + (width / 2) as i32;
    let cy = y + (height / 2) as i32;
    MonitorFromPoint(POINT { x: cx, y: cy }, MONITOR_DEFAULTTONEAREST)
}

/// 推进下一个发送槽位（绝对时间网格）。
///
/// 以「计划时刻 + 间隔」为基准，而不是「发送完成时刻 + 间隔」：
/// 单帧处理耗时（回读 + 光标合成 + 送编码器）因此不会累积进节拍，
/// 发送间隔保持恒定。光标是**发送前一刻**重画的，节拍恒定 = 光标匀速移动。
///
/// 落后超过一个间隔时重新对齐到 `now + slot`，**不追帧**——
/// 追帧会产生一串极短间隔，本身就是新的抖动源。
fn advance_due(due: Instant, now: Instant, slot: std::time::Duration) -> Instant {
    let next = due + slot;
    // 实际发送比计划晚得多时，若仍按网格走，下一次发送会紧跟其后
    // （间隔短于 slot/2，即"追帧"），本身就是新的抖动源 → 重新对齐。
    if next >= now + slot / 2 {
        next
    } else {
        now + slot
    }
}

/// 对指定显示器做一次采集探测：抓 N 秒，统计帧率与内容尺寸，并自检首帧亮度。
///
/// `dump_nv12`：若指定路径，则把首帧转成 NV12 落盘（供编码器输入）。
pub fn probe_capture(
    bounds_x: i32,
    bounds_y: i32,
    width: u32,
    height: u32,
    duration_ms: u64,
    dump_nv12: Option<&Path>,
) -> Result<CaptureStats, String> {
    unsafe {
        let hmonitor = monitor_from_bounds(bounds_x, bounds_y, width, height);
        if hmonitor.0.is_null() {
            return Err("MonitorFromPoint 未返回有效 HMONITOR".into());
        }

        let (d3d_device, d3d_context, winrt_device) = create_device()?;

        let interop: IGraphicsCaptureItemInterop =
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| format!("获取 IGraphicsCaptureItemInterop 失败: {e}"))?;
        let item: GraphicsCaptureItem = interop
            .CreateForMonitor(hmonitor)
            .map_err(|e| format!("CreateForMonitor 失败: {e}"))?;

        let size = SizeInt32 { Width: width as i32, Height: height as i32 };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| format!("创建 Direct3D11CaptureFramePool 失败: {e}"))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("创建 GraphicsCaptureSession 失败: {e}"))?;
        session
            .StartCapture()
            .map_err(|e| format!("StartCapture 失败: {e}"))?;

        let start = Instant::now();
        let mut stats = CaptureStats::default();
        let mut last_ts: Option<Instant> = None;
        let mut last_content = (width, height);

        while (start.elapsed().as_millis() as u64) < duration_ms {
            match pool.TryGetNextFrame() {
                Ok(frame) => {
                    let now = Instant::now();
                    if let Some(prev) = last_ts {
                        let interval = now.duration_since(prev).as_secs_f64() * 1000.0;
                        stats.avg_interval_ms = if stats.frames == 0 {
                            interval
                        } else {
                            stats.avg_interval_ms
                                + (interval - stats.avg_interval_ms) / (stats.frames as f64)
                        };
                        stats.max_interval_ms = stats.max_interval_ms.max(interval);
                        stats.min_interval_ms = if stats.min_interval_ms == 0.0 {
                            interval
                        } else {
                            stats.min_interval_ms.min(interval)
                        };
                    } else {
                        stats.first_frame_delay_ms = now.duration_since(start).as_secs_f64() * 1000.0;
                    }
                    last_ts = Some(now);
                    stats.frames += 1;
                    if let Ok(content) = frame.ContentSize() {
                        last_content = (content.Width as u32, content.Height as u32);
                    }

                    // 首帧做一次内容自检（亮度 + 可选导出 NV12）
                    if stats.content.is_none() {
                        if let Ok(surface) = frame.Surface() {
                            let want_nv12 = dump_nv12.is_some();
                            if let Ok((content, nv12, _bgra)) = analyze_surface(
                                &d3d_device,
                                &d3d_context,
                                &surface,
                                4,
                                want_nv12,
                                false,
                            ) {
                                stats.content = Some(content);
                                if let (Some(path), Some(buf)) = (dump_nv12, nv12) {
                                    if let Some(parent) = path.parent() {
                                        let _ = std::fs::create_dir_all(parent);
                                    }
                                    std::fs::write(path, &buf)
                                        .map_err(|e| format!("写 NV12 失败: {e}"))?;
                                    stats.nv12_path = Some(path.display().to_string());
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    // 没有新帧时短暂休眠，避免空转烧 CPU
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        }

        stats.content_width = last_content.0;
        stats.content_height = last_content.1;
        Ok(stats)
    }
}


/// 实时采集并把每帧的 **BGRA 原始像素**交给回调（供编码器消费）。
///
/// 与 `probe_capture` 的区别：本函数每帧都做回读，并附带亮度抽样统计，
/// 因此可以真正做到"采集 → 编码"连续流式处理。
/// **不在 Rust 侧做 BGRA→NV12 转换**——那曾是 175ms 的瓶颈，现由 ffmpeg SIMD 完成。
pub fn capture_stream<F>(
    bounds_x: i32,
    bounds_y: i32,
    width: u32,
    height: u32,
    duration_ms: u64,
    target_fps: u32,
    include_cursor: bool,
    latency_probe: bool,
    mut on_frame: F,
) -> Result<CaptureStats, String>
where
    F: FnMut(&[u8]) -> Result<(), String>,
{
    unsafe {
        let hmonitor = monitor_from_bounds(bounds_x, bounds_y, width, height);
        if hmonitor.0.is_null() {
            return Err("MonitorFromPoint 未返回有效 HMONITOR".into());
        }
        let (d3d_device, d3d_context, winrt_device) = create_device()?;
        let interop: IGraphicsCaptureItemInterop =
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| format!("获取 IGraphicsCaptureItemInterop 失败: {e}"))?;
        let item: GraphicsCaptureItem = interop
            .CreateForMonitor(hmonitor)
            .map_err(|e| format!("CreateForMonitor 失败: {e}"))?;
        let size = SizeInt32 { Width: width as i32, Height: height as i32 };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| format!("创建 Direct3D11CaptureFramePool 失败: {e}"))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("创建 GraphicsCaptureSession 失败: {e}"))?;
        // 光标合成走**自绘**（crate::cursor），WGC 自带合成恒关：
        // ① 系统在帧捕获瞬间合成光标，采样时刻与帧内容不对齐，运动时
        //   光标相对窗口漂移（接收端观感“晃动”）；
        // ② 系统合成帧与静止保活冲突：保活复用上一帧会把光标冻结在旧位置；
        // ③ 虚拟显示器上系统合成的光标位置有抖动（--no-cursor 对照实证过）。
        // 自绘在发送前一刻查询 GetCursorInfo，时间差最小且保活帧可重画。
        if let Err(e) = session.SetIsCursorCaptureEnabled(false) {
            eprintln!("[capture] 关闭 WGC 光标合成失败（忽略）: {e}");
        }
        session
            .StartCapture()
            .map_err(|e| format!("StartCapture 失败: {e}"))?;

        let start = Instant::now();
        let mut stats = CaptureStats::default();
        let mut last_ts: Option<Instant> = None;
        // 帧率限速：采集频率（显示器刷新率）常高于编码目标帧率，
        // 不限速会让编码器按错误的时间基播放，画面节奏失真。
        let min_interval = if target_fps > 0 {
            // **必须与 WebRTC 会话节拍器严格相等**（1/fps，不打任何折扣）。
            //
            // 历史包袱：这里曾打九折（30fps → 30ms），为的是让"相对限速"能稳定
            // 放行 60Hz 源的第 3 帧。改用绝对时间网格后已无量化问题，九折反而有害：
            // 采集以 33.2fps 生产，而会话节拍器以 30fps 消费，生产快 11% →
            // 送帧队列长期满载 → 满时丢的是**最新帧** → 屏幕 fps 恒定 30，
            // 但每帧"内容年龄"在 22~68ms 之间摆动（实测标准差 9.87ms），
            // 表现为光标移动忽快忽慢（2026-12-17 实测定位）。
            std::time::Duration::from_micros(1_000_000 / target_fps as u64)
        } else {
            std::time::Duration::from_micros(0)
        };
        // 发送节拍改用**绝对时间网格**（2026-12-17 修复光标晃动）。
        //
        // 原实现用"距上次发送是否 ≥ min_interval"做相对限速，且真实帧记
        // 「帧到达时刻」、保活帧记「发送完成时刻」，两套基准共用一个变量：
        //   ① 保活帧一推进基准，紧随其后的真实帧就被判"间隔不足"而丢弃
        //      （实测 4 秒内 186 张真实帧只发出 31 张）；
        //   ② 源帧间隔（实测 21.5ms）与目标间隔（30ms）不成整数比，
        //      相对限速会被量化成 43ms。
        // 两者叠加 → 发送间隔在 4~220ms 乱跳（标准差 65%）。光标是"发送前一刻"
        // 重画的，发送节奏不均 = 光标移动走走停停；且只在光标进入虚拟屏时可见
        // （区域外 locate 返回 None，不画光标）。
        let mut next_due: Option<Instant> = None;
        // 静止保活用的上一帧缓存（BGRA）。只有成功送出一帧后才有值。
        let mut last_bgra: Option<Vec<u8>> = None;
        // 自绘光标渲染器 + 合成缓冲（复用，避免每帧 8MB 分配）。
        // 光标不在采集区域时不发生整帧拷贝，直接发干净帧。
        let mut cursor_painter = CursorPainter::default();
        let mut cursor_scratch: Vec<u8> = Vec::new();
        // 保活间隔：未限帧（target_fps=0）时 min_interval 为 0，
        // 若直接拿它当保活阈值会每 2ms 补一帧，故退回 ~30fps。
        let keepalive_interval = if target_fps > 0 {
            min_interval
        } else {
            std::time::Duration::from_millis(33)
        };

        while (start.elapsed().as_millis() as u64) < duration_ms {
            match pool.TryGetNextFrame() {
                Ok(frame) => {
                    let now = Instant::now();
                    if let Some(prev) = last_ts {
                        let interval = now.duration_since(prev).as_secs_f64() * 1000.0;
                        stats.avg_interval_ms = if stats.frames == 0 {
                            interval
                        } else {
                            stats.avg_interval_ms
                                + (interval - stats.avg_interval_ms) / (stats.frames as f64)
                        };
                        stats.max_interval_ms = stats.max_interval_ms.max(interval);
                        stats.min_interval_ms = if stats.min_interval_ms == 0.0 {
                            interval
                        } else {
                            stats.min_interval_ms.min(interval)
                        };
                    } else {
                        stats.first_frame_delay_ms = now.duration_since(start).as_secs_f64() * 1000.0;
                    }
                    last_ts = Some(now);
                    stats.frames += 1;
                    if let Ok(content) = frame.ContentSize() {
                        stats.content_width = content.Width as u32;
                        stats.content_height = content.Height as u32;
                    }
                    // 限速：按绝对时间网格发帧。到点才送，未到点丢弃该帧。
                    let due = *next_due.get_or_insert(now);
                    if now < due {
                        continue;
                    }
                    if let Ok(surface) = frame.Surface() {
                        // BGRA 直出：色彩转换交给 ffmpeg 的 SIMD 路径，
                        // 这里只做回读 + 亮度抽样统计。
                        let (content, bgra) =
                            read_surface_bgra(&d3d_device, &d3d_context, &surface, 16)?;
                        if content.sampled > 0 {
                            stats.luma_avg = content.luma_avg;
                            stats.non_black_ratio = content.non_black_ratio;
                        }
                        // 干净帧（无光标）缓存供保活重画；发送前一刻合成
                        // 光标 → 光标位置与帧内容时间差最小（拖动不漂移）。
                        // 探针色块只能画在"本次发送的副本"上，绝不能进干净帧缓存，
                        // 否则保活帧会带旧时间戳反复发送，延迟读数虚高。
                        //
                        // 控制模式下宿主不画光标（见 SUPPRESS_CURSOR）：
                        // 接收端画零延迟本地光标，避免"视频光标 + 本地光标"双光标。
                        let draw_cursor =
                            include_cursor && !SUPPRESS_CURSOR.load(Ordering::Relaxed);
                        let send: &[u8] = if latency_probe {
                            if cursor_scratch.len() != bgra.len() {
                                cursor_scratch.clear();
                                cursor_scratch.resize(bgra.len(), 0);
                            }
                            cursor_scratch.copy_from_slice(&bgra);
                            if draw_cursor {
                                cursor_painter.blit(
                                    &mut cursor_scratch,
                                    width as usize,
                                    height as usize,
                                    bounds_x,
                                    bounds_y,
                                );
                            }
                            latency_probe::stamp(
                                &mut cursor_scratch,
                                width as usize,
                                height as usize,
                                latency_probe::host_ms(),
                            );
                            &cursor_scratch[..]
                        } else if draw_cursor {
                            match cursor_painter.render(
                                &mut cursor_scratch,
                                &bgra,
                                width as usize,
                                height as usize,
                                bounds_x,
                                bounds_y,
                            ) {
                                Some(p) => p,
                                None => &bgra[..],
                            }
                        } else {
                            &bgra[..]
                        };
                        on_frame(send)?;
                        // 推进网格：以「计划时刻 + 间隔」为下一个槽位，保持恒定节拍。
                        next_due = Some(advance_due(due, Instant::now(), keepalive_interval));
                        last_bgra = Some(bgra);   // 缓存供静止保活重复送帧
                    }
                }
                Err(_) => {
                    // 静止保活（2026-11-21 实测修复）：
                    // WGC 只在画面内容变化时给帧，完全静止时永不回调。
                    // 没有保活的话编码→RTP→接收端上屏全部停摆，接收端 fps 随画面动静
                    // 在 0~30 之间大幅波动，还会反复触发低帧自愈造成周期性黑屏。
                    // 这里按目标帧率重复上一帧：编码器对相同帧只输出极小的 skip P 帧，
                    // 码率几乎不增，但接收端能维持恒定帧率与即时的交互回显。
                    // 自绘光标在保活帧上**按当前位置重画**：画面静止时鼠标
                    // 依然 30fps 流畅移动（WGC 系统合成做不到这一点）。
                    // 保活与真实帧共用同一个绝对时间网格：到点才补，
                    // 因此两者交替时发送间隔依然恒定（这是光标匀速移动的前提）。
                    if let Some(buf) = &last_bgra {
                        let now = Instant::now();
                        let due = *next_due.get_or_insert(now);
                        if now >= due {
                            // 保活帧同样按当前位置重画光标 / 重新打探针时间戳
                            // （时间戳必须是"现在"，不能是上一帧的）。
                            let draw_cursor =
                                include_cursor && !SUPPRESS_CURSOR.load(Ordering::Relaxed);
                            let send: &[u8] = if latency_probe {
                                if cursor_scratch.len() != buf.len() {
                                    cursor_scratch.clear();
                                    cursor_scratch.resize(buf.len(), 0);
                                }
                                cursor_scratch.copy_from_slice(buf);
                                if draw_cursor {
                                    cursor_painter.blit(
                                        &mut cursor_scratch,
                                        width as usize,
                                        height as usize,
                                        bounds_x,
                                        bounds_y,
                                    );
                                }
                                latency_probe::stamp(
                                    &mut cursor_scratch,
                                    width as usize,
                                    height as usize,
                                    latency_probe::host_ms(),
                                );
                                &cursor_scratch[..]
                            } else if draw_cursor {
                                match cursor_painter.render(
                                    &mut cursor_scratch,
                                    buf,
                                    width as usize,
                                    height as usize,
                                    bounds_x,
                                    bounds_y,
                                ) {
                                    Some(p) => p,
                                    None => &buf[..],
                                }
                            } else {
                                &buf[..]
                            };
                            on_frame(send)?;
                            stats.keepalive_frames += 1;
                            next_due =
                                Some(advance_due(due, Instant::now(), keepalive_interval));
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        }
        Ok(stats)
    }
}
