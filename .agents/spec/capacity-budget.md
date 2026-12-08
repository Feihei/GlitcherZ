# 容量预算（Capacity Budget）

> ID: F-060 · 域: ENGINE / MODEL / EDIT / PATCH
> 状态：已交付（2026-12-08 立项并交付，T1 / T2）
> 关联：`timeline.md`（clip 表 / 控制轨）、`node-graph.md`（节点与接线）、`control-tracks.md`（曲线锚点）、`midi-output.md`（pending offs 的 off 语义）

## 1. 问题

一批容量上限是早期「固定 `Copy` 表装进命令队列」时代定的值，之后表搬到了 structure queue（堆、指针传递），上限却没跟着涨。用户实际撞墙的位置：

| 限制 | 现值 | 撞墙场景 |
| :--- | :--- | :--- |
| 曲线锚点数 / clip | 64 | 自由手绘或用 tempo 曲线做渐变时，64 个锚点几秒就画满，之后只能删点重画 |
| 小节数 | 256（4/4 下 ≈ 7.5 分钟 @120 BPM） | 一首 8 分钟以上的曲子摆不下 |
| 同轨同时挂起的 note-off | 16 | 32 音的和弦 / 快速琶音：超出后**覆盖槽 0**，被覆盖的音符永远收不到 off → 挂音（只能靠 panic / All Notes Off 救） |
| 节点数 / 接线数 | 64 / 256 | 32 通道 mixer 单节点吃掉 32 根线；多乐器 + 多效果链的 patch 很快见底 |
| MIDI 轨扇出 | 4 | 一个键盘接 5 个乐器（分层音色）做不到 |

## 2. 实测：这些上限背后到底占多少内存

`cargo test -p glitcherz-engine --lib size_probe -- --nocapture`（64 节点 / 256 接线 / 64 锚点）：

| 结构 | 尺寸 | 说明 |
| :--- | ---: | :--- |
| `ExecPlan` | 24 320 B | `event_out: [[EventCable; 8]; 64]`（32 B/条 = 16 KiB）占 2/3 |
| `GraphUpdate` | 24 672 B | 最大变体 = `SetTopology`（含整个 `ExecPlan`） |
| 结构队列 | 256 × 24 672 ≈ **6.0 MiB** | `STRUCTURE_QUEUE_CAPACITY` × `GraphUpdate` |
| `Option<NodeSlot>` | 480 B | 64 槽 ≈ 30 KiB |
| PDC 环 / 节点 | **128 KiB** | `MAX_PDC_SAMPLES`(16 384) × 2 × f32，无条件分配 |
| `RtControlClip` | 560 B | 其中 `RtAutomation` 528 B = 64 锚点定长内联 |
| `ControlClipTable` | 71 680 B | 128 clip × 560 B；16 条控制轨 ≈ 1.1 MiB 常驻 |
| `pending_offs` | 4 KiB | 16 槽 × 16 B × 16 轨 |

结论：**曲线锚点是最不划算的一个**——单个 `RtControlClip` 里 94% 的体积是「可能永远用不满的锚点数组」，而 clip 表是按 128 个 clip 分配的。

T1 落地后复测（同一探针）：

| 结构 | 前 | 后 |
| :--- | ---: | ---: |
| `RtAutomation` | 528 B | 32 B |
| `RtControlClip` | 560 B | **64 B** |
| `ControlClipTable` | 71 680 B | **8 192 B** |
| 16 条控制轨常驻 | 1.1 MiB | **128 KiB** |
| `pending_offs` | 4 KiB | 16 KiB（64 槽 × 16 B × 16 轨） |
| `ExecPlan` / `GraphUpdate` / 结构队列 | 24 320 / 24 672 / 6.0 MiB | T2 后 48 064 / 7 176 / **1.75 MiB** |
| `RtGraph` / `BlockRunner` | ~60 / ~50 KiB | **10.3 / 18.4 KiB**（plan 与 slots 上堆） |
| `ExecPlan`（T3 后，32 MIDI 轨） | 48 064 | **48 432**（路由表 +368 B） |
| `GraphLevels` / `Sequencer` | 76 / — | **140 B** / 50 040 B（都在 Box 里或按块读） |

## 3. 决策

### T1（无结构风险，先落地）

