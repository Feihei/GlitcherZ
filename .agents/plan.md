# 计划与状态 — GlitcherZ

> 管计划与进度。已完成系列的实施记录在 `implementation.md`（末尾「系列实施补记」章收纳 2026-11-11 自本文件归位的内容），设计在 `.agents/spec/`；本文件只留路线图、未完成项与活跃系列。

## 路线图（按顺序实施，勿跳步）

1. ✅ `cpal` 输出正弦波（验证音频管线）
2. ✅ `egui` 集成 + 参数滑块实时控制正弦波频率（验证跨线程通信）
3. ✅ 音量包络 + 简单滤波器（第一个完整合成器）
4. ✅ 步进音序器（16 步，触发合成器）
5. ✅ 多轨 + 混音器 + 简单效果器链
6. ✅ 钢琴卷帘 MIDI 编辑
7. ✅ 项目保存/加载（RON）
8. ✅ 自动化曲线
9. ✅ CLAP 插件宿主（先于 VST3，API 更简洁）
10. ✅ VST3 插件宿主（乐器/效果器已集成进 model/UI）

## 当前状态（2026-12-13）

路线图 1–10 全部落地；基础功能、节点图、MIDI 编辑、插件宿主、可用性（U 系列）、录音（R 系列）、内建效果器（E 系列）、声源扩展（Y / Z / B 系列）与交互打磨（I 系列）均已交付。已完成系列的设计与实现位置见下方「历史系列索引」——本文件不再逐项记录它们的实施细节。

- **进行中**：Met 系列（吸附统一 + 拍号变化）**已收官**（M1–M5b 全部交付）；Aud 系列（Edit 试听 + 独立标尺）**已收官**（Aud1–Aud3 全部交付）；命令词汇表（F-039）V1a / V1b-1 / V1b-2 / V2 / V3 **全部交付**；剪贴板（F-040）C1–C2 已交付（2026-11-11）；clip 与数据分离（F-041）已全部收口（见下一条）。
- **下一步候选**：**F-046 已收口**（M1–M3 + R2 改版：面板从数据池表格改成 clip 属性面板；详见 `spec/clip-data-panel.md`）。F-045 已实施（吸附档位与磁性边界，2026-11-17；详见 `spec/snap-granularity.md`）。F-047 已实施（时间轴缩放删掉工具栏 `-`/`+`，只留滚轮 + `-`/`=`；详见 `spec/timeline-zoom.md`）。**F-050 已交付**（macOS 键位 `Cmd` 化 + 捏合与中键替代 + 插件默认目录 + 文案，2026-11-25；详见 `spec/platform-keys.md`）。**F-056～F-060 已于 2026-12-07/08 全部交付**：audio clip 淡入淡出与边界 declick（`spec/audio-fade.md`）、状态栏时间码（`spec/timecode.md`）、每轨 MIDI 输出与 24 ppqn 时钟（`spec/midi-output.md`）、FLAC 导出（`spec/flac-export.md`）、容量预算扩容（`spec/capacity-budget.md`）。**F-041 已全部收口**：M1–M6（2026-11-11）、M8（`repeat` 标记 + 复制键位）、M9 / M10 / M11（窗口内嵌、`loop` 周期、`source_offset: i64`、T 纯窗口 + 写时增长、128 上限、v14 迁移、`tile N`）与 M10.1–M10.4（编辑范围 / 卷帘对齐 / 左扩展退役 / 边界统一）均于 2026-11-12/13 交付，2026-11-17 又补 D45（空片段不可无限拉长）；详见 `spec/clip-data-instances.md` §13 与 `implementation.md` F-041。原先列为硬阻塞的两项也已交付：**F-043 用户表导入**（2026-12-06，`spec/wavetable-import.md`）、**F-042 安全边界**（2026-12-07，`spec/project-trust.md`）。
- **门禁**：`cargo fmt` + `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace`，在本机沙箱外跑（沙箱内 cargo 会毒化 `target/debug/incremental`）。

## 未完成项

- [x] **命令族扩展（2026-11-11 交付）**：quantize / legato / glue / remove_overlap / transpose 全部有命令与 UI 入口（`Notes` 菜单 + `Q` / `L` / `R` / `Shift+G`，菜单顶部可调 quantize 强度与 legato/glue 空隙）；`glue` 是唯一会缩短音符表的 op（返回新索引重建选区）。
- [ ] **C5 一曲线多目标（暂不做，2026-11-11 用户拍板：暂时用不着）**：结论是**不需要**强制 map 节点——轴本来就是每条边自己的，放开多路后每路按目标各自推导即可。真正的阻塞在别处：`auto_routes` 每轨只 1 槽、`DedupKey::Auto` 是 per-track 的 CC/bend last-value 记忆（两条分支会互相污染）、model 的 `auto_endpoint` / `auto_target` / `remove_auto_cable` 都是单值语义。
- [x] **空闲重绘（2026-11-11 交付）**：`ui()` 末尾不再无条件 `request_repaint_after(50 ms)`；`repaint_tick(animating, interacting, auto_close)` 只在播放 / 录音 / 指针按下时 50 ms 重绘，smoke auto-close 模式下 250 ms 唤醒，其余完全事件驱动。纯 UI 性能项，不碰引擎。
- [x] **录音 PDC 自动对齐（2026-11-11 交付）**：自动值 = 输入缓冲 + 输出缓冲 + 目标音频轨内置效果器链 PDC，录音开始时冻结并随 take 落盘前移；手动 `Latency offset` 保留为微调。插件效果器延迟暂不计入（引擎图内 PDC 未回传控制线程）。
- [ ] **PDC 环按需分配（候选，未领号；2026-12-08 用户拍板走「控制侧算需求 + 发 resize」路线）**：现在 `RtGraph::install` / `build_update` 两处无条件 `vec![0.0; MAX_PDC_SAMPLES * 2]`——16 384 帧 × 2 × f32 = **128 KiB/节点**，128 节点常驻 16 MiB，而绝大多数工程 `pdc_active == false`，这些内存全是空的。**收益不是省 16 MiB**（现代桌面上不痛），而是环容量变成 per-node 之后，`MAX_PDC_SAMPLES` 才能往上抬（如 48 000 ≈ 1 秒）而只让真正需要的节点付费。关键约束（都已核过）：① `GraphCompiler.slot_latency` 已掌握各节点延迟并写进 plan，所以控制侧**自己就能算**需求，不必等 RT 反馈；② 把 `compute_pdc` 的遍历抽成纯函数（`pdc_table(&ExecPlan)`）供两侧共用，否则两侧算出不同需求会读到空环（静默失真）；③ 新增 `GraphUpdate::SetPdcRing { slot, history: Box<[f32]> }`，RT 只换 Box、旧 Box 走 trash 回控制线程——**不能走 `replace_node`**，那会新建 processor，卷积尾巴与 LFO 相位全丢；④ 环容量下界是 `block_size + delay`，`sum_into_delayed` 的 `frames = min(dst.len(), capacity)` 在容量不足时会把输出变成重复样本（不越界、不 panic，所以是隐形的），因此 `compute_pdc` 的 `max_delay` 要从全局常量改成 per-node 实际容量 − block_size；⑤ `SetPdcRing` 必须排在 `SetTopology` 之后（同批 FIFO 保证），plan 已要求更大延迟但新环未到的那个块会错位一次（拓扑变更本来就有爆音，可接受）；⑥ 控制侧记 `ring_capacity: [usize; MAX_NODES]`，只在增长时发。不做：缩容回收、跨节点共享 arena。规模约 250–350 行含测试，中等特性；做之前先补 spec 再领号（`AGENTS.md`「无 spec 的特性」）。
- [x] **容量预算（F-060，2026-12-08 立项并交付）**：曲线锚点 64 → 512（顺带把控制 clip 表从 70 KiB 压到 8 KiB）、小节 256 → 1024、pending offs 16 → 64 且修掉满表挂音、节点 64 → 128、接线 256 → 512、MIDI 扇出 4 → 8、MIDI 轨 16 → 32 与音频轨 8 → 16（连同 `u16` 烤音掩码改 `u32`）——见 `spec/capacity-budget.md` 与 `implementation.md` F-060。
- **S5 之后的硬阻塞**（Y 系列收官时记下的三条）：
  - **命令词汇表**（**F-039，2026-11-11 已立项**，见下方小节）——`midi.*` 全都作用于既有 clip，改音色参数也还没有稳定字符串名。MCP 能「改音符」但改不了「用什么音色」、也开不了新 clip。这一期 = `NodeParam` 稳定名 + `clip.add` + `graph.set_param`，spec 已写：`spec/command-vocabulary.md`（D1–D8）。
  - [x] **用户表导入**（**F-043，2026-11-11 立项，2026-12-06 M1–M3 交付**，见 `spec/wavetable-import.md`）：单周期 WAV → 成功加载时作为 bank 第 5 帧；不做 `.wt` / 命名库 / 缓存淘汰。字段落在 `VoiceSpec::Wavetable`（`WavetableParams` 保持 Copy），`Arc<WavetableBank>` 经 `with_bank` 注入、UI 用 `replace_node` 原位换节点，无新 `GraphUpdate`；`PROJECT_VERSION` 不 bump。风险在文件与 UI，不在 DSP。
  - [x] **安全边界**（**F-042，2026-11-11 立项，2026-12-07 M1–M3 交付**，见 `spec/project-trust.md`）：打开工程时审计外部媒体 / SF2 / 波表 / 插件路径，默认仅内部，GUI 弹确认框、`File ▸ Allow External Files…` 可重新授权；CLI / MCP 用 `--trust-project` 显式放行，客户端不能自行提权。
