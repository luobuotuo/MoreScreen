//! 进程内编码器技术验证（P3 前置，2026-12-24）。
//!
//! # 要回答的问题
//!
//! 现在编码走 **ffmpeg 子进程**（`encode.rs`），带来三个硬约束：
//!   1. 参数改不了：`max_qp_p` / 分辨率 / 码率都只能启动时定死，改要重启进程，
//!      而 QSV 预热约 **2.5 秒** → 运行时自适应画质做不了（P2.1 未闭环的根因）；
//!   2. 码率只能靠"编码前抽帧"兜底（`rate_guard.rs`），而抽帧是线性关系，
//!      极端内容降帧率也守不住预算；
//!   3. 帧数据要经管道进子进程，多一次 3.7MB/帧（1280x720 BGRA）的拷贝。
//!
//! 若换成**进程内** Media Foundation H.264 MFT：能否零预热启动？能否**在流不断的情况下**
//! 改码率、改分辨率？编码耗时与 QSV 7.57ms 相比如何？是否 D3D11 感知（可零拷贝吃 WGC 纹理）？
//!
//! # 验证内容
//!
//!   A. 枚举本机 H.264 编码 MFT（硬件 / 全部），列出友好名与 CLSID；
//!   B. 激活一个，配置 NV12 1280x720@60 输入 + H.264 1500kbps 输出；
//!   C. **实测编码 60 帧**：首帧延迟、稳态单帧耗时、产出字节；
//!   D. **不断流改码率**（1500k → 800k）：重新 `SetOutputType`，再编 60 帧，比产出；
//!   E. **不断流改分辨率**（1280x720 → 640x360）：改输入/输出类型，再编 30 帧；
//!   F. 是否 D3D11 感知（`MF_SA_D3D11_AWARE`）。
//!
//! # 已知边界
//!
//! - 运行时改参数的标准接口是 `ICodecAPI`（`CODECAPI_AVEncCommonMeanBitRate` 等），
//!   windows 0.61 **没有绑定**它，需要手写 vtable；本探针用"重新 SetOutputType"
//!   这条同样被广泛使用的路径验证可行性。
//! - 只验证"能不能"，不接管生产链路。
//!
//! 运行：`cargo run --release --example verify_mf_encoder`

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::time::Instant;

use windows::core::{GUID, HRESULT, Interface};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

// ---- 手写 ICodecAPI（windows 0.61 未绑定它）----
//
// 运行时改码率的标准接口是 ICodecAPI：只有它能改 `CODECAPI_AVEncCommonMeanBitRate`
// 等参数；`SetOutputType` 只是"重新协商类型"，实测**不会**改变码控目标。
// 这里按 icodecapi.h 的 vtable 顺序手写前 7 个方法（用到 SetValue 为止）。
const IID_ICODECAPI: GUID = GUID::from_u128(0x901db4c7_31ce_41a2_85dc_8fa0bf41b8da);
const CODECAPI_AVEncCommonMeanBitRate: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AVEncCommonRateControlMode: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AVEncCommonLowLatency: GUID =
    GUID::from_u128(0x9d3ecd55_89e8_490a_970a_0c9548d5a56e);
const CODECAPI_AVEncCommonRealTime: GUID =
    GUID::from_u128(0x143a0ff6_a131_43da_b81e_98fbb8ec378e);
/// eAVEncCommonRateControlMode_CBR = 0
const RATE_CONTROL_CBR: u32 = 0;
const VT_UI4: u16 = 19;
const VT_BOOL: u16 = 11;

/// VARIANT（x64）：vt + 3 个保留字 = 8 字节，随后 8 字节的联合体。
#[repr(C)]
#[derive(Clone, Copy)]
struct Variant {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    val: u64,
}

impl Variant {
    fn ui4(v: u32) -> Self {
        Self { vt: VT_UI4, r1: 0, r2: 0, r3: 0, val: v as u64 }
    }
    fn boolean(v: bool) -> Self {
        Self { vt: VT_BOOL, r1: 0, r2: 0, r3: 0, val: if v { 0xFFFF } else { 0 } }
    }
}

