# F-054 · Patch 视图内联选项按钮 Spec

> ID: F-054 · 域: UI / MIX · 状态：定稿（2026-11-29）
> 上游：`spec/effects.md`（G5 inline 行 / D6 表驱动）、`spec/modulator-fm-pm.md`（F-053 mode 槽）、`spec/sidechain-compressor.md`（Z1 sidechain 开关）。

## 1. 背景与问题

F-053 给 Modulator 加了离散 `mode` 槽（枚举三档）并标记 `inline_row()`，但 patch 视图的 inline 行把**所有** EffectSlot 一律渲染成数字滑条——mode 显示为 0..2 的滑轨，用户看不出 "0" 是 Ring/AM 还是 FM。Compressor 的 `stereo_link` / `sidechain`（`Unit::Bool`）则**根本没有** inline flag，节点上完全看不到这两个开关，必须打开 Inspector。

## 2. 决策

| ID | 决策 |
| :--- | :--- |
| F54-D1 | **EffectSlot 的 Enum 槽 → 横向按钮排**：`descriptor.spec(slot).choices` 的每一项一个按钮，横向均分 `hit` 区域（gap 3px·z），当前值按钮高亮（fill 灰 120 + 亮描边，风格跟随 `channel_toggle`），点击发既有 `PatchAction::SetInlineParam`——undo 与 Inspector 同步自动一致，无新动作类型。 |
| F54-D2 | **Bool 槽 → 紧凑 checkbox**（勘误：原定 Off/On 两按钮，用户反馈太宽——二选一不值得占满行；渲染为 10px·z 方框 + 手绘勾线，整行可点，当前状态经 hover text 展示——再勘误：状态文字也去掉，只留方框）。方框定位在**行右端** `hit.right() − side`：长 label（"stereo_link" ≈52px）会溢出 34px 的 label 预留列，贴 `rail.left()` 画会与文字重叠。选择数据源抽为纯函数 `effect_slot_button_choices(params, slot)`：Enum → `(choices, false)`、Bool → `(空, true)`、其余 → `None`（保持滑条），便于单测与渲染解耦。 |
| F54-D3 | **Compressor 的 `stereo_link`（slot 7）与 `sidechain`（slot 8）补 `inline_row()`**：节点上直接出现 checkbox 开关，inline 行数 3 → 5（盒高由 `inline_row_count` 自动适应）。mode 无需 engine 改动（F-053 已带 flag）。 |
| F54-D4 | 按钮**不做**文字缩放：9px 字体下最长的 "Ring/AM"（≈33px）在 31px 按钮内略紧但可读，hover text 兜底全名。宽度不足时按钮宽下限 10px·z。 |

## 3. 实现面

| 层 | 文件 | 改动 |
| :--- | :--- | :--- |
| ui | `patch.rs` | `effect_slot_button_choices` 纯函数 + rows 构建填充（EffectSlot 行）+ 渲染分支（Combo 之后、Slider 之前，`continue` 短路） |
| engine | `compressor.rs` | 两个 switch 槽加 `.inline_row()` |
| 其他 | — | 零改动（mode 槽 flag 已在 F-053；Inspector 的 ComboBox / CLI / MCP 不受影响） |

## 4. 测试与验收

- `effect_slot_buttons_cover_enum_and_bool_slots`：mode → `["Ring/AM","FM","PM"]` 按钮、compressor slot 7/8 → checkbox、Delay slot 0 → None（滑条保持）。
- `descriptor_is_well_formed` 的 inline 计数断言 3 → 5。
- [x] `fmt` / `clippy --workspace --all-targets -D warnings` / `test --workspace` 全绿。
- [x] 用户文档同步（`docs/manual.md` Modulator 与 Compressor 小节）。