- [x] **macOS 平台修缮（F-050，2026-11-25 交付）**：`Ctrl` 命令键在 macOS 上换成 `Cmd`（含"按 `Cmd+字母` 会误弹音"的全局守卫）、触控板无中键与捏合失效、CLAP/VST3 默认目录只有 Windows、界面提示与 `docs` 口径——见下方小节与 `spec/platform-keys.md`。
- [x] **Modulator（F-052，2026-11-29 交付）**：Z0 Ring Mod 升级为 Ring/AM 合一的 `Modulator`（`depth` 连续覆盖两端），serde alias `ring_mod` 保旧工程；**不做**五合一综合 modulator 节点（ring/AM 与 FM/phase/vocoder 状态与参数集异构；FM/phase 若做须另立项）——见 `spec/modulator.md`。
- [x] **Modulator FM/PM（F-053，2026-11-29 交付）**：F-052 排除的 FM / PM 并入 Modulator（`mode` 三档：Ring/AM / FM / PM），物理实现 = 调制延迟线（`ModDelayLine` 复用），FM 用泄漏积分器（τ 250 ms，勘误：取代 DC blocker + 纯积分）；`depth` 跨模式复用为延迟摆幅；mode 0 与 F-052 逐样本一致（零回归）——见 `spec/modulator-fm-pm.md`。
- [x] **Patch 内联选项按钮（F-054，2026-11-29 交付）**：patch 视图 inline 行的 enum 槽渲染为横向按钮排（mode 三按钮）、bool 槽渲染为 Off/On 按钮，`stereo_link` / `sidechain` 补 inline flag 上节点；点击走既有 `SetInlineParam` 路径（undo 与 Inspector 自动一致）——见 `spec/inline-option-buttons.md`。
- [x] **egui 0.38 升级（V1–V4 已交付 2026-12-10；V2–V4 = F-062 已交付）**：0.37 → 0.38 的 API 破坏面在本仓库约等于零（`ColorImage` / `compact_menu_style` 全仓未用；`CollapsingHeader` 改收 atoms，`&str`/`String` 由 `IntoAtoms` 覆盖；feature 名一个没变；MSRV 仍是 1.95），工作量集中在**视觉回归**——`Grid` 默认带 `cell_margin` 内边距与斑马纹（16 处）、单行 `TextEdit` 默认垂直居中。真正值钱的是 `egui::EmbeddedView`：它把「原生视图占位 → 裁剪后的可见矩形 → 不可见即隐藏」变成 egui 的契约，正对 `plugin_window.rs` 那套手写 Win32 容器，也是 `spec/plugin-gui.md` D3（NSView / X11 后补）最便宜的路径。建议 V1 框架升级单独一步、V2 EmbeddedView 接入再单独立项。详见下方小节与 `spec/embedded-view.md`（F-062）。
- [x] **Patch 预设（F-055，2026-12-04 已立项，M1–M4 2026-12-06 交付）**：统一图片段格式（`.glzpatch`）：单节点预设原位应用（保留 `node_id` / 连线 / 自动化），多节点链复用 F-040 集群安装；`presets/patch/` 预设库菜单 + 命名保存弹窗 + 管理模态（重命名 / 删除 / 应用 / 覆盖确认）；选中音频线时按边界端口把片段插入线中；不做引擎嵌套组节点——见 `spec/preset.md`（D1–D16）。
- [x] **键盘输入节点路由（F-064，2026-12-11 立项，M1–M4 当日交付）**：source / route 正交（`follow` 跟随选中 + 显式连线 = pin + 正交 `muted`），隐式路由不写文档只画虚线 ghost，录音接管优先；`Device` 与 `Computer` 同权，hub `PortRoute` 的 held 表在 retarget / 关端口 / `close_all` 时向旧目标补 Off（顺带修掉「拔线未送 Off」）。详见下方小节与 `spec/keyboard-input.md`。
- [x] **预览版 3 收口（F-061–F-065，2026-12-13）**：clip 窗口软上限（`spec/clip-window-cap.md`）、插件编辑器接入 `EmbeddedView`（`spec/embedded-view.md`）、任意轨道 / 通道删除（`spec/track-channel-removal.md`）、键盘输入节点路由（`spec/keyboard-input.md`）、patch 里逐轨 / 逐通道删除（`spec/patch-track-channel-removal.md`）五项均已在 2026-12-09–12-11 交付；发版说明见 `docs/release-notes/v0.1.0-preview.3.md`。

## Patch 预设（F-055，2026-12-04 立项）

用户诉求：**乐器和效果都能存成预设，多节点链也作为一个整体**。

Spec：`spec/preset.md`（D1–D16）。

- **起因**：现有预设只有插件乐器的 `.glzpreset`（raw state），内置合成器 / 内置效果 / 效果链都没有；参数只能靠复制节点搬运。
- **范围**：`PatchPreset` RON 格式（节点 + 内部连线 + 相对布局 + 边界端口）+ 单节点原位应用 + 多节点实例化（复用 F-040 `insert_node_cluster`）+ `presets/patch/` 预设库。
- **不做**：引擎里的嵌套组节点、内嵌素材、参数 macro、工厂预设。
- **门禁**：M1 模型往返 + L0 原位（id / 连线 / 自动化不变）+ L1 容量整体拒绝；M2 预设库菜单；全量 fmt + clippy `-D warnings` + test（沙箱外）。
- **状态**：**M1 / M2 / M3 / M4 已实施**（2026-12-06）。M1：模型 `.glzpatch` 归一化 / 校验 / 往返测试 + 右键菜单文件对话框加载 + L0 原位应用 + L1 实例化，一次 undo。M2：保存改为命名弹窗写入 `presets/patch/`，右键菜单 `Presets ▸` 扫描目录并按 `[N nodes]` 展示、点击复用同一应用路径。M3：选中一根音频线且片段同时带 `ports.audio_in` / `audio_out` 时，安装片段后把原线拆成“上游 → 入口”“出口 → 下游”两段，安装与接线合并为一次 undo；端口缺失回落到 L1。M4：`Manage Presets…` 管理模态（重命名 / 删除 / 应用，非法文件禁用应用），保存同名文件改为覆盖确认。

## 吸附档位与磁性边界（F-045，2026-11-17 立项）

用户诉求：**时间轴默认按拍对齐，偶尔要精确裁到音符末尾（含非网格位置）**。

Spec：`spec/snap-granularity.md`（D1–D16）。

- **起因**：现有 snap 只有「小节 / Ctrl→tick」两档；`timeline.rs:4474` 的 `snap_bar` 完全忽略 `snap.grid()`，换入口 grid 不生效。off 与 tick 数值等价，菜单不需要两者。
- **范围**：档位 + `MeterMap::snap_grid` + 边缘磁性吸附（note-on/off、curve anchor）+ 1 拍最短窗口 + 删除 F-041 D32 非空规则 + G/T/Shift+T 模态跟档位。
- **门禁**：M1 单提交，Bar 档落点与改造前逐 tick 一致；M2/M3 按 spec §6 验收 13 条；全量 fmt + clippy `-D warnings` + test（沙箱外）。
- **状态**：**已实施**（M1–M3 落地；`SnapGrid` + `MeterMap::snap_beat` + 磁性吸附 + 1 拍下限 + D32 删除 + 模态跟档位）。实施偏差见 spec §3/§10。

## 数据池面板与 clip 右键菜单（F-046，2026-11-17 立项）

用户诉求：**数据加名称便于管理，列表放时间轴内部上下分栏（同 Edit 的 Event List），Inspector 摘掉 clip 区，clip 改右键菜单**（含 unlink data / delete / mute-unmute / 多选编组，未来 lock-unlock）。

Spec：`spec/clip-data-panel.md`（D1–D16；R2 改版见 §2R）。

- **起因**：数据只有池索引 `#id`，且 `compact_clip_data` 保存时会重排它，无法指认"那段鼓点"；Inspector 把 clip 数据挂在节点参数下，两个选择域串在一起；右键当前是**直接删除**（`timeline.rs:4037`），与菜单互斥；删除键三处三种行为。
- **范围**：`MidiData` / `CurveData` 加 `name`（additive，不动 `PROJECT_VERSION`）+ 时间轴底部上下分栏（默认收起，与 Edit 的 Event List 同构）+ 行内重命名 / 引用跳转 / `Purge Unused` + Inspector 摘区 + clip 右键菜单（Mute、Group、Link/Unlink、Show in Data、Delete）+ `Delete`/`Backspace` 统一。
- **不做**：数据拖放、目录标签、音频媒体池、跨类型共享、`.001` 自动后缀、Lock 实现（只留菜单位置）。
- **门禁**：M1 命名 + 分栏 + 只读列表；M2 编辑类条目；M3 菜单 + 摘区 + 键位。验收 16 条见 spec §6；全量 fmt + clippy `-D warnings` + test（沙箱外）。
- **状态**：**已实施**（M1–M3：`name` additive 字段、时间轴底部 `Data` 分栏、重命名 / 引用跳转 / `Purge Unused` / 搜索、Inspector 摘区、clip 右键菜单、`Delete`/`Backspace` 统一）。实施偏差见 spec §9。
- **R2 改版（2026-11-18，已实施）**：用户判定池表格是错的方向——编排时被编辑的是 clip，data 只是它的一个属性。面板改为 Blender Properties 式：显示 **active clip**（最后点选）的属性，其中 `Data` 行 = 同类数据选择器（`▾`）+ 可编辑数据名（改名影响所有共享者）+ 引用数（点击 = 解除共享、建立私有副本）。池表格、过滤、搜索、引用跳转退役；菜单 `Show in Data` → `Properties`。决策见 spec §2R（R1–R11）。
- **R3 修订（2026-11-19，已实施）**：默认展开（原 D4 的"默认收起"作废）；面板统一正文字号（行高 22、最小高 44）；`▾` 无字形 → 手绘 chevron；clip / data 创建时自动命名（`clip_1` / `midi_1` / `curve_1`），复制按 `_N` 后缀 +1、无后缀补 `_1`（**推翻**上面"不做 `.001` 自动后缀"一条）。决策见 spec §2S（R12–R15）。

## clip 与数据分离（F-041，2026-11-11 立项）

用户一句话需求：**Blender 那样，多个 clip 共享同一段 MIDI / curve 数据；改一处全部变，位置各自独立。**

Spec：`spec/clip-data-instances.md`（D1–D17）。

### 现状评估（已核对代码）

