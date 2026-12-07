# MIDI 输出（每轨硬件输出 + 24 ppqn 时钟）

> ID: F-058 · 域: MODEL / ENGINE / UI
> 状态：已交付（2026-12-07 立项并交付，M1–M3）
> 关联：`recording.md`（R3 MIDI 输入 / midir 接线）、`timeline.md`（MIDI 轨与 clip）、`control-tracks.md`（控制器是事件而非参数）、`cli-commands.md`（离线渲染边界）

## 1. 问题

1. `midir` 目前只用作**输入**（`engine/src/midi_input.rs` 的 `MidiInputHub`），`MidiOutput` 从未使用，工程里的任何音符都出不了这台机器。
2. 硬件合成器 / 鼓机 / 模块需要的是**轨道级的 MIDI 流**，不是音频：想让外部设备演奏，就得把某个 MIDI 轨调度出来的音符发到指定端口。
3. 外部设备要跟随本项目的走带（琶音器、鼓机、延迟效果），需要 MIDI clock（24 ppqn）与 start/stop。

## 2. 现状与约束

| 事实 | 位置 | 对设计的影响 |
| :--- | :--- | :--- |
| 音频回调禁止系统调用（AGENTS.md 铁律 3） | — | 音频线程只能写无锁队列，`midir::send` 必须在别的线程 |
| 音符在**块边界**触发：`sink.note(On)` 在 onset 落入本块窗口时立即发，pending off 在到期块发 | `realtime/sequencer.rs:1127+` | 块内时间戳没有意义——引擎本身就是块量化的，发送跟随块边界即可 |
| `NoteEvent::On/Off` 不带通道，通道只在 `RtNote.channel` | `realtime/commands.rs:297` | sink 必须把通道一起交出来，否则 MIDI 输出只能全发 channel 1 |
| `pending_offs` 只存 `(sample_time, note)` | `realtime/sequencer.rs` | 停止 / 定位时释放的 note-off 也要带通道，元组要加一列 |
| `release_pending_notes` 是 stop / pause / seek / play / panic 的唯一出口 | `realtime/block.rs:561` | MIDI 输出的「按音高释放」挂这里，与内部图同源 |
| 离线渲染 `start_offline` 只跑块、不接设备 | `engine.rs:335` | 离线引擎不建 hub，tap 为 no-op（导出不能等硬件） |
| `MidiCtrlKind` 有 CC / 弯音 / 通道压力 / 复音压力 / 音色切换五种 | `realtime/sequencer.rs:134` | 全部按原样转发，不做筛选（数据里有就发） |

## 3. 决策

| ID | 决策 |
| :--- | :--- |
| D1 | **tap 在 `SequencerSink`**，即「轨道 clip 调度出来的事件」，不是节点图输出。理由：MIDI 输出在 DAW 里的语义是「这一轨写了什么」，琶音器 / LFO MIDI 节点属于乐器侧，不应二次转发（也避免把内部节点的事件误发给硬件）。 |
| D2 | `SequencerSink::note` 增加 `channel: u8`；`pending_offs` 由 `(u64, u8)` 变 `(u64, u8, u8)`（时间、音高、通道）。内部图忽略通道，MIDI 输出用它。 |
| D3 | 绑定落在 **`MidiTrack.midi_out: Option<String>`**（后端的端口名）。additive 字段，`PROJECT_VERSION` 不动；端口名是机器相关的，找不到时只报告，不改文档。 |
| D4 | RT → 控制侧走 **rtrb 队列**（`MidiOutEvent`），容量 512，满了就丢并计数。音频线程另持一个 `Arc<AtomicU32>` 掩码（每轨一位），只为「已绑定端口」的轨 push——未绑定的轨零成本。 |
| D5 | **一个发送线程**，1 ms 轮询，按路由表把事件写到对应的 `MidiOutputConnection`。发送是**块量化**的：抖动 ≤ 一个块（48 kHz / 128 帧时 2.7 ms）+ 线程唤醒。不做块内时间戳——引擎的 onset 本身就在块边界，再加时间戳只会引入一个假的精度。 |
| D6 | **端口在控制线程打开**（`MidiOutput::connect` 的同步调用），成功后的连接 move 进发送线程；被替换的连接在线程里 drop（关闭是系统调用，绝不能落在 RT 线程）。`set_bindings` 同步返回打不开的端口名，UI 直接报。 |
| D7 | 缺失端口不阻断：该轨照常播放（内部音源照旧）、只是不往硬件发；下次绑定变化时重试。 |
| D8 | **时钟**：`ProjectMetadata.midi_clock_out: bool`（默认 `false`，随工程保存）。开启时音频线程在调度循环里按 `beat_ticks / 24` 的位置发 `Clock`，送**所有有轨绑定的端口**（同一端口多轨只发一份）。`Play` 在位置 0 发 `Start`、否则发 `Continue`；`Stop` / `Pause` 发 `Stop`。时钟只在播放时发，循环回卷**不**重发 Start。 |
| D9 | **停止与清理**：`release_pending_notes` 走完内部释放后，把同批 note-off 也推给 MIDI 输出；`Stop` / `Pause` / `Panic` 额外推一条 `AllNotesOff`，发送线程对每个端口、16 个通道各发 CC 123 与 CC 120。两条独立机制：前者保音高精确，后者保「任何情况下不留挂音」。 |
| D10 | 离线渲染（`--render` / batch `--wav` / MCP `render_wav`）**不发送任何 MIDI**：离线引擎没有 hub，tap 的 producer 为 `None`。 |
| D11 | UI：顶部新增 `MIDI` 菜单 → `Output…` 模态。每行一条 MIDI 轨（名称 + 端口下拉 + `None`）、底部 `Send clock` 复选框、`All Notes Off` 按钮、`Refresh ports`。绑定变化经既有「快照比对」模式写回文档（一步 undo）。 |

