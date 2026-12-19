//! 虚拟屏帧内是否已含系统光标 —— 决定性探针（2026-12-17）。
//!
//! 背景：接收端反馈「鼠标一进入虚拟屏就晃动」。自绘光标（`cursor.rs`）在发送前
//! 按 `GetCursorInfo` 把光标画到帧上；**若 WGC 帧里已经含有驱动/DWM 渲染的光标**，
//! 就会出现两个光标（帧内一个、自绘一个），两者采样时刻不同 → 观感晃动。
//!
//! 方法：在同一块虚拟屏上先后开两个采集会话
//!   - 阶段 1：`SetIsCursorCaptureEnabled(false)`（**生产配置**）
//!   - 阶段 2：`SetIsCursorCaptureEnabled(true)`（**对照组**，验证检测方法有效）
//! 每阶段把真实鼠标依次移到虚拟屏内 A、B 两点，各取"最后一帧"，
//! 比较 A/B 邻域与对照区的像素差：
//!   - A、B 邻域有差、对照区无差 → **帧内含光标**（自绘会产生双光标）
//!   - 三者都无差 → 帧内不含光标（自绘是唯一光标来源）
//!   - 移动后根本没有新帧 → 光标移动不产生新帧（同样说明帧内不含光标）
//!
//! 运行：`source scripts/env.sh && cargo run --release -p remote-screen-host-win --example verify_frame_cursor`

use std::time::Duration;

use remote_screen_host_win::capture::monitor_from_bounds;
use remote_screen_host_win::displays::enumerate_displays;
use remote_screen_host_win::input::init_dpi_awareness;
use remote_screen_host_win::readback::read_surface_bgra;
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
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

const D3D11_SDK_VERSION: u32 = 7;
/// 邻域半边长（像素）。光标位图通常 32x32，40 足够覆盖且不会误纳其它元素。
const HALF: i32 = 40;
/// 判定"该像素变了"的单通道阈值。
const DIFF_THRESHOLD: i32 = 24;
/// 判定"邻域内出现了光标"的像素数阈值。
const CURSOR_PIXELS: usize = 20;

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

/// 排空帧池，返回最后一张帧的 BGRA 与本次排到的帧数。
fn drain_last(
    pool: &Direct3D11CaptureFramePool,
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
) -> (Option<Vec<u8>>, usize) {
    let mut last = None;
    let mut n = 0;
    for _ in 0..16 {
        match pool.TryGetNextFrame() {
            Ok(frame) => {
                if let Ok(surface) = frame.Surface() {
                    if let Ok((_c, bgra)) = unsafe { read_surface_bgra(dev, ctx, &surface, 16) } {
                        last = Some(bgra);
                        n += 1;
                    }
                }
            }
            Err(_) => break,
        }
    }
    (last, n)
}

/// 以 (cx,cy) 为中心、半边长 HALF 的窗口内，统计 a/b 两帧差异超过阈值的像素数。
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

struct Phase {
    frames_a: usize,
    frames_b: usize,
    diff_a: Option<usize>,
    diff_b: Option<usize>,
    diff_ctrl: Option<usize>,
}

fn run_phase(
    bx: i32,
    by: i32,
    w: u32,
    h: u32,
    capture_cursor: bool,
) -> Result<Phase, String> {
    unsafe {
        let hmonitor = monitor_from_bounds(bx, by, w, h);
        if hmonitor.0.is_null() {
            return Err("MonitorFromPoint 未返回有效 HMONITOR".into());
        }
        let (dev, ctx, winrt) = create_device()?;
        let interop: IGraphicsCaptureItemInterop =
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| format!("获取 IGraphicsCaptureItemInterop 失败: {e}"))?;
        let item: GraphicsCaptureItem = interop
            .CreateForMonitor(hmonitor)
            .map_err(|e| format!("CreateForMonitor 失败: {e}"))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            SizeInt32 { Width: w as i32, Height: h as i32 },
        )
        .map_err(|e| format!("创建帧池失败: {e}"))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("创建会话失败: {e}"))?;
        session
            .SetIsCursorCaptureEnabled(capture_cursor)
            .map_err(|e| format!("SetIsCursorCaptureEnabled({capture_cursor}) 失败: {e}"))?;
        session
            .StartCapture()
            .map_err(|e| format!("StartCapture 失败: {e}"))?;

        // 预热：拿首帧
        std::thread::sleep(Duration::from_millis(400));
        let _ = drain_last(&pool, &dev, &ctx);

        // 帧坐标下的三个点：A、B 为光标落点，ctrl 为对照区（两帧都不应有光标）
        let (ax, ay) = (w as i32 / 4, h as i32 / 4);
        let (bx2, by2) = (w as i32 * 3 / 4, h as i32 * 3 / 4);
        let (cx, cy) = (w as i32 / 2, h as i32 / 2);

        // 移到 A
        SetCursorPos(bx + ax, by + ay);
        std::thread::sleep(Duration::from_millis(300));
        let (fa, frames_a) = drain_last(&pool, &dev, &ctx);

        // 移到 B
        SetCursorPos(bx + bx2, by + by2);
        std::thread::sleep(Duration::from_millis(300));
        let (fb, frames_b) = drain_last(&pool, &dev, &ctx);

        let _ = session.Close();

        let (diff_a, diff_b, diff_ctrl) = match (&fa, &fb) {
            (Some(a), Some(b)) => (
                Some(region_diff(a, b, w as usize, h as usize, ax, ay)),
                Some(region_diff(a, b, w as usize, h as usize, bx2, by2)),
                Some(region_diff(a, b, w as usize, h as usize, cx, cy)),
            ),
            _ => (None, None, None),
        };

        Ok(Phase { frames_a, frames_b, diff_a, diff_b, diff_ctrl })
    }
}

