# 编曲时间轴（Timeline）Spec

> 状态：定稿（2026-10-08，经实测反馈 + 四项决策对齐）。
> 上游：`node-graph.md`（节点图架构，P1-P5d 已完成）。本 spec 定义真正的编曲时间轴，替换当前"每轨单循环 clip"的鼓机模型。

## 1. 背景与问题

实测反馈（2026-10-08）：

1. **Piano roll 画音符不发声**——根因：UI 从未提供 `TrackSource` 切换控件，所有轨永远停在 `Steps` 源，piano roll 编辑的 clip 被下发但调度器不看（`lib.rs` 中 `midi_tracks[].source` 无任何赋值点）。
2. **固定 4 轨**——模型/引擎已动态化（上限 16），但 UI 无加轨/删轨按钮。
3. **没有真正的时间轴**——当前是"全局一个循环位置 + 每轨一个自循环 clip"的鼓机模型：无绝对时间、无 clip 摆放、无编曲长度。

## 2. 目标形态

- 多轨 **arrangement timeline**：行 = 轨道（MIDI 轨 + control 轨，动态增删），轨上插 clip（有绝对位置与长度）。Edit 标签页跟随 clip 选区：选中后切到 Edit 即打开该 clip（MIDI clip → piano roll；control clip → 曲线编辑），双击是同一件事的快捷方式；没有可编辑的选中 clip 时 Edit 只给提示。
- 节点图中 **timeline 作为一个无输入口、多输出口（n = MIDI 轨数 + control 轨数）的不可删除节点**，把 MIDI / control 数据流投递到 instrument / effect 节点。

## 3. 决策

