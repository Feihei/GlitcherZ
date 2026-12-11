# 键盘输入节点路由（Keyboard Input Routing）

> ID: F-064 · 域: PATCH / UI / ENGINE
> 状态：已交付（2026-12-11 立项；M1–M4 完成）
> 关联：`plugin-gui.md` §8（G6 原文；路由决策已整体迁出，那里只留节点本体与指针）、`midi-nodes.md`（D1 端口身份、D10 投递路径、§7 单源校验）、`recording.md`（R6 D31/D33 录音接管）、`node-graph.md`（D3 连线三类型）

## 1. 问题

G6 把 vk 定义成「输入端口」：**先拉线，才发声**（`plugin-gui.md` §8：「无 fallback」「默认工程带一条可见、可删的真实连线」）。用到实际工作流里有三个问题：

1. **试听前必须先接线**。`Ctrl+L` 只是补丁式的快捷键（`patch_ops.rs:2396`），多数时候用户只想「点一下这台合成器，弹两下听听」。
2. **拖线会顶掉时间轴 MIDI 连线**。`connect_keyboard_midi`（`patch_ops.rs:2273`）先调 `clear_midi_sources`（`:2094`）清掉目标的所有 MIDI 入射，而 `toggle_audition_route` 直接 push 连线不清——同一个动作两种语义。这次清空本身也是多余的：键盘连线是**文档态外部源**、不进引擎图（`engine_sync.rs:95` 只用 `NoteAtNode`），与时间轴 `MidiTrack` 连线在 RT 图里互不冲突；`GraphDoc::validate` 的 `midi_external_in` 不设上限，注释也明确写着 "Timeline + keyboard together stay legal"。更糟的是清空会把 `arp → 合成器` 一起删掉（同属 `Midi→Node`），把琶音链打断。
3. **扇出是隐式的、且与选中无关**。一个输出口可拉多条线，叠音因此可行，但「我现在到底在弹哪台」既不来自选中也不来自焦点，弹出声要先把 patch 读一遍。
4. **pin 路径绕过 MIDI 效果器**。`keyboard_routes_from` 原来是 BFS 后**只返回 `Instrument`**，所以 `vk → arp → 合成器` 这种连线里 arp 一个音符都收不到，音符直奔合成器——看起来就是「琶音器坏了」。M2 改成「走到直接目标就停」。

## 2. 目标与非目标

**目标**

- 选中一台合成器就能弹，不需要任何连线；同时保留显式连线的叠音能力。
- 「一个输入节点去哪」变成**节点自己的属性**，且能在 patch 上看见。
- 补上「临时闭麦」：保留意图与连线，但不发声、不入 take。

**非目标**

- 不做全局「自动连接的 MIDI 输入设备」设置：source 与 route 是正交维度，两个源（电脑 + 控制器）都要跟随时不能二选一。
- 不做「唯一 follow 节点」约束（见 D8）。
- 不做隐式路由的持久化拓扑（见 D3）。
- 不引入 EngineCommand 级别的「关闭某个源」新命令（见 D11）。