| 项 | 现状（位置） | 差距 | 体量 | 风险 |
| :--- | :--- | :--- | :--- | :--- |
| **MidiClip 内容** | `sequence: Sequence { notes, ctrls }` 内嵌值语义（`model/lib.rs:1846`，`Sequence` `:1698`） | 无任何共享载体 | **大**（结构 + 池 + 迁移） | 约 135 处 `.sequence` / `notes_mut()` / `.curve` 访问跨 24 文件 |
| **ControlClip 内容** | `curve: Vec<AutoPoint>` + `interp` 内嵌（`model/lib.rs:2107`） | 同上 | 中 | 与 MIDI 必须同构，否则两套语义 |
| **AudioClip** | `path` + 秒级 `source_offset` / `source_len`（`model/lib.rs:2007`） | 已经是「共享文件 + 独立窗口」 | 无 | 不改 |
| **`loop_ticks`** | 同时承担①卷帘编辑范围②播放重复周期③头裁裁剪基准（`MidiClip::retain_from` 真删音符，`timeline.rs:816`） | 三职责必须拆开，否则共享 clip 一裁就毁掉所有引用者 | 大 | 卷帘 / 引擎 / timeline 三处联动 |
| **tile** | 单 clip 内部按 `loop_ticks` 重复（`tile_targets` `timeline.rs:1261`） | 与共享正交，不替代 | 小 | 易被误认为要重做平铺 |
| **undo** | `Arc<Project>` 快照 + `Arc::make_mut` COW | 池是 `Project` 普通字段，快照天然隔离 | 无 | 用 `Arc<Sequence>` 才会破坏（已否决） |
| **引擎** | `RtMidiClip` / `RtControlClip` 各持 `Vec` 副本；`schedule_track_clips` `sequencer.rs:1026` 按 `loop_ticks` 取模 | 改相位公式 | 中 | note-off 截断、跨周期实例 |
| **寻址** | 无 `ClipId`，一律 `(lane, track, index)` | 池索引 + 引用扫描已够，无需引入 ClipId | 小 | compact 后需重映射 |
| **剪贴板** | `ClipSnapshot` 存整份 clip 值快照（`clipboard.rs`） | clip 只含 data 索引后，跨工程粘贴会指空 | 小 | 快照必须携带 data 内容 |

### 决策（2026-11-11 已拍板）

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| F041-D1 | 共享载体 | **数据池 + 索引**（`Project.midi_data` / `curve_data`，clip 存 `data: u32`）。否决 `Arc<Sequence>`（`make_mut` 会断开共享）与 master clip 引用 |
| F041-D2 | `loop_ticks` | **退休** → `data.length_ticks` + `clip.source_offset` + `clip.span_ticks` |
| F041-D3 | 窗口超出数据 | 允许；默认**不循环**（超出为空白），`Shift+T` / `Alt+T` 显式打开 `repeat` 后才按 `length_ticks` 重复（2026-11-12 修订） |
| F041-D4 | 编辑传播 | 影响所有引用者；显式 Unlink 才独立 |
| F041-D5 | trim / split | **非破坏窗口**；split 两半共享 data；取消「平铺 clip 不可切」 |
| F041-D6 | 卷帘编辑对象 | 编辑 data，范围 = `length_ticks`；窗口画标线、窗口外降透明度 |
| F041-D7 | ControlClip | 同构；`interp` 随数据走 |
| F041-D8 | 音频 | 不动（已是同构形状）；不引入媒体池 |
| F041-D9 | 复制 | `Shift+D` 复制并**独立 data**；`Alt+D` 复制并**共享 data**；`Ctrl+C/V` 复制 data（2026-11-12 修订） |
| F041-D10 | 撤销 | 算法不动；直接改池元素 |
| F041-D13 | 文件版本 | 11 → 12 → 13；v12→v13 把 `span > length` 的旧窗口标 `repeat = true`，保持旧平铺行为（2026-11-12 修订） |
| F041-D14 | 池回收 | 允许孤儿；保存时临时副本 compact；4096 上限触发一次回收 |
| F041-D15 | UI | header `shared:N` 徽章 + Inspector clip 区块（Link/Unlink）+ Edit 头；**不做独立面板** |

### 里程碑与依赖

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **M0** 文档（2026-11-11 完成） | 本 spec + 注册表 + 本小节 | — | 小 |
| **M1** model（2026-11-11 交付） | 数据池 + clip 结构 + helper + `validate` + `approx_bytes` + `PROJECT_VERSION 11→12` 迁移 | M0 | 大 |
| **M2** engine（2026-11-11 交付） | `RtMidiClip` / `RtControlClip` 字段 + 相位调度 + 长音符 / 头截断单测 | M1 | 中 |
| **M3** 接入（2026-11-11 交付） | `command` helper + `headless::midi_clip_table` + 剪贴板成对快照（`MidiClip, MidiData` / `ControlClip, CurveData`） | M2 | 中 |
| **M4** 卷帘（2026-11-11 交付编辑对象） | 编辑范围 `length_ticks`（窗口标线 / 窗降透明度留待后续打磨） | M3 | 中偏大 |
| **M5** timeline（2026-11-11 交付） | `Placement` / trim / split / T / tile / 三种复制 / `×N` / seam | M3 | 中 |
| **M6** UI 入口（2026-11-11 交付） | header 徽章 + Inspector clip 区块 + Edit 头 + `Shift+D` / `Alt+D` + `clip.link_data` / `clip.unlink_data` + 文档 | M4、M5 | 中 |
| **M7** 数据面板（可选） | 池浏览 / 命名 / 批量替换引用 | M6 | 大 |
| **M8** 修订（2026-11-12 交付） | `repeat` 标记 + v12→v13 迁移 + 引擎/预览非循环尾部静默 + 复制键位交换（Shift+D 独立 / Alt+D 共享） | M6 | 中 |
| **M9** 收敛补口（2026-11-12 交付） | `sync_clip_data` + 调用点；保存 temp compact；批量复制 / 拉伸 / Unlink 按 data 分组；`Link Data` 显式合并；同轨 `Shift` 区间选择；无文件迁移 | M8 | 中 |
| **M10** 窗口内嵌 + T 纯窗口（2026-11-12 交付） | clip 内嵌 `source_offset: i64` / `loop_ticks: Option<u32>`（不拆 window 池）；单轨上限 32 → 128 + `Box` 载荷；T / 拖边纯窗口 + 写时增长；一次 v13→v14 迁移；零回归门禁。**M10.1（同日交付）**：卷帘编辑 `max(content, window)`；`window_follow` 默认开启（T / trim 关闭），窗口随最后 note-off 取整小节；`clip.fit_window` 恢复自动窗口；缩小 / 移动后的窗口必须与至少一个音符相交（空数据豁免）。**M10.2（同日交付）**：卷帘绘制 / 命中按数据坐标减 `source_offset`、播放头加回；指针音高按行 `floor`；头空白写入用负 tick 并整份右移（绝对位置不变）。**M10.3（同日交付）**：T 左扩退役（只右扩，`S` 资格键移除；左扩 = 音符右移 + clip 左移，左缘 trim 保留）；手动裁剪后编辑范围限于窗口，右扩后才能写右侧。**M10.4（同日交付）**：边界统一为拖动 + 分左右 fit（`clip.fit_window edge=left/right/both`，以窗口内首 note-on / 末 note-off 小节取整；fit 不改变跟随状态）。**M10.5（同日交付）**：clip 内容范围线 + 裁剪齿（fit 后无齿、手动裁到内容出现齿）。**M10.6（同日交付）**：T / 右缘上限 = 内容末小节；取消写入自动扩窗；卷帘编辑范围恢复 `max(content, window)`。**M10.7（2026-11-16 交付）**：左裁剪双向可恢复——左缘拖动与 `T` 的 start 边（`S` 翻转）向左恢复到数据起点（`retain_from` 接受负 delta，model 层钳制；M10.3 的左扩不回归）。**M10.8（同日交付）**：`midi.*` 写入后 `span_ticks` 右缘自动跟随（最后 note-off 向上取整小节，只增不减，修订 M10.6 的不扩窗）。**M10.9（同日交付）**：卷帘编辑范围放宽到可见区域——右缘之外空白处点击 / 拖动直接写入，窗口按 M10.8 跟随（修订 M10.3 的「先 T 右扩才能写」）；裁剪齿升级为全高锯齿带；timeline `Stretch` 按钮改名 `Trim`、卷帘 `Stretch` 改名 `Tweak`（快捷键不变）。**M10.10（同日交付）**：窗口边界钳制与内容双向跟随——左缘拖动钳在数据起点（`retain_from` 返回 applied，start/span 按 applied 推导，拖过数据起点不再整体左滑 + 右缘膨胀，audio 钳在素材头）；右缘拖动 / T 扩展钳在最后内容小节末端（`content_span_cap`，遗留超限窗口扩展 no-op、缩短自由）；`grow_midi_data_to_notes` 双向 reconcile（音符缩短 / 删除后 span 与 `data.length` 同步收缩，修订 M10.8 的只增不减）。**M10.11（同日交付）**：拖动期间冻结时间轴比例——D41 每帧扩窗 + 卷帘 fit 基准跟随窗口构成正反馈（指针映射每帧外推 → 音符指数增长，误画 100+ 小节的根因）；音符拖动抓住时冻结有效 `ticks_to_x`（`RollState::drag_scale`，draw 经 `AwaitCreate.scale`），松手时折算进 `zoom_x`（无 refit 跳变）；冻结期间 Ctrl+滚轮缩放禁用 | M9 | 中 |
| **M11** tile N 操作（2026-11-12 交付） | `Shift+T` 一次性生成 N 份紧密相邻 clip（窗口字段各自一份、共享 data），不记录份数、不识别已有序列；无 `TileSpec` / explode；`K` 即普通 split；`clip.tile` | M10 | 中 |

顺序：**M1 → M2 → M3 → M4 / M5（可并行）→ M6 → M7**；review 续作 **M9 → M10 → M11**，M9 可单独先交付，M10 与 M11 之间不插其它文件格式变更。

### 验收门禁

- 每个里程碑单独 commit；`cargo fmt` + `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace` 全绿（`sf2_rt_audit` 并行 flaky 单跑确认）。
- **M1 零回归**：v11 fixture 打开后播放与 `--render` 导出与 pre-F-041 二进制逐字节一致。
- M2 相位单测覆盖 `source_offset` 非零、跨 3 周期、窗口起点落在音符中间、curve 相位。
- M6 的命令计数断言从 23 更新到 25。
- M8：v12 工程打开后平铺 clip 仍按原样重复（迁移设 `repeat`）；T 尾部扩展后卷帘新区域可直接写、`T+S` 头部扩展前补空白且音符保持原位（共享 data 自动 COW）；`Shift+D` / `Alt+D` 分别产出 `DuplicateClipsWithNewData` / `DuplicateClipsBatch`。

### 明确不做（本系列）