| ID | 决策 |
| :--- | :--- |
| D1 | **曲线锚点 64 → 512**（model `MAX_CURVE_POINTS`）。引擎侧 `RtAutomation.points` 由定长 `[RtAutoPoint; 64]` 改为 `Vec<RtAutoPoint>`，删掉 `point_count` 与 `MAX_AUTO_POINTS`：**引擎不再截断**，唯一上限来自 `Project::validate` 的 512（单点真相）。 |
| D2 | **为什么敢去掉 `Copy`**：求值路径全是引用——`evaluate_automation` 遍历 `&ControlClipTable`，`RtControlClip::value_at_absolute(&self)`；按值移动只发生在控制线程建表与 RT 线程对**整表 `Box`** 的 `mem::replace`（指针交换）。表仍走 structure queue，旧表经 trash queue 回控制线程 drop，实时铁律不变。 |
| D3 | **内存效果反直觉地变好**：`RtControlClip` 560 B → **64 B**（`ControlClipTable` 70 KiB → **8 KiB**，16 条控制轨 1.1 MiB → 128 KiB），512 锚点的曲线只在真的画满时才占 4 KiB。定长 512 内联的替代方案会让 16 条控制轨常驻 8.4 MiB，直接否决。 |
| D4 | **小节数 256 → 1024**。`MAX_ARRANGEMENT_TICKS` 派生为 1024 × 3840 = 3 932 160 tick，仍在 `u32` 内（`model` 里 `as u32` 的边界断言不变）。 |
| D5 | **pending offs 16 → 64，并修掉满表覆盖槽 0 的挂音缺陷**：满表时保留**最早到期**的 64 个 off——新 off 早于表内最晚者则挤掉最晚者，否则新音符的 off 立即发出；被挤出的音高由调用方当天 `Off` 掉。错误从「静默挂音」降级为「最长的那几个音被提前收尾」。 |
| D6 | **`MAX_MARKERS` 32 → 128**：纯文档 `Vec` 界（标记不进命令队列），小节数涨 4 倍后 32 个标记太薄。 |
| D7 | **不做 meter 变化点扩容**（保持 64）：`EngineCommand::SetMeterMarkers` 内联 `[MeterSeg; 65]`（12 B/条 ≈ 780 B），随命令队列 1 024 槽常驻；扩到 256 会让整条命令队列 +2 MB。正解是拍号表改走 structure queue，单独立项。 |

### T2（结构尺寸：节点的代价全是间接的，先把「按最大变体分配」的浪费去掉）

| ID | 决策 |
| :--- | :--- |
| D8 | **节点 64 → 128 / 接线 256 → 512 / MIDI 扇出 4 → 8**（model 与 engine 常量必须同值）。 |
| D9 | **plan 改成装箱传递**：`GraphUpdate::SetTopology { plan: Box<ExecPlan> }`。结构队列的槽按**最大变体**分配，`ExecPlan` 翻倍到 48 KiB 会让 256 槽变成 12 MiB——而且每次推/弹都要搬 48 KiB。装箱后槽降到 7 KiB（剩下的最大变体是内联的 `AudioClipTable`），队列 **1.75 MiB**，音频率上的交换退化成指针交换。 |
| D10 | **plan 垃圾队列**（新增 `plan_trash_channel`，8 槽）：RT 线程只做 `mem::replace` 换箱，旧箱经这条通道回控制线程 drop（`AudioEngine::reclaim_plans`，与 clip 表的 trash 同一条 poll 节奏）；队列满时先存一个 `plan_parked` 槽，两个都满才 `mem::forget`（有界泄漏，沿用音频表 trash 的既有策略）。RT 线程仍然零分配、零释放。 |
| D11 | **`slots` 上堆**：`[Option<NodeSlot>; MAX_NODES]`（128 节点 = 61 KiB）改成 `Box<[Option<NodeSlot>]>`，用 `collect` 直接写进堆（**不**用 `Box::new([...])`，那会先在栈上物化整张表）。`RtGraph` 从 ~60 KiB 降到 **10.3 KiB**、`BlockRunner` 从 ~50 KB 降到 **18.4 KB**。这条不是「优化」而是必需项：T2 首跑 `batch_cli` 就因 debug 栈溢出（1 MB 主线程栈）而失败。 |
| D12 | **PDC 环维持 16 384 帧/节点**（128 KiB），满 128 节点 = 16 MiB，本期接受。按需分配需要在 plan 由「无补偿」转「有补偿」时重装上游节点（补偿可以在不重装节点的前提下被新 plan 激活），超出本期；好在 `push_history` / `sum_into_delayed` 早已按 `history.len() / 2` 取容量，后续瘦身不用碰热路径。 |
| D13 | **预算回归测试**：`STRUCTURE_QUEUE_CAPACITY × size_of::<GraphUpdate>()` ≤ 4 MiB、`size_of::<ExecPlan>()` ≤ 64 KiB、`size_of::<RtGraph>()` ≤ 16 KiB、`size_of::<ControlClipTable>()` ≤ 16 KiB、`size_of::<RtControlClip>()` ≤ 64 B。挡住「把曲线改回定长」「往 `ExecPlan` 再塞一张 `[_; 128]` 表」「把 plan 塞回队列」这类无意识膨胀。 |