## 3. 决策

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| D1 | 路由怎么表达 | **每个节点两档**：`follow`（跟随选中，隐式）/ `manual`（用显式连线，可多目标 = 叠音）。`NodeDoc::Keyboard` 加 `follow: Option<bool>`（`None` 按 source 推导，见 D2），UI 是 `keyboard_source_panel`（`keyboard.rs:276`）里的二选一 radio，与 source picker 并列——源和路由各一处，不做「全局自动源」。 |
| D2 | 默认值 | **新建节点一律 `follow`**，`Computer` 与 `Device` 同权（`patch_ops.rs` 的 `KeyboardDevice` 分支写 `Some(true)`）；字段缺省（`None`）的旧文档仍按 source 推导（Computer→true / Device→false），零迁移。理由：插上设备、加节点、弹奏必须立刻有声——「出生即 manual 且零连线」的节点是静音，与坏掉的设备无法区分（2026-12-11 实测踩到：MidAir 收得到音符、节点没声）。`manual` 是显式选择，不是默认。**默认工程同时改**：`default_graph_doc` 去掉 `keyboard_midi(vk, track0_voice)` 那条预置线（否则新工程一出生就是 pin 态，跟随选中看不见），单测 `default_project_ships_one_routed_computer_keyboard`（`lib.rs:10408`）改为断言「无连线 + follow」。 |
| D3 | 隐式路由写不写文档 | **不写**。follow 不生成 `CableDoc`、不入 undo、不改 `GraphDoc`；目标每帧由 UI 解析（沿用 `refresh_vk_targets`，`keyboard.rs:217`）。理由：selection 是纯 UI 态，落成连线会让每点一下都成为一个 undo 步、并把「点选历史」写进工程。补偿：画布画 transient 虚线 ghost（沿 `paint_cable` 的贝塞尔，样式取 `dormant_cable_track` 那条 0.3 alpha 通路，`patch.rs:3551`/`:4470`），不参与 hit-test、选中与删除。**每条输入节点各一条**（Computer 与 Device 同权）——只有电脑键盘有虚线时，「这台控制器现在弹哪里」只能去状态栏找答案。 |
| D4 | 显式连线的地位 | **pin，优先于 follow**。节点有任何 MIDI 出线时按连线投递（多目标合法，即叠音/分层），follow 不生效；删掉最后一条连线自动回到 follow（虚线当场出现）。拖线 = pin，沿用现有手势，不加新命令。 |
| D5 | 要不要 mute 档 | **要，但做成与 route 正交的 `muted: bool`，不是第三档**。理由：`manual` + 零连线已经是静音，第三档与它语义重叠，且在画面上长得一样、后续行为不同；正交之后才有「保留连线但临时闭麦」。mute 必须 **同时 gate 录音接管**（`keyboard_live_routes` 的 tracks 与 nodes 都清空），并 **先补 Off 再清目标**（丢 note-on 的同时会丢 note-off，按住的音会钉死）。画布：连线用 dormant 的 0.3 alpha，节点压暗 + 可点击的 `M` 徽标（标题带右端，与 Inspector 复选框是同一个开关、同一步 undo；任何缩放都画，钳到 12–26px，且不压到键盘条）。 |
| D6 | 「选中的合成器」怎么定 | `PatchState` 新增显式 `audition_target: Option<u64>`，**不**从 `selected_doc_nodes()` 的顺序推导（`patch.rs:2787` 的 Vec 顺序框选时是几何序，不是点击序）。只在选区含 `Instrument` 时改写；选中效果器 / 混音器 / 空白 → 粘住上一个；载入后无目标 → Track 1 的 instrument。 |
| D7 | 选中带 MIDI FX 的合成器 | 目标解析的最后一跳是 **MIDI 链头**：从选中合成器沿 `Node→Node` MIDI 入线上溯（`Arpeggiator` / `Portamento`），投给链首而不是合成器本身，否则琶音被绕过、用户以为节点坏了。纯函数 `midi_chain_head(doc, id) -> u64` 放 model。 |
| D8 | 多个节点都 follow | **允许**，不需要唯一性约束。同一乐器接受多个**外部** MIDI 源本来就合法（`validate` 的 `midi_external_in` 不设上限），两个节点跟随选中只是「两个物理源弹同一个目标」，不构成 double trigger。真正冲突的只有「同一个按键投两次」，与节点数无关。source 唯一性（`lib.rs:6054` 一源一节点）保持不变，它保证不会有两个节点抢同一个设备。 |
| D9 | 录音接管 | R6 D31 不变：vk 有 `TrackIn{Midi}` 连线时只走该轨（播放与录音一条路），此时 follow 不生效，状态栏写 `Keys → T2 rec`，面板明示「selection is dormant while wired to a take」。听的和录的必须是同一个音源，不能拿「选中不同合成器」当绕过。 |
| D10 | Device 跟随 / mute 的前置 | 原实现里 `MidiInputHub::set_bindings` 只重发布 targets，**没有 held 表、没有 NoteOff 补偿**：目标一变或端口一关就漏音。M4 补了 `PortRoute`（128 槽定容表，`NoteEvent` 无 channel 故按音高折叠）；同一列表重发布是 no-op，所以每帧调用安全。**释放分三种**：关端口与 `close_all` 立刻 `release` 到旧目标（连接没了，永远等不到 off）；路由变**空**（mute / 目标被删）同样立刻释放；路由 A→B 则存 `pending`，等最后一个键松开再切换（见 D15）。修好后 `Device` 的 follow / mute 与 `Computer` 同权，顺带修掉「拔线未送 Off」。表按音高定容而非「≤32 键」：MIDI 音高本来就是 0..=127。 |
| D11 | 怎么关掉一批音 | **不要用 `EngineCommand::Panic`**：它是全局的（`commands.rs:490`：all 128 pitches, every node），会把正在回放的轨一起掐掉。按目标补 Off 即可（复用 `refresh_vk_targets` 的循环，`keyboard.rs:233`）。将来若要一次关掉一个源，必须新增按节点/按轨的 panic 目标，不能复用全局。 |
| D12 | 外部源互斥吗 | **不互斥，也不互相清理**。`connect_keyboard_midi`（`patch_ops.rs:2273`）与 `connect_midi_source`（`:2155`，同样调 `clear_midi_sources`）都不再清掉对方：键盘线不进引擎图，时间轴线走 `midi_targets`，两条线可以同时进一台合成器。保留的清理只有「MIDI 效果器来源 ↔ 外部来源」（`validate` 的 `midi_event_in > 0 && midi_external_in > 0`，与引擎 fan-in 预算一致）。最小改法可先只动键盘分支，但两条路径此后语义仍不对称，见 M1。 |
| D13 | 状态栏与文案 | `Keys → #12 (selection)` / `Keys → #12 #18 (pinned)` / `Keys → T2 rec` / `Keys → none` / `Keys → none (muted)`。删掉「Keyboard is not wired: cable the input node…」（`keyboard.rs:177`）与面板里的同义提示，改为「Select a synth in the patch, or cable this input」。`status_bar.rs:114` 的 `keys_text` 按新四态重写。 |
| D14 | 删掉 follow 节点 | **不自动转移**给别的节点（沿用 §8「设备掉线不自动重绑」的约定）。回落给 Computer 节点；没有就静音 + 状态栏说清。 |
| D15 | 目标变更的时机 | **等最后一个键松开**，电脑键盘与硬件同权。按住和弦时点选另一台：目标不变、新按的键仍走旧源；全部松开后切换。**判据是事件，不是每帧采样**：`PortRoute::track` 返回「最后一个音的 off」这个边沿、`MidiInputStats::all_off` 累计次数，UI 每帧比较计数器置 `vk_release_wake`；电脑键盘的最后一个 note-off 置同一 wake。只采样 `held == 0` 会漏掉「一帧内松-按」——表永远不空、延迟的切换永不生效。**还有一个更硬的前提：帧本身得存在**——egui 是事件驱动的，演奏 MIDI 控制器期间界面可以几秒不重绘，`refresh_vk_targets` 根本没跑（2026-12-11 实测：5 秒零帧，边沿计数停在旧值）。所以 `MidiInputHub::set_waker` 让**每条 note** 唤醒一次界面，否则「松开再弹」等的是下一次鼠标事件。wake 一次性消费。显示侧：`refresh_vk_targets` 仍以挂起为准，所以状态栏/虚线画的是**实际**投递目标。兜底：`PortRoute::retarget` 在 `held` 非空时存 `pending`；例外是路由变**空**（mute / 目标被删）立即释放。 |