| # | 决策 | 内容 |
| :--- | :--- | :--- |
| D14 | Steps 退役 + clip 平铺（W2，2026-10-31 交付；语义 2026-11-04 修订） | `TrackSource::Steps` / pattern / 16-step 面板移除，统一 clip 模型。**clip 在 timeline 上平铺**：`span_ticks` 是容器、`loop_ticks` 是内容周期，内容在 `[start, start+span)` 内按 `loop_ticks` 循环（调度 `start + k·loop`，笔记与 control 曲线一致）。UI：块内按周期画**虚线分隔缝 + 重复段淡色**，标签追加 `×N`，与单周期长 clip 的纯色块区分；MIDI 块另外绘制只读音符缩略图（与 curve 预览同层）。拖右缘 = 扩展/缩短 clip 时间：单周期 clip 的 `loop` 随 `span` 同步（钢琴卷帘可编辑范围随之扩展），平铺 clip 保持重复次数、周期随 span 缩放。`Alt+T` 是独立的平铺工具（见 D29），`K` 刀切拒绝平铺 clip（需要相位相对的 loop 原点，模型不承载）。 |
| D15 | clip 表走结构队列（2026-10-28 修订） | 每轨 ≤ **32** 个 clip（2026-10-28 二次修订：原 8 个是命令队列时代的副产物；**F-041 M10 提到 128，现行值见 `capacity-budget.md`**）；**单 clip 音符 / controller 数不再有引擎侧上限**（原 `MAX_CLIP_NOTES = 64` 是「整表塞进 `Copy` 命令槽」的副产物：真实 MIDI 一轨常 1000+ 音符，导入后直接不可保存）。修订后 note/ctrl 集合是**控制线程拥有的 `Vec`**：`MidiClipTable` 经结构队列（`GraphUpdate::SetMidiClips`）下发，音频线程 `mem::replace` 换入、把旧表推到 MIDI 垃圾队列由控制线程释放——与 audio clip 表（U6 D4）同一协议。命令队列回到小结构——control clip 表（`ControlClipTable`，F-060 前为定容 `Copy`、32 × ~544 B ≈ 17 KB/槽；F-060 改为 `Box` + 每 clip 64 B，整表 8 KiB）也一并迁到 `GraphUpdate::SetControlClips`，纯因体积而非所有权；它不需要垃圾回执：音频线程直接原地覆盖旧表。文档侧 `MAX_CLIP_NOTES = 65536` 仅作病态文件防线；导入按 `smf::IMPORT_CLIP_NOTES = 4096` 分块（同 start tick 的音符不切开，块数超 `MAX_CLIPS_PER_TRACK` 时自适应放大块长）。 |
| D25 | clip 数据 vs 命令分离（2026-10-28） | 结构性大数据（MIDI clip 表、audio clip 表）一律走结构队列 + 垃圾回执；命令队列只承载小而 `Copy` 的标量命令。判据：**载荷里带堆所有权（`Vec` / `Arc`）就不得进命令队列**——rtrb 按最大变体预分配，带 `Vec` 的变体只占一个表头（~24 B），定容数组变体却会把整条队列撑到 MB 级。 |
| D16 | 编曲长度内容自适应 | arrangement 末尾 = 所有 clip 结束位置向上取整到小节；播放到末尾自动停止；一期不做 loop region。安全上限 256 小节（防病态文档；**F-060 起 1024 小节**）。 |
| D17 | control clip 终点由连线决定 | 延续 D7：control 轨在 timeline 上只是时间容器，投递终点由节点图连线（`auto_routes`）决定；clip span 之外不投递（目标保持最后值）。删轨/改图不产生悬空绑定。 |
| D26 | clip 命名（W3a，2026-10-31） | 三类 clip 结构各加 `name: String`（`#[serde(default)]` + 空值不序列化，旧文档读作空，**`PROJECT_VERSION` 不动**）。空名 = 未命名，块内回落内容摘要（`N notes` / `N anchors` / wav 文件名）。入口两条：选中 clip 后 `F2`（Windows 惯例，多选时取本轨首个选中项），或 `Alt+双击` clip 块。编辑为块内就地 `TextEdit`（复用 track rename 的行内骨架：Enter / 失焦提交，Esc 取消）；提交发 `TimelineAction::RenameClip`，app 层 `begin_edit`/`commit_edit` 一步 undo，**纯呈现、不推引擎**。右键仍是删除（不改旧手势）。SMF 导出不写 clip 名，v1 只存工程内。 |
| D27 | loop 编辑规则（W2，2026-10-31；拉伸语义 2026-11-04 修订） | `resolve_loop(current, span, requested)` 只服务移动（`span` 不变，周期保持）与显式请求。T / 右缘拉伸走 `resolve_stretch_loop(current_loop, old_span, new_span)`：`loop == old_span`（单周期）→ `new_span`；`loop < old_span`（平铺）→ 保持 `old_span / loop` 的重复次数，周期按 span 缩放。`MoveResizeClip.loop_ticks` 由拖动起点快照计算，避免逐帧mutate造成漂移；不再读取 `Alt+拖右缘`。**音频 clip 不参与**（U11 裁剪语义，`loop_len` 返回自身 span）。文档不变量仍是 `1 ≤ loop ≤ span`，`PROJECT_VERSION` 不变。 |
| D29 | T 扩展时间 + Shift+T/Alt+T 平铺（2026-11-04） | T / 拖右缘 = 真正扩展 clip 时间：单周期 clip 的 `loop_ticks = span_ticks`，钢琴卷帘范围随 span 增长；已平铺 clip 的重复次数不变、周期随 span 缩放。平铺拆成独立工具，快捷键 **Shift+T 为主、Alt+T 备用**——Windows 上 Alt+字母是 `WM_SYSKEYDOWN`，松开 Alt 触发 `SC_KEYMENU` 进入菜单模式并吞掉后续鼠标事件直到 Esc（两次实测「提示显示 Tile 但 ghost/单击全无反应」的根因，应用层无法修复，故主入口换 Shift）。**平铺 = 按份增减重复**：单周期 clip（`loop == span`）以整段为周期，向右拖动每移过一个 clip 宽度 +1 份（`span = 原长 × N`）；**已平铺 clip 再进模态是调整重复次数**——周期保持其内容周期 `loop_ticks` 不变，往左减份、最少收回 1 份，不嵌套平铺（嵌套场景不好控制，用户拍板暂不做）；指针未移动时保持原样；ghost 显示目标块 + 虚线缝 + 块中心 `×M`；单击确认、RMB/Esc 取消，一次落点一步 undo。任意长度的 clip（含 1 小节）都能平铺。**模态不依赖按下瞬间的指针**：按住 Alt 时 Windows 可能丢掉 egui 光标（CursorLeft → PointerGone），因此 Tile 无指针也可进入（grab 先挂起、锁定第一个有效指针位置，无位移时保持默认周期）；其余模态（G/Shift+D/T）指针缺失时给出可见状态消息而不是静默失败。平铺块画虚线缝 + 重复段淡色 + 标签 `×N`，单周期长块保持纯色块。音频 clip 无平铺语义（模态拒绝）。MIDI 块新增只读音符缩略图，按 `loop_ticks` 平铺，与 curve 预览一致。 |

