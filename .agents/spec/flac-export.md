# FLAC 导出（无损压缩）

> ID: F-059 · 域: IO / UI
> 状态：已交付（2026-12-07），M1–M3 三个 commit
> 关联：`export-audio.md`（U7 / S3c 导出骨架与 `ExportJob`）、`audio-decoding.md`（symphonia 只解不编码）、`cli-commands.md` / `mcp-server.md`（headless 渲染入口）

## 1. 问题

1. 现在唯一的导出格式是 WAV（`hound`），位深 16 / 24 / 32f。交付给视频、流媒体或归档时，WAV 体积大，用户需要无损压缩格式。
2. 2026-12-06 的整体 review 把「导出只有 WAV（无 FLAC / AIFF / MP3）」列为功能缺口；FLAC 是其中唯一「无损且纯 Rust 可实现」的一项。
3. 现有解码侧已经用 `symphonia` 读 FLAC，但它是 **decode-only**；`hound` 也只写 PCM WAV。编码需要新的依赖与新的写入路径。
4. 导出链路（离线引擎、分片 pump、stems 多 pass、取消删半成品、尾音）已经稳定，FLAC 不应复制一套渲染逻辑，只替换「样本 → 文件」这一段。

## 2. 现状与约束

| 事实 | 位置 | 对设计的影响 |
| :--- | :--- | :--- |
| `ExportJob.writer` 是 `hound::WavWriter<BufWriter<File>>`，格式由 `WavFormat` / `Bits` 决定 | `glitcherz-ui/src/export_audio.rs:293-296`、`:553-558` | 写入器需要抽象成两种容器的枚举，渲染与 pass 状态机不动 |
| 16 / 24-bit 路径在写入前把 f32 钳到 `-1..=1`；32f 原样写出（仅替换 NaN/Inf） | `export_audio.rs:501-540` | FLAC 复用同一套「钳制 + 缩放」，32f 不适用于 FLAC |
| stem 文件名硬编码 `.wav` | `export_audio.rs:201-209` | 扩展名必须跟随用户选的容器，否则会出现「内容是 FLAC、名字是 WAV」 |
| headless 渲染完成后用 `hound::WavReader` 读回帧数 | `headless.rs:1241-1246` | FLAC 不能走 hound 读回；帧数应由写入器自己统计 |
| 导出是控制线程按块 pump，RT 线程不参与 | `export_audio.rs` 模块注释、`export-audio.md` D1 | 编码放在 pump 内即可，不触碰实时铁律 |
| `flacenc 0.5.1`：纯 Rust、Apache-2.0、MSRV 1.83、stable 可用（`simd-nightly` 可选） | crates.io / docs.rs | 不需要 libFLAC FFI，不引入 `unsafe`；默认关闭 `par` / `log` feature |
| FLAC 只承载整数 PCM（每样本 4–32 bit），没有浮点采样格式 | FLAC 规范 | 32-bit float 仍是 WAV 专属；FLAC 提供 16 / 24 两档 |
| `flacenc` 的批量 API `encode_with_fixed_block_size` 需要整段 `Source` | docs.rs | 不用它；用 `encode_fixed_size_frame` 按块编码，避免整曲样本驻留内存 |

## 3. 决策