- 独立数据面板（M7 可选）、跨类型共享、数据命名、数据级自动化。
- 音频媒体池 / 共享裁剪窗口（`path` 共享已足够）。
- Blender 式 fake user / 持久化多用户计数。
- 播放中实时切换 data（链接后重建 clip 表即可）。

### 2026-11-12 review 续作（M9–M11）

用户提出目标形态：保存 `events data1 / data2 / audio url`，clip 引用 data 并记录窗口，tile 引用 clip 并记录重复次数。随后补充两点：① tile 上切刀只允许在周期间切，切开后成为两个 tile，单周期段自动退化成普通 clip；② 更倾向**放弃 tile 类型**，改为 `tile N` 操作（紧密复制 N 份、数据关联、不合成整体）。

结论：方向成立，并最终收敛为**两层结构**：只保留 `data` 池，`source_offset` / `span` / `loop` 直接内嵌在 clip 上，clip 间只共享 data。tile 进一步收敛为**操作**而不是类型：`tile N` 把当前 clip 紧密复制 N 份（窗口字段各自一份、共享 data），因此不需要 `window` 池、`TileSpec` / `explode`，`K` 切刀与单周期退化自动成立。

- **M9** 先修真实 bug（跨轨共享不同步、孤儿写盘、组复制拆共享），不动文件格式；
- **M10** 一次性完成窗口字段内嵌（`source_offset: i64`、`repeat → loop_ticks`，不拆 window 池）、T 纯窗口 + 写时增长，并做**唯一一次** v13→v14 迁移（旧平铺整数倍展开成 N 个 clip）；
- **M11** 才做 `tile N` 操作（生成 / 增减序列、槽位上限、`clip.tile`）；`K` 是普通 split，不需要特判。

音频继续不动：`path` 天然共享，秒级窗口已符合「数据 / 窗口 / 放置」形状，不纳入本续作。

## 剪贴板与复制粘贴（F-040，2026-11-11 立项）

用户一句话需求：**Ctrl+C / Ctrl+V 在各 tab 生效；Timeline / Edit 粘贴到播放头，Patch 粘贴到光标；Patch 补 Shift+D 复制移动。**

Spec：`spec/clipboard.md`（D1–D9 + 剪贴板结构 + 粘贴语义）。

### 现状评估（已核对代码）

| 项 | 现状（位置） | 差距 |
| :--- | :--- | :--- |
| 全局快捷键 | `keyboard.rs` Ctrl 白名单仅 S / N / O / Z / Y / L，C/V 落入 `_ => continue` 且不消费 | 无剪贴板 |
| App 状态 | `GlitcherZApp` 无剪贴板字段；`timeline_state.selection` / `roll_state.selection` / `patch_state.selection` 都是索引 | 需值快照 |
| Timeline | `Shift+D` → 鼠标相对 grab 落点（`grab_targets`）；无粘贴 | 需播放头锚点 |
| Edit | `Shift+D` → 复制后进 Move modal；工具栏 Duplicate 原位复制；无粘贴 | 需播放头锚点 |
| Patch | 只有 Delete；`PatchAction` 无 Copy / Paste / Duplicate；无 `Shift+D` | 需整套复制粘贴 |
| 命令层 | 无 clip duplicate / node duplicate 命令 | 走编辑守卫，不新增命令 |

### 里程碑

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **C1**（2026-11-11 交付） | `Clipboard` 枚举 + `GlitcherZApp.clipboard` + Timeline / Edit Ctrl+C/V + 播放头锚点 + undo + 跨工程清空 | — | 中 |
| **C2**（2026-11-11 交付） | Patch Ctrl+C/V + `NodeDoc::set_node_id` + 内部连线复制 + `Shift+D` 复制到指针 + 引擎拒绝的节点单独跳过 | C1 | 中 |

顺序：**C1 → C2**，每个里程碑单独提交。验收表见 spec §7。

### 明确不做（本系列）

- Ctrl+X（cut）、系统剪贴板互操作（文本 / 图片 / 文件）、跨视图类型转换。

## 命令词汇表（F-039，2026-11-11 立项）

用户一句话需求：**MCP 能改音符，也要能换音色、开新 clip**。

Spec：`spec/command-vocabulary.md`（D1–D8：`NodeParam` 稳定 key、`node_id` 寻址、插件参数 V1 不做、`clip.add` 仅 MIDI、不新增 MCP 工具）。

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **V1a** 参数词汇表（2026-11-11 交付） | `NodeParam` 稳定 key + `graph.set_param` / `graph.query`（synth / mixer / feedback） | — | 中 |
| **V1b-1** 声源参数 + `set_voice`（2026-11-11 交付） | Modal / Pluck / Organ / Wavetable / Sf2 / Sample 参数 + `graph.set_voice`（无文件音色） | V1a | 中 |
| **V1b-2** 效果器槽（2026-11-11 交付） | `effect_slot` 读写：`EffectParams::slot_count` / `slot_value` / `set_slot_value` 下沉 model，UI 薄委托，`graph.set_param` 按描述符 clamp | V1a | 中 |
| **V2** `clip.add`（2026-11-11 交付） | `clip.add`（MIDI）：按拍号段默认时长，`span = loop` | — | 小 |
| **V3** 端到端（2026-11-11 交付） | MCP `commands_run` 测试（graph.query → graph.set_param → clip.add → note_add → transpose → render 非静音）、`docs/manual.md` 同步 | V1a、V2 | 小 |

顺序：**V1a → V2 → V3 → V1b-1 → V1b-2 全部交付**；每个里程碑单独提交。

## 吸附统一与拍号变化（Met 系列 → F-033 / F-018，2026-11-10 立项）

用户一句话需求：**编辑时按住 Ctrl 临时禁用吸附**；**timeline 可加 meter 标记中途换拍号**；**拍号范围扩到每小节 1–12 拍、每拍 1/2–1/16**。

Spec：`spec/snap.md`（S1–S8）、`spec/meter-map.md`（D1–D10，扩展 `tempo-meter.md` D5）。

### 现状评估（已核对代码，不是猜测）

| 项 | 现状（位置） | 差距 | 体量 | 风险 |
| :--- | :--- | :--- | :--- | :--- |
| **Met-1** 临时禁用吸附 | 吸附是**五套并行实现**：卷帘 `snap_ticks`（`piano_roll.rs:3258`，用 `RollState.grid`）、时间轴 `snap_bar`（`timeline.rs:4036`，整小节）、标尺同名闭包（`:1854`）、模态内联 round（`:1072/1131/1213`）、曲线固定 `SNAP_TICKS`（`curve.rs:18`，1/32）。全部不接收修饰键 | 无关闭入口；粒度也不统一 | 中（新 `snap.rs` + ~30 个调用点参数化，~350 行） | `Ctrl` 已被占用：卷帘 `Ctrl+拖 = 复制`（`piano_roll.rs:2653`）直接冲突；时间轴 ruler `Ctrl+拖 = loop`（区域隔离）、lane `Ctrl+拖 = 追加选择`（可叠加） |
| **Met-2** meter 标记 | 拍号是 `ProjectMetadata.time_signature` **单值**（`model/lib.rs:6375`）；`ticks_per_bar()` 一步乘法（`lib.rs:1538`）；引擎 `Sequencer.bar_ticks` 单值 + `SetTimeSignature`（`sequencer.rs:631`）；SMF 只写一条 `FF 58` | 无变化点数据结构；小节换算不可分段 | **大**（model 求值层 + timeline/ruler/状态栏/seek/录音/导出分段 + 引擎段表 + SMF 多段，~900 行） | 像素映射：现在 `px_per_tick = px_per_bar / bar_ticks`（`timeline.rs:1498-1502`），按段改映射会波及整条 timeline |
| **Met-3** 拍号范围 | 模型已支持 `numerator 1..=16`、`denominator {1,2,4,8,16,32}`（`lib.rs:1520-1532`）；UI 只有 6 个预设（`METER_PRESETS`，`ui/lib.rs:227`、`transport.rs:429-445`） | UI 输入太窄，13/8 进不来 | 小（控件替换，~80 行） | 不能收窄模型范围，否则 SMF 导入的 16/32 分母会被 `validate` 拒 |

### 决策（2026-11-10 已拍板）

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| Met-D1 | 禁用吸附用什么键 | **`Ctrl` / `Cmd`**。`Alt` 排除：Windows 松开 Alt 触发 `SC_KEYMENU` 吞鼠标事件、按住时 egui `PointerGone`（D29 已实证）；且 `Alt+拖` 在 timeline 已绑定拆组（`timeline.rs:3364`） |
| Met-D2 | 卷帘 `Ctrl+拖动复制` 怎么办 | **删除**。复制只保留 `Shift+D` 模态与工具栏 `Duplicate ⇧D` 按钮（roll + timeline 各一个） |
| Met-D3 | meter marker 能否落在半小节 | **不能**，必须吸附到当前段小节线；文件里的非法位置在 `MeterMap::new` 向下吸附（宽容读取，不拒绝） |
| Met-D4 | 拍号变段后的像素映射 | `px_per_tick` **全局线性**，锚定第 0 段小节宽度（`px_per_bar / base_bar_ticks`）；只有网格/标号/吸附按段变化 |
| Met-D5 | 复合拍分组（12/8 = 3+3+3+3） | **不做**，12/8 按 12 个八分拍计数、重音只在第 1 拍 |
| Met-D6 | 拍号范围 | 模型不动（1..=16 / {1,2,4,8,16,32}）；UI 给分子 1–12、分母 {1/2, 1/4, 1/8, 1/16}；超范围值只读显示并提示 |
| Met-D7 | 文件版本 | `PROJECT_VERSION` 10 → 11；`meter_markers` 是 `serde(default)` 加法字段，**无迁移函数**，空表时行为逐字节不变 |