| D28 | clip 编组（W3b，2026-10-31） | 组是**跨轨、跨 lane 的扁平集合**：`Project.clip_groups: Vec<ClipGroup { id, name, color }>`（上限 64、id 唯一且非 0）+ 三类 clip 的 `group: Option<u32>`（serde default + 空值不序列化，**`PROJECT_VERSION` 不动**）。建组 `Ctrl+G`（选中 ≥1 个 clip，自动 `Group N` + 8 色调色板）与解组 `Ctrl+Shift+G`（选区触及的组整体解散，含选区外成员），均一步 undo。**选区扩组**：单击 / 框选命中任一成员即把选区扩到全部成员（幂等，在 `show()` 末尾每帧收敛）；`Alt+单击` 临时只选单个（`break_group`，下一次普通选择复位）。移动 / `Shift+D` 复制 / Delete 直接复用现有三表批量路径（跨轨同 kind 换轨、跨 lane 只做时间平移），引擎不感知组。视觉：块左缘 3 px 组色竖条 + 右下角组名（块宽 >110 px 时）。组名编辑与手动增删成员为后续项。**跨类型统一操作（2026-11-04）**：`G` / `Shift+D` 的混合选区（MIDI + Curve + Audio）作为刚性组一起移动——行位移按每 kind 各自行数钳制后取交集（`clamp_row_delta`），ghost / `filter_covered` / ops 批量路径本就按 lane 分发，arm 不再拒绝混合选区；`T`（无行位移）天然跨类型。 |
| D30 | 双击插入自动选中 + double-click 单击陷阱（2026-11-04） | 双击空轨道插入 clip 后**立即选中**（索引 = 插入前的 `clips.len()`，`timeline_add_clip` 是 push；selection 设置同时清掉第二 press 可能启动的 marquee）。**陷阱**：egui 的 `clicked()` 对双击的第二击也为 true，lane_row 的单击分支（点击空轨 → 清选区）在同帧晚于双击分支执行，会把刚设置的选区清掉——单击分支须跳过 `response.double_clicked()`。音频双击走 `AddAudioClip`（wav 对话框可能取消），不自动选中。集成测试 `double_click_insert_selects`。 |
| D32 | 拍号变化标记（Met 系列，2026-11-10 立项） | 拍号从「工程单值」扩展为「base + `meter_markers` 离散阶梯」，marker **必须落在当前段的小节线**上；所有小节换算改走预计算的 `MeterMap`（段起点 + 段起始小节号），`bar ↔ tick` 变分段累积。像素保持全局线性（`px_per_tick = px_per_bar / 第 0 段小节长度`），只有网格/标号/吸附按段变化。改拍号**不改写任何事件 tick**（沿用 `tempo-meter.md` D8）。详见 `spec/meter-map.md`。 |
| D31 | clip 临时静音（B2，2026-11-10） | 三类 clip 各加 `muted: bool`（`serde(default)` + `skip_serializing_if` 假值不序列化，旧文档读作未静音，**`PROJECT_VERSION` 不动**）。**非破坏性**：位置、长度、内容一概不动，只是不被调度——引擎侧 `RtMidiClip` / `RtControlClip` / `RtAudioClip` 各带 `muted`，音序器 `schedule_track_clips` 整块跳过、`value_at_absolute` 返回 `None`（目标保持最后值，与 clip 外一致）、`AudioTrackProcessor` 过滤；**span 仍计入 arrangement 末尾**（静音不得让曲子变短）。操作：`Ctrl` + 中键单击切换单个（中键因此仅在无 Ctrl 时平移）、`H` 静音选区、`Alt+H` 恢复全编曲（Blender hide / reveal-all 的映射）。`H` 是虚拟钢琴键位，故与 G/T/K 一样**焦点门控**（`owns_keyboard_focus`）。视觉：整块压一层 lane 底色淡出遮罩（波形/曲线/缝线一并淡显）+ 右上角 `M` 角标 + 标签降透明度，选中/编辑描边保持全强度。undo 一步；只重推被触及的轨道表。 |
| D33 | T 与平铺再次解耦（F-041 修订，2026-11-12） | v12 的「非破坏窗口」让 `span > length` 隐式循环，T 拉伸因此看起来像平铺。修订加 `MidiClip::repeat` / `ControlClip::repeat`（默认 false，`PROJECT_VERSION` 12 → 13；v12→v13 把所有 `span > length` 的旧窗口标 true 以保持旧平铺）：**T 不再产生平铺**，改为把窗口和可编辑内容一起延长——尾部扩展将 `length_ticks` 扩到窗口末端（新尾部空白可直接在卷帘写）；`T+S` 头部扩展向前补空白并右移内容，音符保持原时间位置；共享 data 自动 copy-on-write。拖右缘同样延长可编辑内容。`Shift+T` / `Alt+T` 显式设 `repeat = true` 后才按内容周期重复。复制语义同步改为 Blender 习惯：`Shift+D` 复制并**复制数据**，`Alt+D` 复制并**共享数据**（视图级扫描，Alt 丢指针也能进入模态）。详见 `clip-data-instances.md` D2/D3/D9 与 §4/§5。 |
| D34 | 同轨区间选择（F-041 review M9，2026-11-12） | 单击 clip 记录 `selection_anchor`；`Shift` + 单击同轨另一 clip 选中两者之间（按 `start_ticks` 排序）的全部 clip，**替换**当前选区；`Ctrl` 仍为追加单选；跨轨 `Shift` 退化为单选；锚点在无 `Shift` 单击 / 框选 / 清选区 / 切轨时更新。区间选之后仍走 D28 的组扩选（可能加入组内其他成员）。实现落点：`lane_row` 的单击分支，不新增 `TimelineAction`。 |

