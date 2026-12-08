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
| `ExecPlan` / `GraphUpdate` / 结构队列 | 24 320 / 24 672 / 6.0 MiB | 不变（T2 处理） |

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

### T2（结构尺寸，需要同时压别处才能不涨内存）

| ID | 决策 |
| :--- | :--- |
| D8 | **节点 64 → 128 / 接线 256 → 512 / MIDI 扇出 4 → 8**（model 与 engine 常量必须同值）。 |
| D9 | **结构队列 256 → 128 槽**：`ExecPlan` 随节点翻倍到 ~47 KiB（`event_out` 32 KiB），128 × 47 KiB ≈ 6.0 MiB —— **节点翻倍而队列内存与今天持平**。槽数够用：生产者（UI 线程）每个编辑动作推 1–3 条，消费者每块（2.7 ms）排空一次，128 槽是几十帧的积压余量。 |
| D10 | **PDC 环维持 16 384 帧/节点**（128 KiB），满 128 节点 = 16 MiB，本期接受。按需分配需要在 plan 由「无补偿」转「有补偿」时重装上游节点（补偿可以在不重装节点的前提下被新 plan 激活），超出本期；好在 `push_history` / `sum_into_delayed` 早已按 `history.len() / 2` 取容量，后续瘦身不用碰热路径。 |
| D11 | **预算回归测试**：断言 `STRUCTURE_QUEUE_CAPACITY × size_of::<GraphUpdate>()` ≤ 8 MiB、`size_of::<ControlClipTable>()` ≤ 16 KiB、`size_of::<RtControlClip>()` ≤ 64 B。挡住「有人把曲线改回定长」「有人往 `ExecPlan` 里再塞一张 `[_; 128]` 表」这类无意识膨胀。 |

### 不做（本期）

- **MIDI 轨 16 → 32 / 音频轨 8 → 16**：牵动 `u16` bake 掩码（`RtGraph::bake_midi` 的 track bitmask）、`GraphLevels.tracks`、mixer 通道映射与 UI 行布局，是独立一批（记为 T3，未立项）。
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
2. `engine/realtime/voice.rs`：`STRUCTURE_QUEUE_CAPACITY` 256 → 128。
3. `graph.rs` 测试模块：预算断言（D11）。

## 5. 测试

- 曲线：512 锚点的曲线能完整进 `RtControlClip` 且在两端保持端点值；`Smooth` 插值在 512 点下与模型 `sample_curve` 的镜像点一致（沿用既有镜像测试的采样点）；500 点曲线经 `headless` 装配后点数不减。
- pending offs：64 个同时挂起不互相覆盖；第 65 个到来时挤出「最晚到期」的那个并当天发 off，表内仍在的 64 个按原时刻释放（不挂音）。
- 小节：`MAX_ARRANGEMENT_BARS` 边界（1023 小节合法、1025 越界报错）。
- 预算：`GraphUpdate` × 队列槽数 ≤ 8 MiB、`ControlClipTable` ≤ 16 KiB、`RtControlClip` ≤ 64 B。
- 回归：`cargo test --workspace` 全绿；节点/接线上限的既有校验测试改为引用常量（不写死 64/256）。

## 6. 风险

| 风险 | 处置 |
| :--- | :--- |
| `RtControlClip` 失去 `Copy` 后有隐藏的按值使用 | 编译器直接报错；已核对求值路径全为引用，`mem::replace` 只作用于 `Box<ControlClipTable>` 指针 |
| Vec 让 RT 线程持有堆指针 | 与 `MidiClipTable`（note `Vec`）同一套协议：控制侧建、RT 只读、旧表经 trash queue 回控制线程 drop |
| 128 槽结构队列被瞬时打满 | 满时 `expect` 在**控制线程** panic（不违铁律），且 128 槽 ≈ 几十帧积压；PDC 环限制（16 MiB）已记录为后续项 |
