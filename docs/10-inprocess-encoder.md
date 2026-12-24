# 进程内编码器技术验证（P3 前置，2026-12-24）

> 探针：`crates/host-win/examples/verify_mf_encoder.rs`
> 运行：`cargo run --release --example verify_mf_encoder`
> 结论：**路线成立**，但有两个必须先解决的前置条件（异步客户端 + ICodecAPI 绑定）。

## 一、为什么要做

现在编码走 **ffmpeg 子进程**（`encode.rs`），带来三个硬约束：

1. **参数改不了**：`max_qp_p` / 分辨率 / 码率只能启动时定死，改要重启进程，
   而 QSV 预热约 **2.5 秒** → 运行时自适应画质做不了（P2.1 未闭环的根因）；
2. **码率只能靠"编码前抽帧"兜底**（`rate_guard.rs`），而抽帧是线性关系，
   极端内容（实测 33Mbps）降帧率也守不住预算；
3. 帧数据要经管道进子进程，多一次 3.7MB/帧（1280x720 BGRA）的拷贝。

## 二、实测结果

### A. 本机可用的 H.264 编码 MFT（NV12 → H.264）

| # | 类型 | 名称 | D3D11 感知 |
|---|---|---|---|
| 0 | 硬件 | Intel® Quick Sync Video H.264 Encoder MFT | 否 |
| 1 | 软件 | H264 Encoder MFT | 否 |
| 2 | 硬件 | Intel® Quick Sync Video H.264 Encoder MFT | 否 |

> 三个都**不** D3D11 感知 → 短期内拿不到"零拷贝吃 WGC 纹理"，仍需一次 CPU 拷贝。

### B. 硬件 QSV MFT：异步，但零预热

| 项 | 实测 |
|---|---|
| 激活 | 72~204 ms |
| 类型设置 | **必须"先输出后输入"**（先设输入会报 `MF_E_TRANSFORM_TYPE_NOT_SET` 0xC00D6D60） |
| 配置耗时 | **26~42 ms**（ffmpeg+QSV 预热约 2500 ms） |
| 同步 `ProcessInput` | ✗ 失败，`MF_E_NOTACCEPTING` 0xC00D36B5 |

必须先 `MF_TRANSFORM_ASYNC_UNLOCK=1`（否则一切调用返回 `MF_E_TRANSFORM_ASYNC_LOCKED`
0xC00D6D77）。解锁后配置正常，但**它是异步 MFT**：必须用
`IMFMediaEventGenerator` + 自实现 `IMFAsyncCallback`，在收到
`METransformNeedInput` / `METransformHaveOutput` 事件时才调用
`ProcessInput` / `ProcessOutput`。这部分**尚未实现**。

### C. 软件 H264 Encoder MFT：同步可用，完整跑通

| 项 | 实测 |
|---|---|
| 激活 | 1.4 ms |
| 配置耗时 | **0.3 ms** |
| 首帧出流 | **61 ms**（无预热） |
| 单帧编码耗时 | **1.2~1.4 ms**（1280x720，高熵内容） |
| 送 60 帧 | 取出 51~60 个 AU |

### D. 运行时改码率：**只有 ICodecAPI 有效**

| 手段 | 是否被接受 | 产出变化 |
|---|---|---|
| `SetOutputType`（带 `MF_MT_AVG_BITRATE=800k`） | 接受、不重建 | **95%**（≈没变） |
| `ICodecAPI.SetValue(CODECAPI_AVEncCommonMeanBitRate=800k)` | 成功 | **9%**（27031 → 2371 kbps） |

- `SetOutputType` 只是"重新协商类型"，**管不到码控目标**；
- `ICodecAPI` 是运行时改码率的正解，**未重建 MFT、无预热、立即生效**；
- windows 0.61 **没有绑定 ICodecAPI**，探针里按 `icodecapi.h` 手写了 vtable
  （前 7 个方法 + 手写 VARIANT）。正式实现时建议单独封装成一个模块。
- 注意：流开始**前**用 ICodecAPI 设的 1500k 没有生效（仍 27Mbps），
  流开始**后**设置才生效 —— 实现时要放在 `BEGIN_STREAMING` 之后，或确认原因。

### E. 运行时改分辨率：不成立

`SetOutputType(640x360)` 成功，但 `SetInputType(640x360)` **失败**。
要热改分辨率必须先 `MFT_MESSAGE_COMMAND_FLUSH` 或重建 MFT —— 这一点与
"改参数要重启"的现状差别不大，**分辨率自适应仍然要付重建代价**。

## 三、结论与建议

**收益（确定的）**

1. **零预热**：配置 0.3~42 ms vs ffmpeg+QSV 2500 ms → 可以随时重启编码器、
   改参数而不再卡顿 2.5 秒。这直接解开 P2.1 画质自适应的最大障碍。
2. **运行时改码率可行**（ICodecAPI，实测 27Mbps → 2.4Mbps 立即生效）。
3. **码率兜底可以升级**：不再只靠"编码前抽帧"，可以直接把码控目标压到预算内，
   极端内容（33Mbps）不再需要降到 10fps 才能守住。

**代价 / 待解决**

1. 硬件 QSV MFT 需要**异步事件驱动客户端**（`IMFAsyncCallback` + 事件循环），
   这是主要工作量；
2. `ICodecAPI` 需要手写 vtable（windows 0.61 未绑定）；
3. 热改分辨率仍需 flush/重建；
4. 三个 MFT 都不 D3D11 感知，WGC 纹理仍需一次 CPU 拷贝；
5. QP 相关的精细控制（`max_qp_p` 这类）是否能通过 ICodecAPI 表达，尚未验证。

**建议的 P3 切入顺序**

1. 先封装 `ICodecAPI` 绑定（独立模块 + 单测）；
2. 再写异步 MFT 客户端（先用软件 MFT 跑通事件循环，再切硬件）；
3. 接口保持 `Encoder` 抽象不变（`encode.rs` 已有 `push_frame` / `read_chunks`），
   可与 ffmpeg 路径并存，用开关灰度；
4. 切换后把 `rate_guard.rs` 从"抽帧"降级为"兜底"，主控改由 ICodecAPI 承担。