## 4. 数据模型（v4）

```ron
MidiTrack: ( name, clips: [MidiClip] )
MidiClip:  ( name?, group?, start_ticks, span_ticks, loop_ticks, notes: [Note] )   // notes 相对 clip 起点
AutomationTrack → Control 轨同构:
ControlTrack: ( name, clips: [ControlClip] )
ControlClip: ( name?, group?, start_ticks, span_ticks, loop_ticks, curve: [AutoPoint] )
AudioClip 同带 name?/group?（U11 的秒域裁剪字段见 `audio-trim.md`）。

Project: ( ..., midi_tracks, control_tracks, audio_tracks, clip_groups: [ClipGroup], graph )
ClipGroup: ( id, name, color )   // color = [u8; 3] RGB
```

`name?` = W3a 的加法字段（空字符串不写盘）；`group?` = W3b 的加法字段（`None` 不写盘）。

- 移除：`pattern` / `source` / 单 `clip` 字段、`TrackSource`。
- 校验：每轨 clip ≤ `MAX_CLIPS_PER_TRACK`（32 → 128，F-041 M10）、单 clip 音符 ≤ 65536（病态文件防线，见 D15 修订）、`span_ticks ≥ loop_ticks`、`start_ticks + span_ticks ≤ MAX_ARRANGEMENT_TICKS`（256 → 1024 小节，F-060）；越界报错不截断。
- `PROJECT_VERSION = 4`（T1 当时），无兼容读路径（Q5 延续）。**现状：v14**——其后 v5–v9 有迁移链，F-041 的 v11→v12 / v12→v13 / v13→v14 也都带迁移（见 `docs/project-files.md`）。