## 4. 数据形态

```rust
pub struct MidiTrack {
    pub name: String,
    pub clips: Vec<MidiClip>,
    /// F-058: hardware output port (backend port name). `None` = internal only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub midi_out: Option<String>,
}

pub struct ProjectMetadata {
    // ...
    /// F-058: send 24 ppqn clock + start/stop to the bound ports.
    #[serde(default, skip_serializing_if = "is_false")]
    pub midi_clock_out: bool,
}
```

RT 侧事件（`engine/src/midi_output.rs`）：

```rust
pub struct MidiOutEvent { track: u8, channel: u8, kind: MidiOutKind }

pub enum MidiOutKind {
    NoteOn { note: u8, velocity: u8 },   // 3 bytes
    NoteOff { note: u8 },
    Cc { number: u8, value: u8 },
    PitchBend { value: i16 },
    ChannelPressure { value: u8 },
    PolyPressure { note: u8, value: u8 },
    Program { program: u8 },
    Clock, Start, Continue, Stop, AllNotesOff,
}
```

编码是纯函数 `encode(kind, channel) -> ([u8; 3], usize)`（含 `AllNotesOff` → 32 条 CC 的展开由发送侧做），可以脱机测试。

## 5. 通路

```
sequencer.advance
  └─ GraphSink::note/ctrl ──┬─ RtGraph::track_note   (内部音源，原样)
                            └─ MidiOutTap::note/ctrl (仅已绑定轨；rtrb push)
sequencer.advance（时钟段）── MidiOutTap::clock
apply_sequencer_command ──── MidiOutTap::transport(Start/Continue/Stop)
release_pending_notes ────── MidiOutTap::note(Off)
                                  │
                                  ▼
                       rtrb::Consumer<MidiOutEvent>
                                  │  发送线程（1 ms 轮询）
                                  ▼
                   端口1 connection / 端口2 connection …（midir）
```

`MidiOutTap` 持 `Option<Producer>` + `Arc<AtomicU32>` 掩码 + `Arc<AtomicU64>` 丢弃计数；离线引擎传 `None`，全部方法立即返回。

## 6. 明确不做

- **插件 MIDI 输出 / MIDI thru**：CLAP / VST3 实例的 MIDI 出线不接，内部节点图已是事件总线。
- **琶音器 / LFO MIDI 节点之后的事件转发**：MIDI 输出是「这一轨写了什么」，不是「听得到什么」。
- **多端口聚合、虚拟端口、命名别名**：一个端口名一个连接，端口名就是后端给的字符串。
- **MIDI 时间码（MTC）/ Song Position Pointer**：需要帧参考点与秒级寻址，和 F-057 的显示精度不是一回事。
- **块内时间戳调度**：见 D5。
- **时钟输入 / 外部同步**：本项目是时钟主设备，不做从设备。
- **离线渲染带 MIDI 输出**：见 D10。

## 7. 里程碑

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **M1** 模型 | `MidiTrack.midi_out` + `ProjectMetadata.midi_clock_out` + 序列化测试 | — | 小 |
| **M2** 引擎 | 通道传播、`MidiOutTap`、`MidiOutputHub`（端口 / 线程 / 清理）、时钟与走带消息、离线 no-op、编码与路由单测 | M1 | 中 |
| **M3** UI | `MIDI ▸ Output…` 模态、绑定同步、缺失端口提示、手册 | M2 | 中 |

## 8. 验收

- 编码：note on/off、CC、弯音（-8192 / 0 / 8191 的三字节）、通道压力、复音压力、音色切换、`0xF8` / `0xFA` / `0xFB` / `0xFC` 逐字节正确；velocity `f32` → 1..=127。
- 路由：同一端口被两条轨绑定 → 共用一条连接；一轨一个端口 → 只发自己的事件；未绑定轨在掩码里为 0，RT 侧不 push。
- 通道：clip 里 `channel = 3` 的音符，MIDI 输出状态字节是 `0x93`（内部图不受影响）。
- 停止：播放中按 Stop → 端口先收到按音高的 note-off，再收到 16 个通道的 CC 120 / 123。
- 时钟：120 BPM 播放 1 秒 → 约 48 个 `0xF8`（24 ppqn × 2 拍/秒），位置 0 播放发 `0xFA`、中途播放发 `0xFB`、停止发 `0xFC`；循环回卷不重发 `0xFA`。
- 离线：`render_doc_to_wav` 期间 tap 为 no-op，不产生任何发送（用计数断言）。
- 文档：打开引用了不存在端口的工程 → 状态栏一条提示，播放与内部音源不受影响。
- 门禁：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（沙箱外）。
