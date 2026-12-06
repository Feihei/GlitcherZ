# Patch 预设（单节点 / 图片段）

> ID: F-055 · 域: PATCH / VOICE / MIX / PROJ / UI
> 状态：M1 / M2 / M3 / M4 已实施（2026-12-06）
> 关联：`node-graph.md`、`clipboard.md`（F-040）、`plugin-state.md`、`media.md`、`effects.md`

## 1. 问题与现状

用户需要保存 / 加载乐器与效果器的“预设”。当前只有一层很窄的插件预设：

| 已有机制 | 位置 | 内容 | 限制 |
| :--- | :--- | :--- | :--- |
| 插件预设 | `presets/<plugin-key>/<name>.glzpreset` | 插件私有 state 原始字节 | 只覆盖 CLAP / VST3 **乐器**节点；内置合成器、内置效果、整条效果链都没有 |

其余参数只活在工程文件里，复用一个音色只能靠 F-040 的节点复制粘贴。

**目标**：

- 内置乐器（Synth / SF2 / Sample / DrumKit / Modal / Pluck / Organ / Wavetable）与插件乐器都能存成预设；
- 内置效果与插件效果都能存成预设；
- 多节点链路（乐器 + 插入效果、效果链、控制源片段）能作为整体存取；
- 单节点预设**原位应用**：不换 `node_id`、不打断已有连线与自动化终点；
- 复用 F-040 的集群安装逻辑，不写第二套节点复制实现。

**非目标**：

- 引擎里的“组节点 / 子图容器”（可折叠、嵌套端口、嵌套自动化寻址）——本 spec 明确不做；
- 预设内嵌音频素材、跨机器素材打包；
- 参数暴露 / macro / 随机化 / 内置工厂预设库；
- 预设的删除、重命名管理界面（v1 交给文件管理器；M4 已补管理模态，见 §6）。

## 2. 决策

| # | 问题 | 结论 |
| :--- | :--- | :--- |
| D1 | 预设的单位 | **统一“图片段”（patch fragment）**：一组节点 + 片段内部连线 + 相对布局。单节点预设是该格式的退化情形（`nodes.len() == 1 && cables.is_empty()`），不再区分两套文件格式 |
| D2 | “节点组”的含义 | 只指**文件层面的片段模板**。不在引擎里新增 `NodeKind::Group`，不做嵌套图；“group”一词保留给将来的可折叠画布容器，避免与预设混用 |
| D3 | 文件格式 | RON，扩展名 `.glzpatch`，`PATCH_PRESET_VERSION = 1`，与 `PROJECT_VERSION` 完全独立（预设是用户资产，不跟工程版本迁移） |
| D4 | 存放位置 | 预设库根目录 `presets/patch/`（与既有插件预设 `presets/<plugin-key>/` 同级，`patch` 不是合法插件 key，不会冲突）；文件名（stem）= 预设名 |
| D5 | 与插件预设的关系 | 并存、不迁移。`.glzpreset` 仍是插件私有 raw blob（插件负责版本）；`.glzpatch` 是宿主文档片段（宿主负责版本）。一个 `VoiceSpec::Clap/Vst3` 节点的插件预设可以原样嵌进图片段 |
| D6 | 保存范围 | 节点白名单：`Instrument` / `Effect` / `Arpeggiator` / `Portamento` / `MidiEnvelope` / `Lfo` / `CurveMap`。`Mixer` / `Keyboard` / `Input` / `AudioTrack` / `Feedback` / 旧 `ChannelStrip` 一律不进预设 |
| D7 | 保存哪些连线 | 只存**两端都是白名单节点**的线：Audio（节点→节点）、Midi（MIDI FX→节点）、Automation（控制源→参数）。时间轴 `MidiTrack` / `AutoTrack`、`Master`、`TimelineIn`、`TrackIn` 端点的线全部丢弃 |
| D8 | id 与 track 归一化 | 保存时把节点 id 重写为文件内模板 id `1..=n`，连线端点同步重映射；所有节点 `track = 0`；布局平移到包围盒左上角为 `(0,0)`。文件因此确定、可 diff，应用时再分配真实 id |
| D9 | 单节点应用（L0） | 原位替换选中节点的 `voice` + `synth`（乐器）或 `voice` + `params`（效果），保留 `node_id` / `track` / 连线 / 自动化终点；一次 undo。要求节点类型相同；涉及插件时还要求插件身份（path + `plugin_id` / `class_id`）相同，否则拒绝并提示（不做跨插件换装） |
| D10 | 多节点应用（L1） | 按模板顺序分配 `graph.next_node_id()`，`track` 改写为目标轨道，复用 F-040 的集群安装（内部连线重映射、插件失败逐节点跳过、一次 undo）；节点/连线容量不足时**整体拒绝**，不做半截安装 |
| D11 | 外部端口 | 文件携带可选的 `ports { audio_in, audio_out, midi_in }`，保存时从跨越选择边界的连线推导（歧义则留空）。M1/M2 只用于展示与将来的“插入线中”；v1 应用一律落成独立簇 |
| D12 | 媒体路径 | 保存时把含媒体的 `VoiceSpec` 路径解析为绝对路径（相对路径按当前工程目录解析）。丢失文件沿用现有回落规则（保留字段、回落内置音源）；跨机器素材打包不在本期 |
| D13 | 插件缺失 | 应用时沿用 `spawn_node` 的现有回落：插件加载失败 → 内置音源 + 字段保留；状态 blob 不丢 |
| D14 | undo 边界 | 保存 / 读取文件不是编辑，不进 undo；应用（L0 / L1）是一次可撤销编辑，复合步骤用 `session.suspend_history()` 包住 |
| D15 | 加载校验 | 版本未知、空片段、非白名单节点、悬空连线、端口越界、节点→节点环 → 拒绝整份文件，文档不动（不截断、不跳过） |
| D16 | 预设分类 | 由内容推导：单 `Instrument` → Instrument；单 `Effect` → Effect；其余 → Fragment。文件里不单独存 `kind`，避免与内容不一致 |