## 5. 引擎调度（Sequencer 重写）

- `RtMidiClip { start, span, loop_ticks, notes[64], note_count }` / `RtControlClip` 同构，定容 `[[RtMidiClip; 8]; 16]`。**T2 当时的形态；现状**：音符 / 控制器改由控制线程持有的 `Vec`（`RtMidiClip` 只留窗口 + 池索引，F-041），表定容 `MAX_TRACK_CLIPS = 128` × `MAX_MIDI_TRACKS = 32`（F-041 M10 / F-060），控制 clip 表每 clip 64 B（F-060）。
- 调度：块对应的绝对 tick 窗口 `[pos, pos+block_ticks)` 内，扫描每轨 clip 列表；clip 内容按 `loop_ticks` 周期在 `[start, start+span)` 内平铺（D14；UI 也按同一周期绘制缩略图与虚线缝）；命中的音符转 `(track, NoteEvent)`，pending_offs 机制不变。
- 自动化求值：查 control clips——span 内按周期映射曲线，span 外不投递。
- 走带：位置到达 arrangement 末尾自动 stop；块边界调度精度注记延续（≤1 block jitter）。

## 6. 分阶段计划

- [x] **T0 快修**（不动数据模型）：默认音源切 `Clip`（piano roll 立即可听）；移除步进音序器 UI 区块；加/删 MIDI 轨按钮（引擎 `register_track_chain` / `remove_node` 已有，文档与引擎同步）。✅ `5915e99`
- [x] **T1 模型 v4**：`MidiClip`/`ControlClip` + 校验 + 往返测试；`PROJECT_VERSION = 4`。Steps/Pattern/TrackSource/gate 退役，`AutomationTrack` → `ControlTrack`（clips 顶层化）；UI 过渡期 piano roll / lane 暂编**首 clip**，engine 仍按首 clip 循环调度（SetSource 强制 Clip），窗口调度重写归 T2。
- [x] **T2 引擎 timeline 调度**：`RtMidiClip`/`RtControlClip` + clip 表下发（T2 时经命令队列；2026-10-28 起 MIDI 表改走结构队列，见 D15 修订 / D25）+ 窗口调度 + 内容自适应停止 + automation clip 求值。✅ `Sequencer` 重写为绝对时间窗口扫描（clip 平铺 `start + k·loop`、span 边界截断、arrangement end 自动停但 pending off 继续放完）；`SetPattern/SetSource/SetGate/SetClip/SetAutoTrack` 全部退役（engine 默认 clip span=0=空表）；控制轨求值改为首个覆盖当前位置的 clip。
- [x] **T3 编曲视图**：`timeline.rs`——行 = 轨、clip 块（拖动移位/拖边调长/删除）、双击跳转 Edit 标签页（piano roll / lane 复用）、轨头（增删轨/静音/选择）、标尺与小节网格、播放头。
- [x] **T4 画布 timeline 节点**：显式 Timeline 节点（无输入、n 输出口、不可删除），per-track 源小节点从画布移除；`PortRef::MidiTrack/AutoTrack` 语义不变，纯呈现层合并。✅ 画布单 Timeline 实体（端口 = MIDI 轨 + control 轨，带 T/A 标签），`timeline_port_ref` 为端口→轨映射唯一真源；`CanvasId::MidiTrack/AutoTrack` 退役。**2026-10-26 扩展**：端口序 = **MIDI → Curve → Audio**，映射唯一真源改 `timeline_port_kind`（`TimelinePort::{Midi,Auto,Audio}`）；U6 的 `NodeDoc::AudioTrack` 节点也折进 timeline node（不再单独画框，端口标签 T/C/A），见 `audio-track.md` §4 补充决策。