### 里程碑与依赖

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **M0** 文档 | `spec/snap.md` + `spec/meter-map.md` + `tempo-meter.md` D5 改口 + `timeline.md` D32 + 本小节 | — | 小（已完成） |
| **M1** 拍号输入（2026-11-10 交付） | 走带控件改为「分子 1–12 + 分母四选一」；超范围只读；`METER_PRESETS` 退休；`meter_ui::meter_editor` 复用给 M5a；拖动经 `set_meter(before)` 合并为一步 undo | M0 | 小 |
| **M2a** 吸附收口 | 新 `snap.rs`；五套实现改吃 `Snap`；**恒 on，零行为变化**；on/off 纯函数单测 | M0 | 中 |
| **M2b** Ctrl 接线（2026-11-10 交付） | 视图入口派生 `Snap::OFF`；状态栏 `Snap off`；删除卷帘 `Ctrl+拖动复制`；两个工具栏加 `Duplicate ⇧D`；快捷键文档同步；G / T / Tile 模态保持 bar 步进（spec S7） | M2a | 中 |
| **M3** MeterMap（2026-11-11 交付） | `MeterMarker` + 上限 + `validate` + `model/src/meter.rs` 全部查询 + 分段数学单测；版本 11 | M0 | 中 |
| **M4** timeline 分段（2026-11-11 交付） | `TimelineParams` 借 `&MeterMap`；ruler / lane 网格 / 吸附 / knife / trim / 状态栏 / seek / 录音 / 导出；ruler 画 meter 胶囊（只读） | M3、M2b | 大 |
| **M5a** marker 编辑（2026-11-11 交付） | ruler 胶囊拖动 / 双击改值 / 右键删除 / Shift+右键新建；`TimelineAction` 五个变体；复用 M1 控件（内联编辑器） | M4、M1 | 中 |
| **M5b** 引擎 + SMF（2026-11-11 交付） | `MeterSeg` / `SetMeterMarkers`；`Sequencer` 段表与 metronome 跨段重锚；SMF 多段 `FF 58` 导入导出 | M3 | 大 |

实施顺序：**M1 → M2a → M2b → M3 → M4 → M5a → M5b**。M1 是 M5a 的前置控件；M2b 先落地，M4 的吸附逻辑只需改一次。

### 验收门禁

- 每个里程碑单独 commit（`feat(ui):` / `feat(model):` / `feat(engine):`），文档（M0）先合。
- `cargo fmt` + `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace` 全绿；**在本机沙箱外跑**（沙箱内 cargo 会毒化 `target/debug/incremental`）。
- M2 零回归证据：不按 Ctrl 时所有落点逐 tick 一致；M3 空表时 `MeterMap` 单段，旧工程导出/渲染逐字节一致。
- M4/M5 回归：`working_files/regression-project.glz` 在无 marker 下 `--render` 与 pre-Met 二进制逐字节一致；有 marker 的用例另建 fixture。

### 明确不做（本系列）

- 复合拍分组、拍号自动化（`Timeline In` 不加 `Meter` 端口）、半小节换拍号。
- 持久化「吸附开关」/ `GridValue::Off`、时间轴可配置吸附粒度。
- 把复制迁到 `Alt+拖动`（Met-D1 已排除 Alt）。
- 按段改变 `px_per_tick`、按新拍号重排/量化既有内容。

## Edit 视图试听与独立时间轴（Aud 系列 → F-010，2026-11-10 立项）

用户一句话需求：**Edit 界面加独立于 timeline 的 clip 时间线与播放头，用于试听当前 clip 范围；Edit 播放中切 tab 自动停止。**

Spec：`spec/edit-audition.md`（D1–D10）。

### 现状评估（已核对代码）

| 项 | 现状（位置） | 差距 | 体量 | 风险 |
| :--- | :--- | :--- | :--- | :--- |
| **Aud-1** Edit 时间轴 | 卷帘无 ruler；小节线只画 `loop_ticks`（`piano_roll.rs:2083-2110`）；`ViewWindow` 用 `start + loop`（`:1342-1375`） | 无 ruler、看不到平铺 span | 中（ruler 绘制 + `clip_span` 参数 + seek intent，~200 行） | 与主区共用时间轴，滚动范围扩到 span 后平铺区在主区是空白，需靠 ruler 表达 |
| **Aud-2** 播放头 | 只在 `playing` 时画；按 `loop` 取模且**未减 `origin_tick`**（`piano_roll.rs:2221-2231 / 2263-2273`） | 停止时不显示；起点非整周期会偏 | 小（相位 + 静态显示，~40 行） | velocity / overlay 两条泳道各有一份，必须同时修 |
| **Aud-3** clip 范围试听 | 引擎无 audition 概念；只有 song loop（`loop_range` 序列化）；Edit 按 Play 播整曲 | 无区间试听 | 中（`SetAuditionRange` + `advance` 三分支 + 4 测试，~150 行） | `advance` 的窗口切分已有 loop/arrangement 两支，加第三支必须保证 pending offs 与循环回卷零回归 |
| **Aud-4** 切 tab 停止 | tab 点击（`transport.rs:565-575`）与快捷键（`keyboard.rs:529-563`）各自直接写 `self.view`，无停止副作用 | 无统一入口 | 小（`set_view` 收口 + 策略纯函数，~60 行） | 只有 Edit 发起的试听才该停；Timeline 播放中切 Edit 不能误停 |

### 决策（2026-11-10 已拍板）

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| Aud-D1 | 试听范围 | **整个 clip = `[start, start+span)`**；ruler 覆盖 span，主区仍只显示一个 loop 周期 |
| Aud-D2 | 播完怎么办 | **单次播放**：到 span 末尾自动停并回到 clip 起点；引擎精确处理，不靠 UI 轮询 |
| Aud-D3 | 怎么触发 | **复用全局 Play / Space**；不新增 Edit 专属按钮 |
| Aud-D4 | 用 song loop 实现？ | **不用**。新增独立 `SetAuditionRange`，不写文档、不弄脏工程、不与走带 loop 灯混淆 |
| Aud-D5 | 切 tab 用 Stop 还是 Pause | **Pause**（保留位置）+ 清范围；不清文档、不动 song loop |
| Aud-D6 | 视图切换入口 | 收口为 `set_view()`，tab 点击与快捷键共用 |
| Aud-D7 | 文件格式 | **不动**；audition 是会话态，不进 undo、不进版本 |

### 里程碑与依赖

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **Aud1** 引擎（2026-11-10 交付） | `SetAuditionRange` + `Sequencer` 字段 + `advance` 三分支 + 4 条单测 | 无 | 中 |
| **Aud2** 试听路由（2026-11-10 交付） | `audition` 会话态、`toggle_transport`（Play 按钮 + Space 共用）、自然结束清理、`set_view` + 切 tab 停止、策略纯函数单测；`docs/manual.md` / `docs/shortcuts.md` 同步 | Aud1 | 中 |
| **Aud3** ruler + 播放头（2026-11-11 交付） | `clip_span` 参数、`ViewWindow` 扩到 span、ruler 绘制/seek、播放头相位与静态显示、roll fixture 测试、文档同步 | Aud2 | 中 |

顺序：**Aud1 → Aud2 → Aud3**。Aud3 会改 `piano_roll.rs`，需与 Met 系列的 M2b（同一文件）错开，避免两个系列在同一区域反复改。

### 验收门禁

- 每里程碑单独 commit；`cargo fmt` + `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace` 全绿（`sf2_rt_audit` 的并行 flaky 单跑确认）。
- 零回归：audition 未激活时 `advance` 行为与今天逐字节一致；Timeline 下 Play 不走新分支。
- 切 tab 停止必须是**纯策略**可测（旧视图、新视图、audition 是否激活 → 是否 Pause），不依赖 egui 帧。

### 明确不做（本系列）

- 试听循环、Edit 独立播放按钮、audio clip 的 Edit 波形/试听、平铺区在主卷帘展开、audition 序列化、试听淡入淡出。

## 平台键位与提示修缮（F-050，2026-11-25 立项）

用户诉求：**macOS 上把所有命令类 `Ctrl` 键位换成 `Cmd`**，并把同一批平台问题（键盘之外、提示文案）一起落成计划。

Spec：`spec/platform-keys.md`（D1–D16 + 逐文件改动清单 + 验收 8 条）。

- **起因**：`af9ee07` 只修了 `Delete`/`Backspace`。项目里三种修饰键写法并存——只有剪贴板用了跨平台的 `Modifiers::COMMAND`，其余是 `Modifiers::CTRL` 或直接读 `i.modifiers.ctrl`，在 macOS 上都只认物理 `Control`。已写 `ctrl || command` 的（滚轮缩放 / 吸附开关 / 标尺 loop）是另一半，于是同一套语义两半各走一边。
- **更糟的一条**：`keyboard.rs:692` 的全局白名单只认 `modifiers.ctrl`，macOS 上 `Cmd+Z` 会落到 `:731` 变成**降八度**、`Cmd+S`/`Cmd+A` 会落到 `KEYMAP` **弹出一个音**。
- **范围**：① 新模块 `ui/src/mod_keys.rs`（`consume_mod1` / `mod1_held` / `mod_key_label`）收口全部判定；② 全局键与卷帘/时间轴/patch 的 `A` / `Shift+A` / `G` / 加选 / 切线；③ 捏合不再要求修饰键、Patch 补 `Shift+滚轮` 平移；④ CLAP / VST3 默认目录按 OS 分支；⑤ 非 Windows 隐藏 WASAPI loopback 文案；⑥ 菜单 `shortcut_text` 与静态提示行按平台渲染 `⌘`；⑦ `docs` 口径统一。
- **不做**：macOS 输入法、非 QWERTY 音位重映射、插件 GUI 内嵌的 mac/Linux 实现、可配置键位表、`⌥`/`⌃` 字形。
- **顺序**：M1 helper → M2 全局键 → M3 视图键与鼠标（M6 插件目录可并行）→ M4 手势 → M5 文案 → M7 文档。
- **门禁**：两种修饰键组合（`{ctrl,command}` 与 `{command,mac_cmd}`）跑同一批断言；`rg "modifiers\.ctrl|Modifiers::CTRL"` 只剩 helper 与 `editing.rs` 的 `Ctrl+Tab` 例外；全量 fmt + clippy `-D warnings` + test（沙箱外）。
- **状态**：**已交付（2026-11-25）**，M1–M7 全部落地；实施要点与测试见 `implementation.md` F-050。

## macOS 应用打包（F-051，2026-11-25 立项）

用户诉求：macOS 发布物从"压缩的裸二进制"改成 `.app`，并在 README 与发布页补上未签名应用的放行说明。

Spec：`spec/macos-app-bundle.md`（D1–D7 + 验收 5 条）。