| ID | 决策 |
| :--- | :--- |
| D1 | 引入 `Container { Wav, Flac }`；`WavFormat` 改名 `ExportFormat { container, sample_rate, bits }`。容器是显式字段，**不从 `Bits` 推导**；GUI 由单选决定，headless 由输出扩展名决定。 |
| D2 | 编码器用 **`flacenc = { version = "0.5.1", default-features = false }`**。纯 Rust、无 `unsafe`、无 FFI；关闭默认的 `par`（多线程）与 `log`，编码在导出 pump 内单线程完成。 |
| D3 | FLAC 只提供 **16-bit / 24-bit**。`Bits::Float32` 仍是 WAV 专属：GUI 切到 FLAC 时若当前是 32f，自动落到 24-bit 并给一行提示；CLI / MCP 指定 `.flac` + `32f` 直接报错。 |
| D4 | **按 FLAC frame 流式编码**：`FlacSink` 维护一个 `block_size`（4096）× 2 声道的 `i32` 累加缓冲，每填满一帧调用 `flacenc::encode_fixed_size_frame`，`Frame::write` 到 `ByteSink` 后立即写入文件。最终不足一帧的余量单独编码（渲染块固定 128 帧，余量必为 128 的倍数，满足 FLAC 最小块 16 的限制）。**不缓存整曲样本**。 |
| D5 | 打开文件时先写 `Stream::new(sample_rate, 2, bits)` 的头部（`fLaC` + STREAMINFO），此时 `total_samples = 0`（未知）。`finalize` 时回写 STREAMINFO 的 36-bit total samples（保留同一 8 字节字段里高位的采样率 / 声道 / 位深），再 `flush`。**不计算 MD5**（写 0 = 未知，规范允许）；min/max frame size 也保持 0。 |
| D6 | 编码配置用 `Encoder::default()` + `block_size = 4096` + `multithread = false`。验收要求单个 4096 帧 stereo 帧编码 ≤ ~8 ms（开发机）；若超标，改用 fixed-predictor 配置（压缩率略降、速度提升），仍不引入后台线程。 |
| D7 | 写入器从具体类型变为 **`ExportSink` 枚举**（`Wav(hound::WavWriter<...>)` / `Flac(FlacSink)`），提供 `write_block(&[f32])` 与 `finalize()`。不用 trait object，避免 `finalize` 的 `Box<Self>` 与动态分配。`ExportJob` 的 pass / tail / flush / cancel 状态机不动。 |
| D8 | 扩展名以容器为准：GUI 保存对话框按所选容器设置默认名与 filter；若用户手改出别的扩展名，保存前强制改成 `.wav` / `.flac`。`stem_path` 从 mix 路径的扩展名推导，不再硬编码 `.wav`。 |
| D9 | GUI：`Export Audio` 模态在 `Depth` 上方加 `Format: (WAV) (FLAC)`；深度单选按容器过滤；标题行显示 `24-bit · 48 kHz · stereo flac`。stems、取消、进度 banner 完全沿用。 |
| D10 | headless / CLI / MCP：`render_doc_to_wav_with` 按输出扩展名（大小写不敏感）选容器；无扩展名或未知扩展名返回明确错误（列出 `wav` / `flac`）。`RenderReport` 增加 `container`，MCP `render_wav` 的结果 JSON 增加 `format`。现有命令名 / 工具名不改（`--wav`、`render_wav` 继续可用，扩展名决定实际容器）。 |
| D11 | 错误处理新增 `ExportError`（`thiserror`）：包住 `std::io::Error`、`hound::Error`、`flacenc` 的编码 / 校验错误、以及「不支持的扩展名 / 位深组合」。创建失败沿用现有行为：状态栏报错、不产生 job。 |
| D12 | 不碰引擎、文档模型、`PROJECT_VERSION`、命令层与实时路径；FLAC 只改变控制线程上的「样本 → 文件」段。 |

## 4. 数据形态

```rust
// glitcherz-ui/src/export_audio.rs

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Wav,
    Flac,
}

impl Container {
    pub fn extension(self) -> &'static str;      // "wav" / "flac"
    pub fn label(self) -> &'static str;          // "WAV" / "FLAC"
    pub fn from_path(path: &Path) -> Result<Self, ExportError>;
    pub fn bits(self) -> &'static [Bits];        // WAV: 16/24/32f；FLAC: 16/24
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportFormat {
    pub container: Container,
    pub sample_rate: u32,
    pub bits: Bits,
}

enum ExportSink {
    Wav(hound::WavWriter<BufWriter<std::fs::File>>),
    Flac(FlacSink),
}

struct FlacSink {
    file: std::fs::File,
    config: flacenc::error::Verified<flacenc::config::Encoder>,
    stream_info: flacenc::component::StreamInfo,
    header: Vec<u8>,       // "fLaC" + STREAMINFO，finalize 时回写 total_samples
    pending: Vec<i32>,     // 4096 × 2，交错
    filled: usize,         // 已填的 per-channel 样本数
    frame_no: usize,
    frames: u64,           // 已写出的 per-channel 样本数
}
```

转换：16-bit 用 `(clamp(sample) * 32767.0) as i32`，24-bit 用 `* 8_388_607.0`，与 WAV 路径逐样本一致；`NaN` / `Inf` 写 0。

## 5. 通路