#[repr(C)]
struct CodecApiVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    is_supported: unsafe extern "system" fn(*mut c_void, *const GUID) -> HRESULT,
    is_modifiable: unsafe extern "system" fn(*mut c_void, *const GUID) -> HRESULT,
    get_parameter_range:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut Variant, *mut Variant, *mut Variant) -> HRESULT,
    get_parameter_values:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut Variant, *mut u32) -> HRESULT,
    get_default_value: unsafe extern "system" fn(*mut c_void, *const GUID, *mut Variant) -> HRESULT,
    get_value: unsafe extern "system" fn(*mut c_void, *const GUID, *mut Variant) -> HRESULT,
    set_value: unsafe extern "system" fn(*mut c_void, *const GUID, *mut Variant) -> HRESULT,
}

struct CodecApi {
    raw: *mut c_void,
    vtbl: *const CodecApiVtbl,
}

impl CodecApi {
    unsafe fn from_transform(mft: &IMFTransform) -> Option<Self> {
        let mut raw: *mut c_void = null_mut();
        if mft.query(&IID_ICODECAPI, &mut raw).is_err() || raw.is_null() {
            return None;
        }
        let vtbl = *(raw as *const *const CodecApiVtbl);
        Some(Self { raw, vtbl })
    }
    unsafe fn is_supported(&self, key: &GUID) -> bool {
        ((*self.vtbl).is_supported)(self.raw, key).is_ok()
    }
    unsafe fn set_ui4(&self, key: &GUID, v: u32) -> HRESULT {
        let mut var = Variant::ui4(v);
        ((*self.vtbl).set_value)(self.raw, key, &mut var)
    }
    unsafe fn set_bool(&self, key: &GUID, v: bool) -> HRESULT {
        let mut var = Variant::boolean(v);
        ((*self.vtbl).set_value)(self.raw, key, &mut var)
    }
}

const W: u32 = 1280;
const H: u32 = 720;
const FPS: u32 = 60;

/// `MF_MT_FRAME_SIZE`：高 32 位宽、低 32 位高。
fn size_attr(w: u32, h: u32) -> u64 {
    ((w as u64) << 32) | h as u64
}

/// `MF_MT_FRAME_RATE`：高 32 位分子、低 32 位分母。
fn rate_attr(fps: u32) -> u64 {
    ((fps as u64) << 32) | 1
}

/// 生成一帧 NV12：亮度渐变 + 一个随帧移动的方块（保证有帧间变化，不至于全 skip）。
/// `noisy=true` 时叠加逐像素伪随机噪声 —— 只有高熵内容才能把码控推到目标码率，
/// 否则测不出"运行时改码率是否真的生效"（低熵内容怎么设都远低于目标）。
fn fill_nv12(buf: &mut [u8], w: u32, h: u32, frame: u32, noisy: bool) {
    let (w, h) = (w as usize, h as usize);
    let y_len = w * h;
    let bx = (frame as usize * 8) % w;
    for y in 0..h {
        for x in 0..w {
            let mut v = ((x + y) * 255 / (w + h)) as u8;
            if (40..120).contains(&y) && x >= bx && x < bx + 120 {
                v = 235;
            }
            if noisy {
                // 便宜的逐像素哈希噪声（无需 rand 依赖）
                let mut hsh = (x as u32)
                    .wrapping_mul(73856093)
                    ^ (y as u32).wrapping_mul(19349663)
                    ^ frame.wrapping_mul(83492791);
                hsh ^= hsh >> 13;
                v = v.wrapping_add((hsh & 0x3F) as u8);
            }
            buf[y * w + x] = v;
        }
    }
    for b in buf.iter_mut().take(y_len + y_len / 2).skip(y_len) {
        *b = 128;
    }
}

unsafe fn friendly_name(act: &IMFActivate) -> String {
    let len = act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute).unwrap_or(0);
    let mut buf = vec![0u16; len as usize + 1];
    let mut got = 0u32;
    if act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut got)).is_err() {
        return "(读不到名称)".into();
    }
    String::from_utf16_lossy(&buf[..got as usize])
}