## 4. 状态矩阵

| route | muted | 有连线 | 行为 | 画布 |
| :--- | :--- | :--- | :--- | :--- |
| follow | 否 | — | 弹选中的合成器（单目标） | 虚线 ghost 到目标 |
| follow | 是 | — | 不发声，保留跟随意图；解除后立即生效 | 灰虚线 + 压暗 + `M` 徽标 |
| manual | 否 | 有 | 投给全部连线目标（叠音） | 实线 |
| manual | 是 | 有 | 线保留、不投递 | 0.3 alpha + 压暗 + `M` 徽标 |
| manual | 任意 | 无 | 静音 | 无线，`Keys → none` |
| 任意 | 任意 | `TrackIn{Midi}` | 忽略上面全部，只走该轨（D9） | 该线正常，直接连线 dormant |

## 5. 数据与持久化

| 项 | 位置 | 序列化 | 备注 |
| :--- | :--- | :--- | :--- |
| `follow: Option<bool>` | `NodeDoc::Keyboard` | 加性字段，`#[serde(default)]`；写时落显式值 | `None` = 按 source 推导（Computer→true / Device→false），旧工程零迁移，`PROJECT_VERSION` 不变 |
| `muted: bool` | `NodeDoc::Keyboard` | 加性字段，`#[serde(default)]` | 持久化但必须有高可见度（画布压暗 + 徽标 + 状态栏），否则「载入后键盘不响」无从查起 |
| `audition_target` | `PatchState` | 不持久化 | 纯 UI 态；将来若要「载入恢复上次试听目标」，放 `LayoutDoc` 视图数据，不进拓扑表 |