### T3（轨道数：位宽是唯一真正的工作量）

| ID | 决策 |
| :--- | :--- |
| D14 | **MIDI 轨 16 → 32、音频轨 8 → 16**（model 与 engine 常量必须同值）。`DEFAULT_MIDI_TRACKS` 不动——新工程仍是 1 条可弹的轨，加轨由用户决定。 |
| D15 | **bake 掩码 u16 → u32**：R7/R8 的烤音位图按轨编号置位，16 位装不下第 17–32 轨（`1 << 16` 在 `u16` 上是溢出，debug 直接 panic）。链路一路穿过 `EngineCommand::SetMidiBake/SetCtrlBake`、`RtGraph::{bake_midi, bake_ctrl, baked_notes, baked_controls}`、`AudioEngine::set_*_bake`、UI 的 `recording.rs` 掩码构造。 |
| D16 | **顺手修掉一个潜伏的连坐**：`block.rs` 的两处烤音回放循环写的是 `0..MAX_AUTO_TRACKS.min(16)`——`baked_notes` 的位图是按 **MIDI 轨**置位的，却拿控制轨数当上界；过去两者都是 16 所以看不出来，扩到 32 后第 17–32 轨会静默丢烤音。改成各自正确的界（MIDI 用 `MAX_MIDI_TRACKS`、control 用 `MAX_AUTO_TRACKS`）。 |
| D17 | **控制轨维持 16**（`MAX_AUTO_TRACKS`）：它与 MIDI 轨不是 1:1 关系，且不在本次范围内；需要时单独扩（同一条掩码链路已变 u32，再扩只需改常量）。 |
| D18 | **节点预算够用，`MAX_NODES` 不动**：`allocate_track_chain` 每条 MIDI 轨只分配 2 个节点（instrument + delay，channel strip 复用 delay 作计量点）。32×2 + 16 音频轨 + mixer + master ≈ 82，离 128 还有余量给效果器与插件。 |
| D19 | **mixer 通道是新的瓶颈（记录，不扩）**：`MAX_MIXER_CHANNELS = 32`，48 条源轨无法全部进同一个 mixer。通道数历来由用户手动增长（`MIN_MIXER_CHANNELS = 1`），本期不改；需要更多时是 mixer 的容量问题，不是轨道的。 |
| D20 | **项目文件格式不变**：两侧上限只是校验界，不落字段，`PROJECT_VERSION` 不动。旧工程（≤16 轨）照常打开；新工程在新版本打开后可超过 16 轨，回到旧版本会被 `validate` 拒绝——这与既有的「上限即版本边界」口径一致。 |

### 不做（本期）

- ~~**MIDI 轨 16 → 32 / 音频轨 8 → 16**~~：已作为 T3 交付（见下）。
- **每 clip 音符上限**：`MAX_CLIP_NOTES` 65 536 只是文档健全性界，引擎侧早就没有硬上限（note `Vec` 由控制侧持有），不改。
- **clip/track 数**：128 clip/轨在表改走堆之后已是「一首歌够用」的量级，不动。

## 4. 实施

### T1

