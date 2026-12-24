//! 输出码率兜底（2026-12-24）。
//!
//! # 为什么需要
//!
//! 光标拖影修复给 QSV 加了 `-max_qp_p 30`（P 帧画质下限）。它等于**放弃码率上限**：
//! 画面完全没有帧间冗余时（噪点、粒子、压缩痕迹叠加的嵌套远控），码控会被 QP 上限
//! 顶穿。实测（1280x720@60、`noise=alls=100:allf=t`）：90 帧产出 50.2MB ≈ **33Mbps**，
//! 目标只有 1.5Mbps。
//!
//! 更麻烦的是我们**没有发送端拥塞控制**：超出的码率会原样打到链路上，挤占 DataChannel
//! → 输入回传排队（点击反馈更慢），丢包 → RTX 重传 + jitterBuffer 上升 → 越卡越要码率。
//!
//! # 编码器参数这条路走不通（实测）
//!
//! - `-max_frame_size_i` / `-max_frame_size_p`：ffmpeg 接受该参数、**不报错，但完全不生效**
//!   （同一噪声源，加 `-max_frame_size_i 20000` 前后最大帧都是 562000 字节）。
//! - `-bitrate_limit` / `-low_delay_brc`：与 QP 上限互斥，实测开了就压不住拖影。
//! - 动态改 `max_qp_p`：ffmpeg 是外部进程，改参数要重启 → QSV 约 2.5s 预热，期间卡顿。
//!
//! 因此兜底放在**编码之前**：绝对时间网格下，跳过若干槽位不破坏节拍（WebRTC 侧节拍器
//! 照走，只是队列空拍变多），是唯一能给出**硬上限**的手段。
//!
//! # 策略
//!
//! 1. 每秒结算一次实际产出码率；
//! 2. **> 1.2× 只告警**（正常内容实测就落在 1.2× 附近：目标 1500k、实测 1810k，
//!    QSV 码控 + QP 上限并不会严格守住 `-b:v`），绝不因此抽帧；
//! 3. 连续 3 秒 > 1.5× → 抽帧档位 +1（2 = 每 2 帧送 1 帧）；
//! 4. 单秒 > 2.0× → 不等确认，直接 +2（极端内容要尽快压住）；
//! 5. 连续 5 秒 < 1.0× → 档位 -1（回到 1 = 不抽帧）；
//! 6. 档位上限 [`MAX_DECIMATE`]：再高帧率就不可用了，此时只告警。
//!
//! 代价：异常场景下帧率下降（60→30→20→15fps），观众能感到掉帧；
//! 换来的是码率可控、链路不雪崩。正常桌面/网页内容不会触发（实测 1.2× 左右）。
//!
//! # 已知局限
//!
//! 抽帧是**线性**的：33Mbps 的极端内容即使降到 15fps 仍有 8Mbps。要彻底守住预算，
//! 必须能在运行时放宽 `max_qp_p`（进程内编码器，或双编码器热备）。这条留待 P3。

use std::time::{Duration, Instant};

/// 抽帧档位上限（1 = 不抽帧）。6 意味着最低约 10fps（60fps 源）。
pub const MAX_DECIMATE: u32 = 6;

/// 码率兜底器：观测编码产出字节数，输出"这一帧要不要送进编码器"。
pub struct RateGuard {
    target_kbps: u32,
    /// 当前结算窗口起点
    window_start: Instant,
    /// 窗口内累计产出字节
    window_bytes: u64,
    /// 连续超预算 / 低于预算的秒数
    over_secs: u32,
    under_secs: u32,
    /// 当前抽帧档位（1 = 不抽帧）
    decimate: u32,
    /// 抽帧相位
    phase: u32,
    /// 最近一次结算出的码率（kbps）
    pub last_kbps: u32,
    /// 观测到的峰值码率（kbps）
    pub peak_kbps: u32,
    /// 因抽帧被跳过的帧数
    pub skipped: u64,
    /// 因编码器背压丢弃的帧数之外，这里只统计本模块跳过的
    pub over_budget_secs: u64,
}

impl RateGuard {
    pub fn new(target_kbps: u32) -> Self {
        Self {
            target_kbps: target_kbps.max(1),
            window_start: Instant::now(),
            window_bytes: 0,
            over_secs: 0,
            under_secs: 0,
            decimate: 1,
            phase: 0,
            last_kbps: 0,
            peak_kbps: 0,
            skipped: 0,
            over_budget_secs: 0,
        }
    }

    /// 当前抽帧档位（1 = 不抽帧）。
    pub fn decimate(&self) -> u32 {
        self.decimate
    }

    /// 采集侧调用：这一帧是否送进编码器。
    ///
    /// 档位为 1 时恒为 true；档位为 N 时每 N 帧放行 1 帧。
    pub fn should_encode(&mut self) -> bool {
        if self.decimate <= 1 {
            return true;
        }
        self.phase = (self.phase + 1) % self.decimate;
        if self.phase == 0 {
            true
        } else {
            self.skipped += 1;
            false
        }
    }

    /// 编码侧调用：记一笔产出字节。跨过 1 秒窗口时结算一次，
    /// 返回需要打印的事件（档位变化 / 超预算告警）。
    pub fn observe(&mut self, bytes: usize) -> Option<String> {
        self.window_bytes += bytes as u64;
        let elapsed = self.window_start.elapsed();
        if elapsed < Duration::from_secs(1) {
            return None;
        }
        let secs = elapsed.as_secs_f64();
        let kbps = ((self.window_bytes as f64 * 8.0) / 1000.0 / secs) as u32;
        self.window_bytes = 0;
        self.window_start = Instant::now();
        self.last_kbps = kbps;
        if kbps > self.peak_kbps {
            self.peak_kbps = kbps;
        }
        Some(self.settle(kbps))
    }