- **起因**：`release.yml` 的 Unix 分支把 universal 二进制直接塞进 `tar.gz`，Finder 不能双击；`lipo` 之后原签名失效，Apple Silicon 上还可能直接被杀。
- **范围**：① macOS job 单独打 `GlitcherZ.app`（`Info.plist` + `Contents/Resources` 文档 + ad-hoc 签名 + `ditto` zip）；② 发布页下载表与运行时说明改口径；③ 根 `README.md` 增加"下载与安装"（英文 + 中文），写清 Gatekeeper 三步放行与 CLI 路径。
- **不做**：Developer ID / notarization、DMG、自动更新、图标设计、`.glz` 文件关联。
- **状态**：**已交付（2026-11-25）**。

## Audio clip 淡入淡出与边界 declick（F-056，2026-12-07 立项）

用户诉求：先判定「曲线连 volume 能不能当 fade 用」，再决定这一项要不要单做、还是做成生成曲线的快捷方式。

Spec：`spec/audio-fade.md`（D1–D10 + 验收）。

- **结论：曲线不行**。`AudioTrackProcessor::set_param` 返回 `false`——音频轨节点没有参数槽，`TrackGain` 曲线实际落在混音通道推子上，即**整轨**而非单个 clip；自动化又只在每块起点采样一次，与 clip 边界不对齐，做不出 declick。同轨两个 clip 共用一条曲线、移动/裁剪后曲线失配、一次拖拽造 control 轨 + 电缆，都是曲线路线的固有成本。「生成曲线的快捷方式」继承全部缺陷，不做。
- **范围**：**M1** `render_clip` 无条件 2 ms 边界微淡（修复爆音，零文档/UI 改动）→ **M2** `fade_in_s` / `fade_out_s` 字段 + 时间轴顶部两角手柄 + clip 面板 `Gain` / `Fade in` / `Fade out`。
- **不做**：等功率 / 自定义 fade 形状、fade ↔ automation 互转、自动 crossfade 配平、MIDI/control clip fade、`PROJECT_VERSION` bump。
- **状态**：已交付（2026-12-07），M1 / M2a / M2b / M2c 分四个 commit；实施要点见 `implementation.md` F-056。

## 时间码显示（F-057，2026-12-07 立项）

用户诉求：状态栏的 `Uptime` 没有意义，改成**歌曲时间**；并且要保留 bar/beat 数字。

Spec：`spec/timecode.md`（D1–D8 + 验收）。

- **按曲线积分，不按 base 乘法**：`Project::sec_per_tick()` 只认 base BPM，而 U3b 的 tempo 曲线会在播放中改写 transport；换算必须复刻 `evaluate_automation` 的求解顺序（每轨取首个覆盖 tick 的 clip、多轨按文档顺序后者胜出、无覆盖回落 base、经电缆 map 的 log 轴）。
- **范围**：模型 `TempoMap`（只在 tempo clip 覆盖段按 32 tick 细分，空白段按 base 速率一次算完）+ App 侧 `Arc::ptr_eq` 缓存 + 状态栏 `Pos {bar}.{beat} · {m:ss.mmm}`，删 `Uptime`。
- **不做**：秒 → tick 逆函数、按时间 seek、SMPTE / drop-frame、标尺时间刻度。
- **状态**：已交付（2026-12-07），M1 / M2 两个 commit；实施要点见 `implementation.md` F-057。

## MIDI 输出（F-058，2026-12-07 立项）

用户诉求：让工程里的音符能驱动外部硬件（合成器 / 鼓机），并且外部设备能跟随本项目的走带。

Spec：`spec/midi-output.md`（D1–D11 + 验收）。

- **tap 在 sequencer**：MIDI 输出是「这一轨写了什么」，所以取 `SequencerSink` 上的调度事件，不取节点图输出——琶音器 / LFO MIDI 节点属于乐器侧，不二次转发。`NoteEvent` 原本不带通道，`sink.note` 必须补上 `channel`，`pending_offs` 也要加一列，否则停止时释放的 note-off 无法按通道精确送回。
- **RT 边界**：音频线程只写 rtrb 队列（容量 512）+ 一个按轨位的原子掩码；端口打开在控制线程（`midir` 的 `connect` 是同步系统调用），连接 move 进单一发送线程，1 ms 轮询。发送是块量化的——引擎的 onset 本来就在块边界，块内时间戳只会引入假精度。
- **绑定**：`MidiTrack.midi_out: Option<String>`（端口名，随工程保存，找不到只报告不阻断）；`ProjectMetadata.midi_clock_out` 控制 24 ppqn 时钟 + start/continue/stop。时钟与音符共用同一端口，多轨同端口只发一份。
- **清理**：`release_pending_notes` 的按音高 off 同步推给输出；stop / pause / panic 额外发 16 通道 CC 120 / 123，保证任何情况下不留挂音。
- **不做**：插件 MIDI 输出 / thru、块内时间戳、MTC、时钟输入、离线渲染带 MIDI 输出。
- **状态**：已交付（2026-12-07），M1 / M2 / M3 三个 commit；实施要点见 `implementation.md` F-058。

## FLAC 导出（F-059，2026-12-07 立项）

用户诉求：把 2026-12-06 review 里「导出只有 WAV」的缺口补上，先做无损压缩的 FLAC。

Spec：`spec/flac-export.md`（D1–D12 + 验收）。

- **起因**：`hound` 只写 PCM WAV，`symphonia` 只解不编码；现有 `ExportJob` 的渲染、pass、尾音、取消都已稳定，只缺「样本 → 文件」的另一条写入路径。
- **编码器**：`flacenc 0.5.1`（纯 Rust / Apache-2.0 / MSRV 1.83），`default-features = false`；用 `encode_fixed_size_frame` 按 4096 帧流式编码，不缓存整曲样本。
- **范围**：`Container { Wav, Flac }` + `ExportSink` 枚举；FLAC 仅 16 / 24-bit（32f 仍是 WAV 专属）；GUI `Format` 单选与扩展名归一；stem 跟随容器扩展名；headless / CLI / MCP 按输出扩展名推断容器。
- **不做**：MP3 / AIFF / ALAC / Opus、32-bit float FLAC、标签与封面、后台编码线程、多声道；`--wav` / `render_wav` 名称不改。
- **门禁**：FLAC 用 `claxon`（dev-only）逐样本回读；WAV 零回归；fmt + clippy `-D warnings` + 全量 test（沙箱外）。
- **状态**：已交付（2026-12-07），M1 / M2 / M3 三个 commit；实施要点见 `implementation.md` F-059。

## 容量预算（F-060，2026-12-08 立项）

用户诉求：sends/aux 暂缓，先把会撞墙的容量硬限制查一遍并扩掉（小节数、音符数、curve 锚点数、节点数、接线数）。

Spec：`spec/capacity-budget.md`（D1–D11 + 实测表）。

- **T1（已交付）**：曲线锚点 64 → 512，同时把 `RtAutomation::points` 从定长 `[_; 64]` 改成控制侧 `Vec`——定长 512 内联会让 16 条控制轨常驻 8.4 MiB，改堆后反而降到 128 KiB（`RtControlClip` 560 → 64 B）。小节 256 → 1024、`MAX_MARKERS` 32 → 128。pending offs 16 → 64，并修掉「满表覆盖槽 0」的静默挂音：改成保留最早到期的 64 个 off，被挤掉的音符当天收尾。
- **T2（已交付）**：节点 64 → 128、接线 256 → 512、MIDI 扇出 4 → 8。`ExecPlan` 随节点翻倍到 48 KiB，所以 plan 改成装箱传递（旧箱经新的 plan 垃圾队列回控制线程）——队列 256 槽从 6.0 MiB 降到 1.75 MiB；顺手把 61 KiB 的 slot 表挪上堆，`RtGraph` 60 → 10.3 KiB、`BlockRunner` 50 → 18.4 KiB（T2 首跑 `batch_cli` 就是被 debug 栈溢出挡住的）。PDC 环仍按 16 384 帧/节点（满 128 节点 16 MiB），懒分配留作后续。
- **T3（已交付）**：MIDI 轨 16 → 32、音频轨 8 → 16。真正的工作量不在常量而在位宽——R7/R8 烤音掩码是 `u16`，装不下第 17–32 轨（`1 << 16` 在 `u16` 上溢出），整链改 `u32`；顺手修掉 `block.rs` 里两处 `0..MAX_AUTO_TRACKS.min(16)` 的连坐（`baked_notes` 的位图按 MIDI 轨置位，却拿控制轨数当上界，16→32 后第 17–32 轨会静默丢烤音）。节点预算够用（每条 MIDI 轨只占 2 个节点：voice + delay，channel 复用 delay），`MAX_NODES` 不动；`MAX_MIXER_CHANNELS = 32` 成为新瓶颈（48 条源轨不能全进一个 mixer，记录不扩）。
- **不做**：拍号变化点扩容（`SetMeterMarkers` 内联 `[MeterSeg; 65]` 随命令队列常驻，正解是改走 structure queue）、每 clip 音符上限（引擎侧早已无硬上限）。
- **门禁**：每个 T 一批 commit；`size_of` 探针改成的预算断言挡住「把曲线改回定长」「往 `ExecPlan` 再塞一张 `[_; 128]` 表」这类膨胀。

## egui 0.38 升级（V1–V4 已交付 2026-12-10；V2–V4 = F-062）

用户诉求：评估升级到 egui / eframe 0.38 对本项目有什么收益。

**版本事实（已核 crates.io 元数据，不是猜测）**：0.38.0 于 2026-12-01 发布，eframe / egui / epaint / ecolor / emath / egui-winit / egui_glow 同步。`rust-version = 1.95`，与 0.37 **完全相同**——workspace 里写的 `1.85` 从 0.36 起就已过期（CI 跑 stable，所以没暴露），已一并改成 `1.95`。winit 仍是 0.30 / `rwh_06`、`raw-window-handle` 仍是 0.6，`frame.winit_window()` 与 `plugin_window.rs` 的句柄路径不受影响；本项目用到的 feature 名一个没变（`glow` / `persistence` / `clipboard` / `wayland` / `x11` / `default_fonts` / `monochrome_emoji_fonts`），`Cargo.toml` 只改版本号。

**现状锚点（升级前）**：锁在 0.37.0（`Cargo.toml:32,39`）；glow 后端；插件编辑器走 `crates/glitcherz-ui/src/plugin_window.rs`（298 行，全 crate 唯一的 `unsafe` 模块，自建 `STATIC` 子窗口 + 每帧 `SetWindowPos`）；因为「原生子窗口不能被 egui 裁剪，滚动会糊到相邻 UI」，编辑器被刻意排除在 `ScrollArea` 之外（`inspector_panel.rs:99-103`），只能在 `lib.rs:3013-3017` 每帧 `hide()` / `reposition`。