fn main() {
    init_dpi_awareness();

    let displays = enumerate_displays();
    println!("=== 虚拟屏帧内光标探针 ===");
    let target = displays
        .iter()
        .filter(|d| d.is_virtual && d.is_active && d.mode.width > 0 && d.mode.height > 0)
        .max_by_key(|d| {
            // 优先 MttVDD（当前在用的虚拟屏），其次面积最大者
            let mtt = d.adapter_device_id.to_ascii_uppercase().contains("MTTVD") as u64;
            mtt * 1_000_000_000 + d.mode.width as u64 * d.mode.height as u64
        })
        .cloned();

    let Some(t) = target else {
        println!("未找到已点亮的虚拟屏，探针无法运行。");
        println!("请先确认虚拟屏处于点亮状态（rs-host displays 中虚拟屏应有分辨率）。");
        std::process::exit(2);
    };

    println!(
        "采集目标: {} {}x{}  位置 ({},{})",
        t.device_path, t.mode.width, t.mode.height, t.bounds.x, t.bounds.y
    );

    let origin = {
        let mut p = POINT::default();
        unsafe { let _ = GetCursorPos(&mut p); }
        p
    };
    println!("原始鼠标位置 ({},{})，结束后恢复", origin.x, origin.y);

    let (bx, by, w, h) = (t.bounds.x, t.bounds.y, t.mode.width, t.mode.height);

    let mut verdict_production = "无法判定";
    for (capture_cursor, label) in [(false, "生产配置 SetIsCursorCaptureEnabled(false)"), (true, "对照组 SetIsCursorCaptureEnabled(true)")] {
        println!("\n--- 阶段：{label} ---");
        match run_phase(bx, by, w, h, capture_cursor) {
            Ok(p) => {
                println!("  移到 A 后新帧数: {}   移到 B 后新帧数: {}", p.frames_a, p.frames_b);
                match (p.diff_a, p.diff_b, p.diff_ctrl) {
                    (Some(da), Some(db), Some(dc)) => {
                        println!("  A 邻域差异像素: {da}");
                        println!("  B 邻域差异像素: {db}");
                        println!("  对照区差异像素: {dc}");
                        let has_cursor = da > CURSOR_PIXELS && db > CURSOR_PIXELS && dc < CURSOR_PIXELS;
                        let text = if has_cursor {
                            "帧内含光标（光标移动会改变帧内容）"
                        } else {
                            "帧内不含光标"
                        };
                        println!("  判定: {text}");
                        if !capture_cursor {
                            verdict_production = text;
                        }
                    }
                    _ => {
                        println!("  移动光标后没有拿到可比的两帧（无新帧）");
                        println!("  判定: 光标移动不产生新帧 → 帧内不含光标");
                        if !capture_cursor {
                            verdict_production = "帧内不含光标（移动光标不产生新帧）";
                        }
                    }
                }
            }
            Err(e) => {
                println!("  阶段失败: {e}");
                if !capture_cursor {
                    verdict_production = "探针执行失败";
                }
            }
        }
    }

    // 恢复鼠标位置，避免打断用户
    unsafe { let _ = SetCursorPos(origin.x, origin.y); }

    println!("\n=== 结论 ===");
    println!("生产配置（关闭 WGC 光标合成）下：{verdict_production}");
    if verdict_production.starts_with("帧内含光标") {
        println!("→ 自绘光标会与帧内光标构成**双光标**，且两者采样时刻不同 —— 这就是「进入虚拟屏就晃动」的根因。");
        println!("→ 修复方向：去掉其中一个光标来源（不再自绘 / 或让帧内不带光标）。");
    } else if verdict_production.starts_with("帧内不含光标") {
        println!("→ 自绘是唯一光标来源，双光标假设被证伪，晃动另有原因。");
    } else {
        println!("→ 探针未能给出确定结论，需人工复核。");
    }
}