## 6. 触点

| 层 | 文件 | 内容 |
| :--- | :--- | :--- |
| model | `lib.rs` | `NodeDoc::Keyboard` 两个新字段 + 推导默认；`keyboard_routes_from` 语义收窄为「pin 的显式目标集合」；新增 `midi_chain_head(doc, id)`；`default_graph_doc` 去掉预置 vk 连线（D2） |
| model | `lib.rs`（validate） | 不需要新增约束（D8）；`midi_external_in` 注释补充「键盘与时间轴同源可共存」 |
| ui | `lib.rs` | `keyboard_live_routes` 扩成 `(tracks, nodes)` 的四态解析（follow / pin / mute / takeover），保持纯函数 |
| ui | `keyboard.rs` | `refresh_vk_targets` 走新解析；mute / 目标变更时补 Off；`set_keyboard_mute`（面板复选框与画布徽标共用，一步 undo）；`send_to_vk_targets` 的空路由提示改文案 |
| ui | `patch_ops.rs` | `connect_keyboard_midi` 与 `connect_midi_source` 去掉 `clear_midi_sources`；`toggle_audition_route`（`Ctrl+L`）语义改为 pin/unpin；转发 `PatchAction::KeyboardMute` |
| ui | `patch.rs` | follow 的虚线 ghost 绘制；muted 节点压暗 + 标题带 `M` 徽标（`keyboard_mute_badge` / `PatchAction::KeyboardMute`）；`audition_target` 在节点点击处更新 |
| ui | `status_bar.rs` | `keys_text` 四态 |
| engine | `midi_input.rs` | `PortRoute { targets, held: [bool; 128] }`：回调在锁内更新 held 与拷贝 targets；`retarget` / 关端口 / `close_all(&sender)` 先 `release` 到旧目标（无新 EngineCommand、不改实时路径） |

## 7. 里程碑