1. `model`：`MAX_CURVE_POINTS` 64 → 512、`MAX_ARRANGEMENT_BARS` 256 → 1024、`MAX_MARKERS` 32 → 128。
2. `engine/realtime/automation.rs`：`RtAutomation { enabled, points: Vec<RtAutoPoint>, interp }`；`is_active()` = `enabled && !points.is_empty()`；`push` 追加（控制侧 / 测试用）；删 `MAX_AUTO_POINTS`（含 `realtime/mod.rs` 的 re-export 与 `ui` 的引用）。
3. `RtControlClip` 去掉 `Copy`：`[RtControlClip::default(); N]` → `std::array::from_fn(|_| RtControlClip::default())`（`sequencer.rs` / `block.rs` / `editing.rs` / `headless.rs`）。
4. `engine/realtime/sequencer.rs`：`MAX_PENDING_OFFS_PER_TRACK` 16 → 64；`set_pending_off` 改返回「需要立刻 off 的音高」，两处 note-on 分支当天发出。
5. `headless.rs`：`control_clip_table` 不再 `take(MAX_AUTO_POINTS)`（模型已保证 ≤ 512）。

### T2

1. `model` / `engine/realtime/graph.rs`：`MAX_NODES` 64 → 128、`MAX_CABLES` 256 → 512、`MAX_MIDI_FANOUT` 4 → 8。
2. `graph.rs`：`SetTopology.plan` 装箱、`plan_trash_channel`（8 槽）+ `RtGraph::{take_plan_trash, recycle_plan}`；`slots` 改 `Box<[Option<NodeSlot>]>`。
3. `engine.rs` / `ui`：取走 plan 垃圾消费端，`reclaim_plans()` 与既有 reclaim 同帧排空。
4. `graph.rs` 测试模块：预算断言（D13）+ 旧 plan 回收断言。

### T3

1. `model` / `engine/realtime/mod.rs`：`MAX_MIDI_TRACKS` 16 → 32、`MAX_AUDIO_TRACKS` 8 → 16。
2. 烤音掩码整链 `u16` → `u32`：`EngineCommand::{SetMidiBake, SetCtrlBake}`、`RtGraph` 的四个 bake 数组与两个 setter、`AudioEngine::set_{midi,ctrl}_bake`、`ui/recording.rs` 的掩码构造。
3. `block.rs`：两处烤音回放循环的上界各归其位（D16）。
4. 测试：第 32 轨（index 31）的烤音能落进 capture；32 MIDI + 16 音频的 `validate` 边界；`ExecPlan` 预算仍达标。

## 5. 测试

- 曲线：512 锚点的曲线能完整进 `RtControlClip` 且在两端保持端点值；`Smooth` 插值在 512 点下与模型 `sample_curve` 的镜像点一致（沿用既有镜像测试的采样点）；500 点曲线经 `headless` 装配后点数不减。
- pending offs：64 个同时挂起不互相覆盖；第 65 个到来时挤出「最晚到期」的那个并当天发 off，表内仍在的 64 个按原时刻释放（不挂音）。
- 小节：`MAX_ARRANGEMENT_BARS` 边界（1023 小节合法、1025 越界报错）。
- 预算：`GraphUpdate` × 队列槽数 ≤ 4 MiB、`ExecPlan` ≤ 64 KiB、`RtGraph` ≤ 16 KiB、`ControlClipTable` ≤ 16 KiB、`RtControlClip` ≤ 64 B。
- 拓扑交换：旧 plan 经 `plan_trash_channel` 回到控制线程（断言拿到了被替换的那一份、且只回一份）。
- T3：`midi_track_validation_rejects_overflow`（32 轨通过、33 拒绝）、`the_last_midi_track_is_scheduled`（第 32 轨的音符真的被调度，挡住「某处还写着 16」）、`bake_tables_upsert_clear_and_share_a_source` 增加 `1 << 31` 掩码断言、编译期断言 `MAX_MIDI_TRACKS/AUTO_TRACKS <= u32::BITS`（掩码位宽不够就编不过）。
- 回归：`cargo test --workspace` 全绿；节点/接线上限的既有校验测试改为引用常量（不写死 64/256）。

## 6. 风险

| 风险 | 处置 |
| :--- | :--- |
| `RtControlClip` 失去 `Copy` 后有隐藏的按值使用 | 编译器直接报错；已核对求值路径全为引用，`mem::replace` 只作用于 `Box<ControlClipTable>` 指针 |
| Vec 让 RT 线程持有堆指针 | 与 `MidiClipTable`（note `Vec`）同一套协议：控制侧建、RT 只读、旧表经 trash queue 回控制线程 drop |
| 结构队列被瞬时打满 | 槽数保持 256（装载工程的突发是一次一节点 + 一张 clip 表）；满时 `expect` 在**控制线程** panic，不违铁律。PDC 环 16 MiB 与「音频表仍内联」记录为后续项 |