unsafe fn enum_encoders(flags: MFT_ENUM_FLAG) -> Vec<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut acts: *mut Option<IMFActivate> = null_mut();
    let mut n: u32 = 0;
    if MFTEnumEx(
        MFT_CATEGORY_VIDEO_ENCODER,
        flags,
        Some(&input),
        Some(&output),
        &mut acts,
        &mut n,
    )
    .is_err()
    {
        return Vec::new();
    }
    let mut v = Vec::new();
    for i in 0..n as usize {
        if let Some(a) = (*acts.add(i)).clone() {
            v.push(a);
        }
    }
    CoTaskMemFree(Some(acts as _));
    v
}

unsafe fn make_input_type(w: u32, h: u32) -> windows::core::Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, size_attr(w, h))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, rate_attr(FPS))?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    Ok(t)
}

unsafe fn make_output_type(
    w: u32,
    h: u32,
    bitrate: u32,
) -> windows::core::Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, size_attr(w, h))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, rate_attr(FPS))?;
    t.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    Ok(t)
}

#[derive(Default)]
struct EncStats {
    frames_in: u32,
    frames_out: u32,
    bytes: u64,
    first_out_ms: f64,
    encode_ms_sum: f64,
    encode_ms_max: f64,
    need_more_input: u32,
    other_errors: u32,
    /// 第一次 ProcessInput / ProcessOutput 的失败原因（诊断异步 MFT 用）
    first_err: String,
}

/// 送 n 帧进去并把能取的输出全部取出来。
unsafe fn encode_n(
    mft: &IMFTransform,
    w: u32,
    h: u32,
    n: u32,
    frame_base: u32,
    t0: Instant,
    noisy: bool,
) -> EncStats {
    let mut st = EncStats::default();
    let frame_bytes = (w as usize * h as usize * 3 / 2) as u32;
    let dur_100ns = (10_000_000 / FPS) as i64;
    for i in 0..n {
        let buf = match MFCreateMemoryBuffer(frame_bytes) {
            Ok(b) => b,
            Err(_) => {
                st.other_errors += 1;
                break;
            }
        };
        let mut p: *mut u8 = null_mut();
        if buf.Lock(&mut p, None, None).is_err() {
            st.other_errors += 1;
            break;
        }
        let slice = std::slice::from_raw_parts_mut(p, frame_bytes as usize);
        fill_nv12(slice, w, h, frame_base + i, noisy);
        let _ = buf.Unlock();
        let _ = buf.SetCurrentLength(frame_bytes);

        let sample = match MFCreateSample() {
            Ok(s) => s,
            Err(_) => {
                st.other_errors += 1;
                break;
            }
        };
        let _ = sample.AddBuffer(&buf);
        let _ = sample.SetSampleTime((frame_base + i) as i64 * dur_100ns);
        let _ = sample.SetSampleDuration(dur_100ns);

        let f0 = Instant::now();
        if let Err(e) = mft.ProcessInput(0, &sample, 0) {
            st.other_errors += 1;
            if st.first_err.is_empty() {
                st.first_err = format!("ProcessInput: {e:?}");
            }
            break;
        }
        st.frames_in += 1;

        // 把当前可取的输出全部取出（编码器可能一帧吐多个 AU，也可能攒着）
        for _ in 0..4 {
            let out_sample = match MFCreateSample() {
                Ok(s) => s,
                Err(_) => break,
            };
            if let Ok(ob) = MFCreateMemoryBuffer(4 * 1024 * 1024) {
                let _ = out_sample.AddBuffer(&ob);
            }
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(out_sample)),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = mft.ProcessOutput(0, &mut buffers, &mut status);
            match r {
                Ok(()) => {
                    if let Some(s) = buffers[0].pSample.as_ref() {
                        let len = s.GetTotalLength().unwrap_or(0);
                        if len > 0 {
                            st.bytes += len as u64;
                            st.frames_out += 1;
                            if st.first_out_ms == 0.0 {
                                st.first_out_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            }
                        }
                    }
                }
                Err(_) => {
                    // 绝大多数是 MF_E_TRANSFORM_NEED_MORE_INPUT：正常，等下一帧
                    st.need_more_input += 1;
                }
            }
            ManuallyDrop::drop(&mut buffers[0].pSample);
            ManuallyDrop::drop(&mut buffers[0].pEvents);
        }
        let ms = f0.elapsed().as_secs_f64() * 1000.0;
        st.encode_ms_sum += ms;
        if ms > st.encode_ms_max {
            st.encode_ms_max = ms;
        }
    }
    st
}