```
ExportJob::pump ── render_offline_block(&mut block) ──┐
                                                      ▼
                                          ExportSink::write_block(&[f32])
                                          ├─ Wav  → hound 逐样本（现状）
                                          └─ Flac → i32 累加 → 4096 帧
                                                     → encode_fixed_size_frame
                                                     → Frame::write(ByteSink)
                                                     → file.write_all
ExportJob::close_pass ── ExportSink::finalize
                         ├─ Flac: 余量帧 → 回写 STREAMINFO.total_samples → flush
                         └─ Wav:  hound finalize
```

headless：

```
render_doc_to_wav_with(project, out, options, policy)
  └─ Container::from_path(out)  // wav / flac
     └─ 同一 assemble_offline + ExportJob
        └─ RenderReport { frames: sink.frames, sample_rate, container }
```

## 6. 里程碑

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **M1** 编码与写入器 | `flacenc` 依赖；`Container` / `ExportFormat`；`FlacSink`（流式帧、STREAMINFO 回写、16/24-bit）；`ExportSink` 枚举接入 `ExportJob`；WAV 路径零回归 | — | 中 |
| **M2** GUI | `Format` 单选、深度过滤与 32f→24 收口、文件对话框 filter / 扩展名归一、标题行文案；stem 扩展名跟随；取消删除不完整 `.flac` | M1 | 小 |
| **M3** headless 与文档 | 扩展名推断容器、`RenderReport.container`、MCP 结果 `format`、错误文案；`docs/manual.md` 导出章节；registry / plan / 本 spec 状态收口 | M1 | 小 |

顺序：**M1 → M2 → M3**；每个里程碑单独 commit（`feat(export):` / `docs(f-059):`），M1 之前先提交本 spec 与登记。

## 7. 验收

- 文件签名与元数据：首 4 字节 `fLaC`；STREAMINFO 的采样率、声道数（2）、位深（16 / 24）与导出设置一致；`total_samples` 等于实际写出的 per-channel 帧数（含 1 s 尾音）。
- 样本精确：同一段确定性音频分别导出 16-bit / 24-bit FLAC，用 dev-only 的 `claxon` 解码后与写入前的量化样本逐个相等（不用 WAV 中转）。
- WAV 零回归：现有 `a_multi_pass_job_writes_every_pass_in_the_requested_format` 与 headless 渲染测试不改断言即通过；WAV 的字节内容与改动前一致（同一 fixture、同一位深）。
- 位深约束：GUI 选 FLAC 后 32f 不可选，切到 FLAC 时从 32f 自动落到 24-bit；CLI `--render out.flac --bits 32f` 返回明确错误。
- stems：选 FLAC + stems 时，混音与每个 stem 都是 `.flac`，命名规则（`<stem>_<轨名>`、重名 ` 2`）不变。
- 取消：渲染中取消后，当前未完成的 `.flac` 被删除，已完成的 pass 保留。
- 采样率：44.1 / 48 / 88.2 / 96 kHz 与设备非标准采样率都能写出，STREAMINFO 记录正确。
- headless：`--render out.flac`、`--wav out.flac`、MCP `render_wav` + `.flac` 路径都产出 FLAC；输出无扩展名或 `.aiff` 时报错并列出支持的扩展名。
- 响应性：3 分钟、48 kHz、stereo 工程导出 FLAC 时 UI 可交互、进度可取消；单个 4096 帧编码不超过约一帧预算。
- 门禁：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（沙箱外）。

## 8. 明确不做

- **MP3 / AIFF / Opus / ALAC / Ogg 容器**：本期只加 FLAC；MP3 有损且需要另一套编码器，AIFF 与 ALAC 另立项。
- **32-bit float FLAC**：FLAC 规范没有浮点采样；不把 32f 伪装成整数写进 FLAC。
- **32-bit integer FLAC**：引擎输出是 f32，转 32-bit 整数不会增加信息量，只增大文件。
- **元数据**：Vorbis comment、封面、标签、声道布局描述；只写 STREAMINFO。MD5 保持 0（未知）。
- **后台编码线程 / 多线程编码**：M1 在 pump 内单线程完成；若验收超标，只允许降级到 fixed-predictor，不引入线程与队列。
- **归一化 / dither / 限幅**：沿用现有导出边界，FLAC 不额外处理。
- **多声道 / 单声道导出**：仍是 stereo。
- **重命名 CLI / MCP 入口**：`--wav` 与 `render_wav` 保持原名，扩展名决定容器；不新增 `--format` 参数。
- **工程文件与撤销**：导出仍是文件操作，不进 undo，不改 `PROJECT_VERSION`。