## 3. 文件格式

```rust
/// Host-owned fragment file. RON, `.glzpatch`.
pub const PATCH_PRESET_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
pub struct PatchPreset {
    pub version: u32,
    /// Template ids are normalized to `1..=n`; `track` is always 0.
    pub nodes: Vec<NodeDoc>,
    /// Internal edges only; both endpoints are template ids (D7).
    pub cables: Vec<CableDoc>,
    /// Relative layout keyed by template id (bbox min = (0,0)).
    pub layout: BTreeMap<u64, [f32; 2]>,
    /// Boundary stubs inferred at save time (D11); may be all `None`.
    pub ports: PresetPorts,
}

#[derive(Default, Serialize, Deserialize)]
pub struct PresetPorts {
    /// (template id, input port) of the fragment's audio entry.
    pub audio_in: Option<(u64, u8)>,
    /// Template id whose output 0 is the audio exit.
    pub audio_out: Option<u64>,
    /// Template id that accepts MIDI.
    pub midi_in: Option<u64>,
}

pub enum PresetKind { Instrument, Effect, Fragment }
```

`PatchPreset::kind()` 按 D16 推导。`NodeDoc` / `CableDoc` 直接复用现有 serde 表示，不另造一套 node schema。

## 4. 保存语义

1. 取 Patch 选中节点；空选或含白名单外节点 → 拒绝并提示（不做静默过滤，避免用户以为存了整组）。
2. 边界端口推导（用**原始** id）：对每条跨越选择边界的线，按 kind 记录入口 / 出口；同一方向出现多个不同端点或端口 → 该端口置 `None`。
3. 节点：过滤到选择集，分配模板 id，`track = 0`，媒体路径绝对化（D12）。
4. 连线：只保留两端都在选择集内的节点→节点线，端点重映射（D7/D8）。
5. 布局：每节点位置减去包围盒左上角；缺布局的节点写 `(0,0)`。
6. 写 `presets/patch/<name>.glzpatch`；保存是文件操作，不进 undo（D14）。同名直接覆盖（与插件预设一致）。

## 5. 应用语义

### 5.1 L0 单节点原位应用

前置条件：预设恰有 1 个节点且为 `Instrument` / `Effect`；选中节点类型相同；插件身份相同（D9）。

1. `before = begin_edit()`。
2. 文档：替换 `voice` + `synth`（乐器）或 `voice` + `params`（效果），保留 `node_id` / `track`。
3. 引擎：
   - 同身份插件：对活跃 guard 调 `load_state`（复用 `load_voice_preset` 的路径），刷新滑块缓存；不重建实例。
   - 内置 / 非插件：用 `headless::spawn_node` 按新文档构建处理器，`engine.replace_node` 保 id 换装（与 sample / SF2 的 in-place swap 同一模式）。
4. 引擎拒绝 → `session.restore(before)` + 错误提示；成功 → `commit_edit("Load Preset", before)`。

跨插件身份、跨节点类型（乐器↔效果）一律拒绝，提示用户改为“新建节点”方式应用。

### 5.2 L1 图片段实例化

1. 容量预检：`graph.nodes.len() + preset.nodes.len() <= MAX_NODES` 且连线同理；超限整体拒绝（D10）。
2. 由文件构造 `clipboard::NodesCopy`：每个节点 `set_node_id(next_node_id())`、`set_track(target_track)`；布局即相对位置。
3. 调用既有 `insert_node_cluster(copy, at, "Load Preset")`：安装节点、重映射并连接内部线、插件失败逐节点跳过、一次 undo。
4. 落点 `at` = 画布光标（菜单打开时记录的 graph 坐标）；无光标则画布中心。
5. 完成后选中新节点集，状态栏报告 `node(s) / cable(s)` 与跳过数。