**收益（按对本项目的实际价值排序）**：

1. **`egui::EmbeddedView`**（#8854）：只占位、不绘制的 widget，pass 结束后把每个 view 的可见矩形 / z / 输入区写进 `PlatformOutput::embedded_views`；**不在屏上（被 `Ui` 隐藏、被滚动裁掉）的 view 直接不出现在列表里**，集成方据此隐藏。对我们是三件事：①部分裁剪终于有解（现在只有「整块滚出视口才 `hide()`」，裁掉一半时子窗口照样整块盖在外面）；②可以解除「编辑器必须待在 `ScrollArea` 外」这条结构约束；③跨平台从「自己发明」变成「照契约实现」，`plugin-gui.md` D3 的 NSView / X11 后补只剩平台后端。**约束见 `spec/plugin-gui.md` §12**——glow 是不透明 GL surface，必须 `.above()`；独立 HWND 不能被 egui 裁剪，`view_paint_areas` 对我们只能当「收窄窗口 / `SetWindowRgn`」的依据用。
2. **`ViewportInfo::monitor_refresh_rate`**（#8950）：走带 / 电平现在固定 50 ms（20 Hz）节拍，有刷新率后能按屏走，144 Hz 下播放头不再跳格。
3. **与本项目高频动作直接相关的修复**（零改动白拿）：`DragValue` 在 `update_while_editing(false)` 下 Esc 取消失效（#8924）、IME 在重复请求焦点时被打断（#8885，影响中文重命名）、`Sides` 收缩侧盖画另一侧（#8783）、首帧 `content_rect` 与 zoom 顺序（#8892）、右键菜单二次右键不关（#8925）、调试 `Id`/`IdSalt` 源表泄漏（#8754）。
4. **字形光栅化提速**（#8789）：参数表 / 插件名列表 / 卷帘标签这类文本密集界面的首次排版与图集扩容更快。
5. **`Ui::resize_line_stroke`**（#8903，分隔条）、**`LayoutSection::wrap_indent`**（#8939，悬挂缩进）——以后能用上，不是当下刚需。
6. 旁证一条：0.38 修了「系统字体缺全角形式与 CJK 标点」（#8849）。只在将来评估「用 `system_fonts` 换掉 5 MB 内置 Noto SC 子集」时才有意义，现在内置字体不受影响。

**成本与风险**：

- **破坏性 API 在本仓库全落空**：`ColorImage` 内部字段私有化（#8714，全仓 0 处使用）、`Style::compact_menu_style` 移除（#8909，0 处）、`CollapsingHeader` 改收 atoms（#8780，5 处传 `&str` / `String`，`IntoAtoms` 覆盖，无需改）、`egui_extras` 没引入。
- **视觉回归是唯一实活**：`Grid` 现在有自己的 `TableStyle`，默认带 `cell_margin` 内边距**和斑马纹**（#8981 / #8987）；单行 `TextEdit` 默认垂直居中（#8993）。本仓库 16 处 `Grid`（inspector 参数表 14 + `settings` + `event_list`），且没有覆盖全局 `Style`，整套参数面板会变样——要么接受，要么显式 `striped(false)` / 调 `cell_margin`。必须开窗口逐屏核对（与 0.37 那次同性质的活）。
- **时机**：0.38.0 才发了 8 天，还没有 0.38.1；`egui_webview` 的 Windows / macOS 原生后端仍在做。我们只用 egui 侧的 `EmbeddedView`（eframe 已转发 `PlatformOutput`），但这套 API 有可能在 0.39 微调。

**分步**：

- **V1（框架升级）**：**已交付 2026-12-10** —— 版本号 + `rust-version` + 开窗口核对，`fmt` / `check` / `test` / `clippy` 四条门禁全绿（`clippy` 先撞上既有 lint 债，已由独立 chore 清掉，见下方「状态」）。
- **V2（EmbeddedView 接入，已立项 F-062 `spec/embedded-view.md`）**：先做 Windows 等价替换（用 `visible` 驱动 `SetWindowPos`、被裁就收边、缺席就隐藏），再用 `view_input_and_paint_areas` + `SetWindowRgn` 让弹窗压住的部分被挖掉；「编辑器不进 `ScrollArea`」只是解除了禁令，是否搬进去另议。`plugin_window.rs` 的 `unsafe` 面缩小但不为零（`SetWindowPos` / `SetWindowRgn` / `DestroyWindow` 仍在）。
- **V3（macOS 后端）**：**已落地 2026-12-10**，仅编译验证；`NSView` 容器 + 坐标翻转，细节见下方「状态」。
- **V4（Linux / X11 后端）**：**已落地 2026-12-10**，仅编译验证；X11 子窗口 + SHAPE 裁剪，并顺带修掉 CLAP / VST3 宿主层的平台硬编码（否则 macOS / Linux 的容器都白搭），细节见下方「状态」。

**已确认**：`embedded_views` 的矩形是 client 相对坐标（0.37 那次因为多减 `ClientToScreen` 原点而整体上移一个标题栏，这次没有再犯），直接 `rect * ppp` 即可。

**状态（V1 已交付 2026-12-10）**：`eframe` / `egui` 等 8 个 crate 升到 0.38.0（连带 28 个包），workspace `rust-version` 1.85 → 1.95。**零 `.rs` 改动**：`cargo check --workspace --all-targets` 一次过、`fmt --check` 干净、`clippy -D warnings` 与 `test --workspace`（44 个二进制 / 1 551 passed / 0 failed）全绿；开窗口看过 Timeline / Patch / Inspector，参数表没有重叠错位，斑马纹与内边距在深色主题下看不出差别。实施要点与破坏性变更逐条核对见 `implementation.md`「egui 0.37 → 0.38」。

- **lint 债已清（2026-12-10，独立 chore 提交）**：工具链 1.100 把 `collapsible_if` 扩到 let-chain，暴露 63 处**与升级无关的既有**告警（`collapsible_if` 58 + `chunks_exact_to_as_chunks` 3 + `manual_is_multiple_of` 2；ui 38 / engine 18 / model 2 / fixture 5）。用 `cargo clippy --fix --workspace --all-targets` 机械折叠成 `if let A && let B`（语义等价、无分配），清完复跑 44 个测试二进制 / 1 551 passed / 0 failed，与清之前逐项一致。三条门禁现在全绿。
- **V2 已交付 M1 + M2（F-062，2026-12-10）**：设计见 `spec/embedded-view.md`（D1–D10），实现要点见 `implementation.md`「F-062」。面板改成 `ui.add(EmbeddedView::new(id).above().size(..))`，几何在 `eframe::App::output_hook` 里应用（`embedded_views` 只在 `end_pass` 生成，`ui()` 中途读恒为空），缺席即隐藏，遮挡用 `view_input_and_paint_areas` + `SetWindowRgn` 挖掉；`PluginEditor.rect` 字段删除。**2026-12-10 用户用真实插件实测无异常**。
- **V3 已落地（F-062/M3，2026-12-10）**：macOS 后端 = 裸 `NSView` 子视图（`addSubview` 到 content view），`apply_embedded_view` 做 `setFrame:` + `setHidden:`，按 `parent.isFlipped()` 换算 egui 的左上原点；`main_window_handle` 补 `RawWindowHandle::AppKit` 分支。**只有编译门禁**（`cargo check` / `clippy -D warnings --target aarch64-apple-darwin` 全绿），没有 Mac 真机可测，翻转坐标与 Retina 缩放是最可能的出错点（见 spec §8）。
- **V4 已落地（F-062/M4，2026-12-10）**：Linux 后端 = 未映射的 X11 子窗口（`create_window` 到 winit 窗口，depth / visual `CopyFromParent`、背景 `None`），`apply_embedded_view` = `configure_window` + `map_window`，`mask` 走 SHAPE 扩展（bounding + input 两种形状，缺失则降级为只按 `visible` 收边）；单位与 Windows 同（`rect * ppp`），**与 macOS 相反**；宿主开自己的 X 连接（X 资源是 server 全局的），`main_window_handle` 补 `Xlib` / `Xcb` 分支。**只有编译门禁**（`cargo clippy --workspace --all-targets --target x86_64-unknown-linux-gnu -- -D warnings` 全绿，`alsa-sys` 的 pkg-config 用假 wrapper 顶过去），Wayland 原生会话明确不嵌（没有 XID）。
- **V4 顺带修掉的宿主层硬编码（重要）**：CLAP 宿主原本无条件 `GuiApiType::WIN32` + `Window::from_win32_hwnd`，而 `clap_window` 自带 **api 字符串**、插件按它解释句柄；VST3 宿主原本无条件 `kPlatformTypeHWND`。也就是说 **M3 交付时 macOS 其实还开不了插件 GUI**——容器有了，握手却还在说 Win32。现在两者都按平台取值（`default_for_current_platform()` / `HWND` · `NSView` · `X11EmbedWindowID`），两个 fixture 改成按本平台应答，三平台协议测试保持绿。
- 原 `spec/plugin-gui.md` §12 草案已整体搬入该 spec，那里只留指针。

## 键盘输入节点路由（F-064，2026-12-11 立项）

用户诉求：vk 不只管试听，还承担 MIDI 录音；允许手动连线指定目标，删掉连线后自动（虚线）连到当前选中的 instrument。讨论中补了两条：路由是**每个节点自己的属性**（允许多个自动节点），以及一个与路由正交的 **mute**。

Spec：`spec/keyboard-input.md`（D1–D14 + 状态矩阵 + 触点 + M1–M4）。`plugin-gui.md` §8 已改为指针。