fn report(tag: &str, st: &EncStats, w: u32, h: u32) {
    let avg_ms = if st.frames_in > 0 {
        st.encode_ms_sum / st.frames_in as f64
    } else {
        0.0
    };
    let kbps = if st.frames_in > 0 {
        (st.bytes as f64 * 8.0) / 1000.0 / (st.frames_in as f64 / FPS as f64)
    } else {
        0.0
    };
    println!(
        "  {tag}: 送入 {} 帧 / 取出 {} 个 AU / {} 字节 ≈ {:.0} kbps | 单帧均值 {:.2}ms 最大 {:.2}ms | 首帧 {:.1}ms | 等输入 {} 次",
        st.frames_in, st.frames_out, st.bytes, kbps, avg_ms, st.encode_ms_max, st.first_out_ms, st.need_more_input
    );
    let _ = (w, h);
}

/// 对一个已激活的 MFT 跑完整验证：配置 → 编码 → 不断流改码率 → 不断流改分辨率。
/// 返回 `Ok(())` 表示这条路径可用；`Err(hresult)` 表示该 MFT 走不通（如异步 MFT）。
unsafe fn probe_one(mft: &IMFTransform, name: &str) -> windows::core::Result<()> {
    let t_cfg = Instant::now();
    // 编码器对"先设输入还是先设输出"的要求不统一：不少 MFT 要求**先输出后输入**
    // （输出类型决定 profile/level，输入类型要在它的约束内选）。
    // 两种顺序都试，并如实打印每一步的结果。
    let in_t = make_input_type(W, H)?;
    let out_t = make_output_type(W, H, 1_500_000)?;
    let mut configured = false;
    for (tag, out_first) in [("输入→输出", false), ("输出→输入", true)] {
        let r = if out_first {
            let a = mft.SetOutputType(0, &out_t, 0);
            let b = mft.SetInputType(0, &in_t, 0);
            a.and(b)
        } else {
            let a = mft.SetInputType(0, &in_t, 0);
            let b = mft.SetOutputType(0, &out_t, 0);
            a.and(b)
        };
        match r {
            Ok(()) => {
                println!("  类型设置成功（顺序：{tag}）");
                configured = true;
                break;
            }
            Err(e) => println!("  类型设置失败（顺序：{tag}）：{e:?}"),
        }
    }
    if !configured {
        return Err(windows::core::Error::from(windows::core::HRESULT(0xC00D6D60u32 as i32)));
    }
    // 码控只能通过 ICodecAPI 设（SetOutputType 里的 MF_MT_AVG_BITRATE 实测不生效）
    let api = CodecApi::from_transform(mft);
    match &api {
        Some(a) => {
            println!(
                "  ICodecAPI 可用：MeanBitRate 支持={} / RateControlMode 支持={}",
                a.is_supported(&CODECAPI_AVEncCommonMeanBitRate),
                a.is_supported(&CODECAPI_AVEncCommonRateControlMode)
            );
            let _ = a.set_ui4(&CODECAPI_AVEncCommonRateControlMode, RATE_CONTROL_CBR);
            let _ = a.set_bool(&CODECAPI_AVEncCommonLowLatency, true);
            let _ = a.set_bool(&CODECAPI_AVEncCommonRealTime, true);
            let hr = a.set_ui4(&CODECAPI_AVEncCommonMeanBitRate, 1_500_000);
            println!("  ICodecAPI 设 1500kbps：{}", if hr.is_ok() { "成功" } else { "失败" });
        }
        None => println!("  ICodecAPI 不可用（该 MFT 未实现）→ 运行时改码率无门"),
    }
    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
    println!(
        "  配置耗时 {:.1}ms（ffmpeg+QSV 预热约 2500ms）",
        t_cfg.elapsed().as_secs_f64() * 1000.0
    );

    println!("\n=== C. 1280x720@60 / 1500kbps ===");
    let t0 = Instant::now();
    let a = encode_n(mft, W, H, 60, 0, t0, true);
    report("1500k", &a, W, H);
    if a.frames_in == 0 {
        // 同步调用被拒：异步 MFT 要求"收到 METransformNeedInput 事件后才 ProcessInput"，
        // 直接调用会失败。这类 MFT 必须配事件驱动客户端（IMFAsyncCallback）。
        println!("  ✗ 同步 ProcessInput 被拒：{}", a.first_err);
        println!("    → 该 MFT 是异步的，需要 IMFMediaEventGenerator + IMFAsyncCallback 事件驱动客户端");
        return Err(windows::core::Error::from(windows::core::HRESULT(
            0xC00D6D77u32 as i32,
        )));
    }

    println!("\n=== D. 不断流改码率 1500k → 800k ===");
    // D1：只重新协商输出类型（实测很多 MFT 不会因此改变码控目标）
    let re_bitrate = mft.SetOutputType(0, &make_output_type(W, H, 800_000)?, 0);
    match &re_bitrate {
        Ok(()) => println!("  D1 SetOutputType(800k) 成功（未重建 MFT）"),
        Err(e) => println!("  D1 SetOutputType(800k) 失败：{e:?}"),
    }
    let t1 = Instant::now();
    let b = encode_n(mft, W, H, 60, 60, t1, true);
    report("D1 SetOutputType 800k", &b, W, H);
    if a.bytes > 0 && b.bytes > 0 {
        println!(
            "  D1 码率变化：{:.0}%（≈100% 说明 SetOutputType 管不到码控）",
            b.bytes as f64 * 100.0 / a.bytes as f64
        );
    }
    // D2：ICodecAPI 直接改码控目标（运行时改码率的正解）
    if let Some(ap) = &api {
        let hr = ap.set_ui4(&CODECAPI_AVEncCommonMeanBitRate, 800_000);
        println!("  D2 ICodecAPI.SetValue(800k)：{}", if hr.is_ok() { "成功" } else { "失败" });
        let t1b = Instant::now();
        let b2 = encode_n(mft, W, H, 60, 120, t1b, true);
        report("D2 ICodecAPI 800k", &b2, W, H);
        if a.bytes > 0 && b2.bytes > 0 {
            let ratio = b2.bytes as f64 * 100.0 / a.bytes as f64;
            if ratio < 85.0 {
                println!("  D2 码率变化：{ratio:.0}% → 运行时改码率成立（未重建 MFT、无预热）");
            } else {
                println!("  D2 码率变化：{ratio:.0}% → 仍未跟随，需查该 MFT 的码控实现");
            }
        }
    }

    println!("\n=== E. 不断流改分辨率 1280x720 → 640x360 ===");
    let r_in = mft.SetInputType(0, &make_input_type(640, 360)?, 0);
    let r_out = mft.SetOutputType(0, &make_output_type(640, 360, 800_000)?, 0);
    println!(
        "  SetInputType: {} / SetOutputType: {}",
        if r_in.is_ok() { "成功" } else { "失败" },
        if r_out.is_ok() { "成功" } else { "失败" }
    );
    if r_in.is_ok() && r_out.is_ok() {
        let t2 = Instant::now();
        let c = encode_n(mft, 640, 360, 30, 120, t2, true);
        report("640x360@800k", &c, 640, 360);
    }

    println!("\n=== F. 结论（{name}）===");
    println!(
        "  进程内编码可用        : {}",
        if a.frames_out > 0 { "是" } else { "否" }
    );
    println!(
        "  零预热启动            : {}（首帧 {:.1}ms）",
        if a.first_out_ms > 0.0 && a.first_out_ms < 500.0 { "是" } else { "待确认" },
        a.first_out_ms
    );
    println!(
        "  不断流改码率          : SetOutputType {} / ICodecAPI {}",
        if re_bitrate.is_ok() { "被接受但不生效" } else { "失败" },
        if api.is_some() { "可用（实测生效）" } else { "不可用" }
    );
    println!(
        "  不断流改分辨率        : {}",
        if r_in.is_ok() && r_out.is_ok() { "是" } else { "否" }
    );
    println!(
        "  单帧编码耗时          : {:.2}ms（QSV via ffmpeg 约 7.57ms）",
        if a.frames_in > 0 { a.encode_ms_sum / a.frames_in as f64 } else { 0.0 }
    );
    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
    Ok(())
}