### 5.3 插入线中（M3，可后置）

选中一根音频线时应用图片段：要求 `ports.audio_in` 与 `ports.audio_out` 都存在（D11），走 `insert_node_in_cable` 的等价流程（断开原线 → 片段入口接上游 → 片段出口接下游）。任一端口缺失则禁用该入口，回落到 5.2。

## 6. UI

**M1（文件对话框版）**：

- Patch 画布右键菜单新增：
  - `Save Selection as Preset…`（选中为空 / 含白名单外节点时禁用并给 hover 提示）→ rfd 保存对话框，过滤 `.glzpatch`；
  - `Load Preset…` → rfd 打开对话框。
- 读取后按 5.1 / 5.2 自动选路径：
  - 单节点预设 + 恰好选中一个同类节点 → 原位应用；
  - 其余 → 在画布光标处实例化。
- 状态栏提示保存 / 应用结果与跳过数；失败给可读原因。

**M2（预设库版）**：

- 同一右键菜单增加 `Presets` 列表：扫描 `presets/patch/*.glzpatch`，按文件名排序，条目后缀显示 `[1 node]` / `[N nodes]`。
- `Save Selection as Preset…` 改为命名弹窗（默认名 `preset`），写入 `presets/patch/`；文件管理器仍可直接管理文件。
- M2 不做删除 / 重命名按钮；M4 增加管理模态（见下）。

插件 Inspector 里既有的 `Preset` 行（`.glzpreset`）保持不动，避免回归。

**M4（预设管理）**：

- `Presets` 子菜单下方新增 `Manage Presets…`，打开管理模态：
  - 列出 `presets/patch/*.glzpatch`（文件名、节点数、非法文件标记）；
  - `Apply` 复用 M1–M3 的应用路径（L0 原位 / 选中线时插入线中 / 其余 L1），落点为打开菜单时的 graph 坐标；
  - `Rename` 行内编辑文件名，拒绝空名 / 非法名 / 同名冲突，成功后在原目录改名；
  - `Delete` 需二次确认再删除文件；非法文件禁用 `Apply`。
- 命名保存时若目标文件已存在，改为显示 `Overwrite?` 确认，不再静默覆盖。
- 重命名 / 删除是文件操作，不进 undo（D14）；完成后重扫列表并标记菜单缓存失效。

## 7. 里程碑

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **M1** | model `PatchPreset`（归一化 / 校验 / 单元测试）+ `NodeDoc::set_track` + UI 文件对话框保存/加载 + L0 原位应用 + L1 实例化 + 一次 undo | — | 中 |
| **M2** | `presets/patch/` 预设库 + 菜单列表 + 命名弹窗 | M1 | 小–中 |
| **M3** | 外部端口推导 + 选中线缆时“插入线中”（5.3） | M1 | 小 |
| **M4** | 管理模态：重命名 / 删除 / 应用 + 覆盖确认 | M2 | 小–中 |

顺序：M1 → M2；M3 在 M1 后即可独立做；M4 在 M2 后做。逐里程碑单独提交。

## 8. 验收

- **往返**：选中“乐器 + 2 个效果”保存 → 新建空工程加载 → 节点数量、kind、`voice` / `params`、内部连线、相对布局一致（id 不同）。
- **L0 原位**：把 A 合成器预设应用到 B 合成器节点：B 的 `node_id`、入/出连线、指向 B 的自动化线不变；undo 恢复旧音色。
- **L1 容量**：片段节点数 + 现有节点数 > `MAX_NODES` → 整体拒绝，文档与引擎均无变化。
- **插件失败**：片段含缺失插件节点 → 该节点及其连线跳过，其余节点安装成功，文档/引擎一致。
- **媒体缺失**：Sample / SF2 路径不存在 → 节点保留字段并回落内置音源，不阻止加载。
- **非法文件**：未知版本 / 空 nodes / 悬空 cable / 混入 Mixer / 节点环 → 全部拒绝，提示原因。
- **管理**：重命名成功移动文件、列表刷新；重名 / 空名被拒绝；删除需确认且只删目标文件；保存同名文件先询问覆盖。
- **插件预设无回归**：既有 `.glzpreset` 的保存 / 加载 / 删除 / Reset 行为不变。
- `cargo fmt` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo test --workspace` 全绿（沙箱外）。

## 9. 风险与明确不做

- **跨机器媒体**：预设存绝对路径，换机器会丢素材；由 `media.md` 的收集 / 重定位流程后续解决。
- **插件二进制兼容**：插件预设与图片段都依赖插件自己的 state 版本语义，宿主不解释。
- **不做**：引擎嵌套组节点、片段内嵌音频、参数宏、工厂预设、跨工程引用（预设是自包含文件）。