- **问题**（已核代码）：① 先接线才能出声，`Ctrl+L`（`patch_ops.rs:2396`）只是补丁；② 拖线路径 `connect_keyboard_midi`（`:2273`）调 `clear_midi_sources`（`:2094`）会顶掉时间轴 MIDI 连线、并顺带删掉 `arp → 合成器`，而 `Ctrl+L` 不清——同一动作两种语义；③ 扇出与选中无关，弹出声要先读 patch。清空本身多余：键盘线不进引擎图（`engine_sync.rs:95`），`validate` 的 `midi_external_in` 不设上限，注释明写 "Timeline + keyboard together stay legal"。
- **口径**：source（Computer / Device）与 route（follow / manual）正交，各占面板一处；**显式连线 = pin**，优先于选中，删线即回到跟随；`muted` 是正交开关而非第三档（`manual` + 零连线已经是静音，第三档与它重叠）；隐式路由**不进文档**、不产生 undo，只画 transient 虚线 ghost；目标 = 最后一个选中的 instrument（显式 `audition_target`，不看 selection Vec 的几何序），带 MIDI FX 时投给**链首**。
- **边界**：录音接管仍优先（听的和录的必须是同一音源）；`Device` 的 follow / mute 因 `MidiInputHub` 无 held 表（`midi_input.rs:189` 只重发 targets，目标一变就漏 Off）延后到 M4，v1 只放 `Computer`；多个节点同时 follow 合法（不同物理源、同一目标，不构成 double trigger）。
- **M1（✅ 2026-12-11）**：修「拖线清源」两处 + 三条回归单测。**M2（✅ 2026-12-11）**：`follow`/`muted` 字段 + `midi_chain_head` + `keyboard_live_routes` 四态化（纯函数，7 条单测），顺带修掉「`vk → arp → 合成器` 时 arp 收不到音符」。**M3（✅ 2026-12-11）**：面板 Route radio + Mute 开关、`audition_target` 粘住与松开后切换、虚线 ghost、muted 压暗 + 标题带可点的 `M` 徽标、状态栏四态、默认工程去连线。**M4（✅ 2026-12-11）**：`PortRoute` held 表（128 槽）+ retarget / 关端口 / `close_all` 先补 Off + 开放 `Device` 的 follow / mute（4 条单测）。实测补丁：新建 Device 节点默认 follow（D2 修订）+ 状态栏报每个硬件节点的路由 + 端口打开日志；再补 ghost 每节点一条（D3）+ 硬件 retarget 改为等松键（D15）；第三轮把挂起解除从「每帧采样 held==0」改成「全松边沿事件」（`MidiInputStats::all_off` + `vk_release_wake`）;第四轮定位到真凶——MIDI 消息不唤醒 egui，演奏期间界面可以几秒不重绘，故补 `MidiInputHub::set_waker`（每条 note 唤醒一次界面）。

## 历史系列索引

已完成系列的细节不再占用本文件；下表保证 spec 里「对应 `plan.md` 某系列」的旧引用仍可解析。按**特性**检索请用 `implementation.md` 的「特性 ID 注册表」（`F-ID` ↔ spec ↔ 原系列），编号规则见 `AGENTS.md`「特性编号（F-ID）」。

| 系列 | 范围 | 状态 | 设计 | 实现 |
| :--- | :--- | :--- | :--- | :--- |
| 路线图 | 1–10（正弦 → 多轨 → 卷帘 → 自动化 → CLAP/VST3） | 已交付 | — | `implementation.md` 分节 |
| P 系列 | P1–P6（节点图、Mixer、反馈环路） | 已交付 | `spec/node-graph.md` | `implementation.md` 节点图 / Mixer / 反馈环路 |
| M 系列 | M1–M4（数据模型、命令层、编辑交互） | 已交付 | `spec/editing-model.md` | `implementation.md` M1 / M4a / M4b |
| U 系列 | U1–U14（走带、文件、拍号、控制轨、采样器、audio track、导出、Inspector、插件浏览器、内联管理、裁剪、曲线、SoundFont、mixer 条） | 已交付 | `spec/{audio-track,audio-trim,sample-player,export-audio,plugin-browser,control-tracks,sf2-loader}.md` | `implementation.md` 各同名节 + 「系列实施补记」 |
| E 系列 | E1–E5（效果器框架 + EQ/压缩/混响/调制/失真类） | 已交付 | `spec/effects.md` §14–§18 | `spec/effects.md` 实施勘误 + `implementation.md` |
| SF2 / 音色库 | S1–S6 + U13（节点自足化） | 已交付 | `spec/sf2-loader.md` | `implementation.md` SF2 节 + 「系列实施补记」 |
| 插件宿主 | G1–G7（GUI 嵌入、参数回接、VST3 IPlugView） | 已交付 | `spec/plugin-gui.md` / `plugin-state.md` / `plugin-browser.md` | `implementation.md` 各同名节 + 「系列实施补记」G4/G5 |
| R 系列 | P0–P5（多 clip 卷帘 + 音高曲线） | 已交付 | `spec/roll-multiclip.md` | `implementation.md` 多 clip 卷帘等节 |
| W 系列 | W1–W5（鼓机、平铺、命名、编组、随机化、strum） | 已交付 | `spec/drum-kit.md` / `timeline.md` / `midi-generators.md` | `implementation.md`「系列实施补记」 |
| LFO / MIDI nodes | 控制源与块内事件总线 | 已交付 | `spec/lfo.md` / `midi-nodes.md` | `implementation.md`「系列实施补记」 |
| S 系列 | S1–S3（稳定性、最短的板、交付打磨） | 已交付 | `spec/{autosave,media,export-audio}.md` | `implementation.md` 各同名节 + 「系列实施补记」 |
| 录音 | R1–R8（节拍器、capture、midir、音频输入、烘培） | 已交付 | `spec/recording.md` | `implementation.md`「录音输入 UI 归位」+「系列实施补记」 |
| X 系列 | X1–X3（symphonia 解码） | 已交付 | `spec/audio-decoding.md` | `implementation.md`「系列实施补记」 |
| Y 系列 | S0–S5（headless 渲染、三个乐器、CLI、MCP） | 已交付 | `spec/{cli-commands,mcp-server,pluck-instrument,organ-instrument,wavetable-instrument}.md` | `implementation.md` S0–S5 各节 |
| Z / B 系列 | Z0–Z2、B1–B2（双口、侧链、vocoder、模态声源、clip mute） | 已交付 | `spec/{dual-audio-input,sidechain-compressor,vocoder,modal-instrument}.md` / `timeline.md` D31 | `implementation.md` 各同名节 |
| I 系列 | I1–I6（交互打磨） | 已交付 | 决策表见 `implementation.md` | `implementation.md` I 系列 |
| F-048 | Editor 视图修缮（力度单音 / 音频尾段播放 / 波形裁剪 / 曲线时间轴 + 目标切换） | 已交付（2026-11-18） | `spec/editor-view.md` | `implementation.md` F-048 |
| F-049 | Editor 单一画布（curve 焦点并入钢琴卷帘 / 非焦点淡显 / 曲线写时增长） | 已交付（2026-11-18） | `spec/editor-curve-focus.md` | `implementation.md` F-049 |
| F-050 | 平台键位与提示修缮（macOS `Cmd` 化 / 捏合 / 插件默认目录 / 文案） | 已交付（2026-11-25） | `spec/platform-keys.md` | `implementation.md` F-050 |
| F-051 | macOS `.app` 打包与未签名安装指引 | 已交付（2026-11-25） | `spec/macos-app-bundle.md` | `implementation.md` F-051 |
| F-052 | Modulator（Ring/AM 合一） | 已交付（2026-11-29） | `spec/modulator.md` | `implementation.md` F-052 |
| F-053 | Modulator FM/PM | 已交付（2026-11-29） | `spec/modulator-fm-pm.md` | `implementation.md` F-053 |
| F-054 | Patch 内联选项按钮 | 已交付（2026-11-29） | `spec/inline-option-buttons.md` | `implementation.md` F-054 |
| F-055 | Patch 预设（`.glzpatch`） | 已交付（2026-12-06） | `spec/preset.md` | `implementation.md` F-055 |
| F-056 | audio clip 淡入淡出与边界 declick | 已交付（2026-12-07） | `spec/audio-fade.md` | `implementation.md` F-056 |
| F-057 | 状态栏时间码（tempo 曲线积分） | 已交付（2026-12-07） | `spec/timecode.md` | `implementation.md` F-057 |
| F-058 | 每轨 MIDI 输出 + 24 ppqn 时钟 | 已交付（2026-12-07） | `spec/midi-output.md` | `implementation.md` F-058 |
| F-059 | FLAC 导出 | 已交付（2026-12-07） | `spec/flac-export.md` | `implementation.md` F-059 |
| F-060 | 容量预算（锚点 / 小节 / pending offs / 节点与接线 / 轨道） | 已交付（2026-12-08） | `spec/capacity-budget.md` | `implementation.md` F-060 T1–T3 |
| F-061 | clip 窗口跟随的软上限（邻居为界 / 去棘轮 / paste 命令化 / 卷帘窗口带） | 已交付（2026-12-09） | `spec/clip-window-cap.md` | `implementation.md` F-061 |
| F-062 | 插件编辑器接入 `egui::EmbeddedView`（Win32 region / macOS `NSView` / Linux X11 + 宿主平台握手） | 已交付（2026-12-10；Windows 实测，macOS / Linux 编译验证） | `spec/embedded-view.md` | `implementation.md` F-062 |
| F-063 | 任意轨道 / 通道删除（轨道头、通道条 `×`，引擎按文档重建） | 已交付（2026-12-10） | `spec/track-channel-removal.md` | `implementation.md` F-063 |
| F-064 | 键盘输入节点路由（跟随选中 / 显式连线 pin / 正交 mute / 虚线 ghost） | 已交付（2026-12-11） | `spec/keyboard-input.md` | `implementation.md` F-064 |
| F-065 | patch 里逐轨 / 逐通道删除（`Timeline` outlet 行 / `Mixer` inlet 行 `×`） | 已交付（2026-12-11） | `spec/patch-track-channel-removal.md` | `implementation.md` F-065 |

## 明确不做（全局）

- **Score Editor 五线谱**：`soundcraft` 自述是 readable sketch，价值不如把 piano roll 做扎实。
- **command journal / macro recording**：暂无 macro 需求。
- **轨道文件夹**：W3b 已选择 clip 级跨轨编组，不做轨道层级。
- **全局 Mixer 独立视图**：mixer 节点控制台 + 走带 master 组已够用。
- **audio clip 循环平铺**：audio 走裁剪语义（U11），不做重复平铺。
- **演奏期随机**：W4 只做一次性写文档，实时随机不做。
- **Echo / Gain 节点**：Delay 即回声，通道条已是增益级。
- **每效果 sidechain 输入**：已由 Z0 的双音频口 + Z1 侧链压缩替代，不再单列。
- **P5 剩余三项**：ghost velocity、泳道高度拖动、context 上限调整（`roll-multiclip.md` §14 裁决）。