- **M1（bug 修复，已交付 2026-12-11）**：D12——两条 connect 路径都不再清外部源；补三条单测（键盘线 + 时间轴线共存不被删；`arp → 合成器` 不会被新连线删掉、且外部源被拒而非静默清链；无 MIDI 输入的目标被拒）；引擎拒绝时文档一并回滚。
- **M2（纯函数，已交付 2026-12-11）**：`NodeDoc::Keyboard` 加 `follow: Option<bool>` / `muted: bool`（加性、`PROJECT_VERSION` 不变；旧文档 `None` 按 source 推导）；`NodeDoc::follows_selection` / `is_muted`；`GraphDoc::midi_chain_head`（带 visited 集合，非法环不死循环）；`GraphDoc::keyboard_live_routes(node, selection) -> KeyboardLive`（四态：mute → takeover → pin → follow）；`keyboard_routes_from` 收窄为「直接目标」（修掉顺带发现的 §1 第 4 条：arp 收不到音符）。单测 7 条覆盖四态 + 链头 + 环 + 旧文档解析。UI 侧只剩传参（`audition_target` 字段先落位，M3 才写值），行为与 M1 后一致。
- **M3（UI，已交付 2026-12-11）**：面板 Route 二档 radio + `Mute` 开关（各一步 undo）；`PatchState.audition_target` 在 `point_select` 里由 instrument 点击写入并保持粘住；`GlitcherZApp.vk_audition_target` 是生效值，`HeldNotes` 非空时延后切换；无选区回落 `selected_track` 的 instrument → Track 1；画布虚线 ghost + muted 压暗 + 标题带 `M` 徽标（与面板复选框同一开关，任何缩放可点）；状态栏四态；默认工程去掉预置连线（连线 4 → 3）；`Ctrl+L` 文案改为 pin/unpin。
- **M4（device 侧，已交付 2026-12-11）**：`midi_input.rs` 新增 `PortRoute { targets, held: [bool; 128] }`；回调在锁内先 `track(parsed)` 再拷贝 targets（「哪些音在响」与「发给了谁」不会分家）；`retarget`（同一列表 no-op，故每帧调用安全）/ 端口关闭 / `close_all` 三处都先 `release` 到**旧**目标再切换；`close_all` 签名加 `&CommandSender`。`Device` 的 follow / mute 与 `Computer` 同权（面板 radio / 复选框与画布 `M` 徽标都解除门禁），顺带修掉「拔线未送 Off」。新建 `Device` 节点改为 `follow: Some(true)`（D2），状态栏对每个硬件节点用与 `Keys` 相同的措辞报路由（`MidAir → T1 (selection)` / `→ none`），`open_port` 成功后 `log::info!` 记端口与目标数。**当日实测后追加**：ghost 改为每个输入节点各画一条（D3）；`retarget` 改成 A→B 走 `pending`、只有变空才立即释放（D15），`MidiInputHub::held_notes()` 让 UI 的挂起判定也覆盖硬件（D15）。单测 5 条：释放到旧目标 / off 清槽 / 同列表不打断 / A→B 等松键 / mute 立即释放。

每阶段 `cargo fmt && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`（沙箱外）。

## 8. 验收

- 新建工程：不拉任何线，选中 Track 1 的合成器即可弹；点另一台合成器，松开按键后目标切换。
- 拖一条 vk 线 → 变 pin（虚线消失、实线生效）；删掉 → 虚线立即回来。
- 选中效果器 / 混音器 / 空白 → 继续弹上一台，不断音；`keys_text` 不跳成 `none`。
- 选中带琶音器的合成器 → 琶音仍生效（D7）。
- mute：按住键时切 mute 无挂音；录音中的 take 不再写入；解除后立即恢复节目。
- 键盘线与时间轴线同时进一台合成器，互相不顶掉；原有 `arp` 链不被拖线打断。
- 两个节点都设 follow → 两者都弹同一个目标，无异常。

## 9. 开放问题

1. **外部源多路混流**：`validate` 允许「时间轴 + 键盘」同时进一台乐器，却拒绝「键盘经 MIDI 效果器 + 时间轴」同时进一台（`midi_event_in` 与 `midi_external_in` 互斥）。要不要放宽成「多源混流」需要单独决策——涉及引擎事件边与 track feed 的合并语义。
2. **`MAX_MIDI_FANOUT` 文档漂移**：代码 8（`graph.rs:80`），`plugin-gui.md` §8 仍写 4，随本次搬迁一并订正。
3. **~~Device follow 的 held 表容量与 AllNotesOff 语义~~（M4 已定）**：表按音高定容 128 槽（不按「32 键」猜），一个端口的目标集合变化时补 Off 给**旧目标**、不用全局 All Notes Off —— 端口之间互不干扰，且不会掐到正在回放的轨。
4. **mute 的「温和」变体**（只挡 note-on、放行 note-off）：不做。Off 与 On 走的不是同一个源，反而更难解释。
