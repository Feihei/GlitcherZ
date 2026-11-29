# F-052 · Modulator：Ring/AM 合一双口效果器 Spec

> ID: F-052 · 域: MIX / ENGINE · 状态：定稿（2026-11-29）
> 上游：`spec/dual-audio-input.md`（Z0 双口基建 + 旧 Ring Mod）、`spec/effects.md`（参数框架 §6/§7）、`spec/vocoder.md`（Z2 对照）。

## 1. 背景与结论

Z0 的 Ring Mod 是双口基建的**数学验收样例**：零状态、单参数（`mix`）、`out = lerp(main, main × mod, mix)`。

讨论起点：是否在 ring mod 与 vocoder 之上做一个「模式可选（ring / amp / FM / phase / vocoder）」的综合 modulator 节点。**结论：不做五合一**——这些模式只在「吃两个音频输入」这一点上重合，状态结构与参数集完全异构：

| 模式 | 状态结构 | 参数面 | 判定 |
| :--- | :--- | :--- | :--- |
| ring / amp（AM） | 零状态逐样本乘法 | 1–2 槽 | **同构，合并**（本 spec） |
| FM / phase | 延迟线 / 相位累加器 + mod index | 与乘法无关 | 状态异构，**需独立立项**（且「Mod 口接音频做相位调制」语义要先想清楚；若诉求是曲线调音源相位，PATCH 域 pitch 口已覆盖） |
| vocoder | 16 带 SVF × 2 声道 + 包络 + 空气通路（8 槽） | 已独立交付 | **维持现状** |

合并的工程理由：参数框架 descriptor 是静态 `&'static [ParamSpec]`（≤12 槽），无法表达「模式相关参数集」；异构状态会让选 ring 模式的实例常驻 vocoder 滤波器组、并触发模式切换冷启动问题；测试矩阵随模式数相乘。

而 ring 与 AM 数学同构：`AM = main × ((1 − depth) + depth·mod)`、`ring = main × mod`，一个连续 `depth` 参数即可覆盖两端（`depth=1` 即 ring、中间值即经典 AM——`1 + depth·(mod−1)`，载波按 `1−depth` 泄漏），连模式开关都不需要。

## 2. 决策

| ID | 决策 |
| :--- | :--- |
| F52-D1 | **升级而非新增**：`BuiltinEffectKind::RingMod` → `Modulator`、`EffectParams::RingMod(RingModParams)` → `Modulator(ModulatorParams)`、`realtime/ring_mod.rs` → `realtime/modulator.rs`（`ModulatorProcessor`）。两处 serde 变体均加 `alias = "ring_mod"`，旧工程 `kind: "ring_mod"` 原样加载（先例：Z1 merge 的 `sidechain_compressor` alias）。不保留独立的 RingMod kind。 |
| F52-D2 | **DSP**：`wet = main × (1 − depth·(1 − mod))`，`out = lerp(main, wet, mix)`，逐样本、零状态、零延迟。`depth = 1` 精确等价旧 Ring Mod；`depth = 0` 湿路径恒等（调制旁路）；中间值是带载波泄漏的经典 AM。 |
| F52-D3 | **参数 2 槽**：slot 0 `mix`（0..1，默认 1）、slot 1 `depth`（0..1，默认 1）。默认值保证旧工程（无 `depth` 字段）加载后行为与升级前**逐样本一致**（零回归）。 |
| F52-D4 | `mix = 0` 逐样本直通不变量保留（不写 buffer，平滑器照常推进，E 系列直通不变量）。 |
| F52-D5 | Mod 口未接线 = 调制器全零 → `wet = main × (1 − depth)`。默认 `depth = 1` 时输出静音（延续 Z-D12「调制源缺失」语义）；`depth < 1` 时输出衰减直通——AM 的物理直觉（无调制信号 ≈ 直通），**修订 Z-D12 的表述**。 |
| F52-D6 | **明确不做**：模式开关（ring/AM 用 depth 连续覆盖）；FM / phase 调制（另立项）；vocoder 合并；内部调制振荡器（Mod 口只吃音频信号）。 |
| F52-D7 | UI：label `Modulator`，inline 行两槽（mix / depth）；descriptor 名称 `Modulator`；双口标签仍 Main / Mod（Z0 基建不动）。 |

## 3. 实现面（复用 Z0 双口清单）

| 层 | 文件 | 改动 |
| :--- | :--- | :--- |
| engine | `realtime/modulator.rs` + `realtime/mod.rs` | `ModulatorProcessor`（2 槽 `EffectParamBank` + `process_with_aux`） |
| engine | `realtime/effect/mod.rs` | `Modulator` 变体 + `ALL` + `audio_inputs()` = 2 + `descriptor()` 分发 |
| model | `model/lib.rs` | `ModulatorParams { mix, depth }` / `EffectParams::Modulator`（alias `ring_mod`）/ `BuiltinEffectKind::Modulator`（alias）/ label / slot 轴 / `slot_count` / `slot_value` / `set_slot_value` |
| ui | `effect.rs` | 表驱动三处 match（kind 映射 / 默认参数 / processor 构造） |
| ui | `headless.rs` / `patch.rs` 测试 | `RingMod` 引用改名 |
| docs | `manual.md` / `glossary.md` / `plan.md` / `implementation.md` / `AGENTS.md` | 文案与索引同步 |

## 4. 测试矩阵

- ring 数学（默认 `depth=1`）：Main × Mod 双声道独立（旧测试平移）。
- AM 恒等：`depth=0, mix=1` → 输出 = Main。
- 中点插值：`depth=0.5, mix=1`，`mod=±1` → `main × 1` / `main × 0.5`。
- 缺 Mod 口：`depth=1` 静音、`depth=0` 衰减直通（F52-D5 两端）。
- 静音输入 → 输出静音；满幅输入 → 无 NaN/Inf。
- `mix=0` 逐样本直通（buffer 不写）。
- `effect_rt_audit` 双口零分配（改名后保留）。
- model：RON 往返 tag `modulator` + **旧 tag `ring_mod` 且无 `depth` 字段加载 → `depth=1`**（零回归锁）。

## 5. 验收

- [x] 全部测试矩阵绿；`fmt` / `clippy --workspace --all-targets -D warnings` / `test --workspace` 全绿。
- [x] 旧工程兼容：`ring_mod` tag alias 加载 + 默认 depth 零回归（测试锁）。
- [x] 用户文档同步（`docs/manual.md` 双输入表 + 效果菜单列表）。