    /// 按预算结算一次，返回要打印的事件文本。
    fn settle(&mut self, kbps: u32) -> String {
        let target = self.target_kbps;
        let ratio = kbps as f64 / target as f64;
        let mut msg = String::new();

        // 升档线 1.5×（不是 1.2×）：正常内容实测就在 1.2× 附近，
        // 用 1.2× 会把日常使用误判成异常并白白掉帧。
        if ratio > 1.5 {
            self.under_secs = 0;
            self.over_secs += 1;
            self.over_budget_secs += 1;
            // >2.0× 时不等 3 秒确认，直接升两档（极端内容要尽快压住）
            let want = if ratio > 2.0 { self.decimate + 2 } else { self.decimate + 1 };
            let want = want.min(MAX_DECIMATE);
            if self.over_secs >= 3 || ratio > 2.0 {
                if want > self.decimate {
                    msg.push_str(&format!(
                        "码率严重超预算 {kbps}kbps（目标 {target}k，{ratio:.2}×）→ 抽帧档位 {}→{}",
                        self.decimate, want
                    ));
                    self.decimate = want;
                    self.over_secs = 0;
                    self.phase = 0;
                } else if self.decimate >= MAX_DECIMATE {
                    msg.push_str(&format!(
                        "⚠ 码率 {kbps}kbps 仍超预算（目标 {target}k，{ratio:.2}×），抽帧已到上限 {MAX_DECIMATE}（约 {:.0}fps）：\
                         内容几乎无帧间冗余，需放宽 max_qp_p（进程内编码器）才能守住预算",
                        60.0 / MAX_DECIMATE as f64
                    ));
                }
            }
        } else if ratio < 1.0 {
            self.over_secs = 0;
            self.under_secs += 1;
            if self.under_secs >= 5 && self.decimate > 1 {
                let want = self.decimate - 1;
                msg.push_str(&format!(
                    "码率回落 {kbps}kbps（目标 {target}k）→ 抽帧档位 {}→{}",
                    self.decimate, want
                ));
                self.decimate = want;
                self.under_secs = 0;
                self.phase = 0;
            }
        } else {
            self.over_secs = 0;
            self.under_secs = 0;
        }

        // 1.2×~1.5× 之间只告警不动作：这是 QSV 码控 + QP 上限的常态工作点
        if msg.is_empty() && ratio > 1.2 {
            msg.push_str(&format!(
                "码率 {kbps}kbps 略超目标（{target}k，{ratio:.2}×，未达升档线 1.5×，档位 {}）",
                self.decimate
            ));
        }
        msg
    }

    /// 结束时的汇总文本。
    pub fn summary(&self) -> String {
        format!(
            "码率兜底: 峰值 {}kbps / 目标 {}kbps，超预算 {} 秒，抽帧跳过 {} 帧，结束时档位 {}",
            self.peak_kbps, self.target_kbps, self.over_budget_secs, self.skipped, self.decimate
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 不抽帧时恒放行() {
        let mut g = RateGuard::new(1500);
        for _ in 0..10 {
            assert!(g.should_encode());
        }
        assert_eq!(g.skipped, 0);
    }

    #[test]
    fn 超预算升档并抽帧() {
        let mut g = RateGuard::new(1500);
        // 每秒 3Mbps（2.0×）持续输入，强制窗口立即结算（把窗口起点推回 1 秒前）
        let mut events = Vec::new();
        for _ in 0..5 {
            g.window_start = Instant::now() - Duration::from_secs(1);
            events.push(g.observe(375_000).unwrap_or_default());
        }
        assert!(g.decimate() > 1, "应已升档，实际 {}", g.decimate());
        assert!(events.iter().any(|e| e.contains("抽帧档位")));
        // 升档后确实会跳帧
        let mut pass = 0;
        for _ in 0..g.decimate() * 3 {
            if g.should_encode() {
                pass += 1;
            }
        }
        assert!(pass > 0 && pass < g.decimate() * 3);
    }

    #[test]
    fn 正常内容不误触发() {
        // 实测常态：目标 1500k，实际 1810k（1.21×）。只告警，绝不抽帧。
        let mut g = RateGuard::new(1500);
        for _ in 0..10 {
            g.window_start = Instant::now() - Duration::from_secs(1);
            g.observe(226_250); // 1810kbps
        }
        assert_eq!(g.decimate(), 1, "1.2× 附近的常态不应触发抽帧");
        assert_eq!(g.skipped, 0);
    }

    #[test]
    fn 预算内不抽帧且回落() {
        let mut g = RateGuard::new(1500);
        g.decimate = 3;
        // 回落是每 5 秒降一档（比升档慢，避免在临界内容上来回抖动）：
        // 3 → 2 需要 5 秒，2 → 1 再需要 5 秒。
        for _ in 0..12 {
            g.window_start = Instant::now() - Duration::from_secs(1);
            g.observe(100_000); // 800kbps < 1.0×1500
        }
        assert_eq!(g.decimate(), 1, "码率回落后应回到不抽帧");
    }

    #[test]
    fn 档位不超过上限() {
        let mut g = RateGuard::new(100);
        for _ in 0..20 {
            g.window_start = Instant::now() - Duration::from_secs(1);
            g.observe(1_000_000); // 8Mbps ≫ 目标
        }
        assert!(g.decimate() <= MAX_DECIMATE);
    }
}