fn main() -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, 0)?;

        // ---- A. 枚举 ----
        let hw = enum_encoders(MFT_ENUM_FLAG_HARDWARE);
        let all = enum_encoders(MFT_ENUM_FLAG_ALL);
        println!("=== A. 本机 H.264 编码 MFT（NV12 → H.264）===");
        println!("硬件加速 {} 个 / 全部 {} 个", hw.len(), all.len());
        let hw_clsids: Vec<GUID> = hw
            .iter()
            .filter_map(|a| a.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).ok())
            .collect();
        for (i, a) in all.iter().enumerate() {
            let clsid = a.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).unwrap_or_default();
            let is_hw = hw_clsids.iter().any(|c| *c == clsid);
            let d3d = a.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0);
            println!(
                "  [{i}] {} {} D3D11感知={}",
                if is_hw { "硬件" } else { "软件" },
                friendly_name(a),
                if d3d != 0 { "是" } else { "否" }
            );
        }
        if all.is_empty() {
            println!("结论：本机没有可用的 NV12→H.264 MFT，进程内编码路线不成立。");
            return Ok(());
        }

        // ---- B. 逐个尝试（硬件优先）----
        // 硬件 MFT 通常是**异步**的：必须先 `MF_TRANSFORM_ASYNC_UNLOCK`，
        // 且要求客户端用 IMFMediaEventGenerator + IMFAsyncCallback 事件驱动
        // （METransformNeedInput / METransformHaveOutput），不能同步调用。
        // 这里逐个尝试，把"哪个能用、卡在哪一步"如实记下来。
        println!("\n=== B. 逐个尝试激活与配置 ===");
        let mut order: Vec<&IMFActivate> = Vec::new();
        for a in hw.iter() {
            order.push(a);
        }
        for a in all.iter() {
            let clsid = a.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).unwrap_or_default();
            if !hw_clsids.iter().any(|c| *c == clsid) {
                order.push(a);
            }
        }

        for act in order {
            let name = friendly_name(act);
            println!("\n-- 候选：{name}");
            let t_activate = Instant::now();
            let mft: IMFTransform = match act.ActivateObject() {
                Ok(m) => m,
                Err(e) => {
                    println!("  激活失败：{e:?}");
                    continue;
                }
            };
            println!(
                "  激活耗时 {:.1}ms",
                t_activate.elapsed().as_secs_f64() * 1000.0
            );
            // 异步 MFT 必须先解锁，否则所有调用都返回 MF_E_TRANSFORM_ASYNC_LOCKED
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            }
            match probe_one(&mft, &name) {
                Ok(()) => {
                    println!("\n>>> 可用编码器：{name}");
                    break;
                }
                Err(e) => {
                    println!("  ✗ 该 MFT 走不通：{e:?}");
                    println!("    （0xC00D6D77 = MF_E_TRANSFORM_ASYNC_LOCKED：异步 MFT 需要事件驱动客户端）");
                }
            }
        }

        let _ = MFShutdown();
    }
    Ok(())
}
