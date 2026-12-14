# 曲线锚点的精确数值输入

> ID: F-068 · 域: EDIT / UI
> 状态：M1 交付（2026-12-14）
> 关联：`editor-curve-focus.md`（F-049：叠加泳道的点击 / 拖动 / 右键删除）、`curve-map.md`（锚点存归一化值，轴在线上，`MapSpec.map/unmap`）

## 1. 问题

叠加泳道的锚点只有鼠标手势：点击落点、拖动改位置、右键删除。要「把包络精确设到 -6 dB」「把锚点放到第 960 tick」只能靠拖，拖到手稳为止，且轴是按目标参数换算过的（`MapSpec`），肉眼换算不成。

## 2. 决策

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| D1 | 入口 | **双击锚点**打开数值编辑窗。单击仍是「在空白处落点」，拖动仍移动，右键仍删除。 |
| D2 | 单击锚点 | 改为**无操作**（原来会把它吸附到网格）。否则双击的第一下会先挪锚点，精确值还没输入就被破坏了。要吸附用拖动（拖动默认带网格）。 |
| D3 | 编辑什么 | Tick（数据 tick，整数）+ Value。Value 以**目标参数的真实单位**显示（`MapSpec.map(norm)`），输入后 `MapSpec.unmap` 回归一化并夹到 `-1..1`；没有接线的 clip 用 `MapSpec::UNIT`，等于直接编辑归一化值。窗口带一行范围提示（复用 `curve::axis_caption`）。 |
| D4 | 提交 | Apply / Cancel 两个按钮，Enter = Apply，Esc = Cancel。Apply 走既有 `CurveUpsert { from: Some(旧 tick), tick, value, dragging: false }` —— 一条 undo，移动语义与拖动一致。 |
| D5 | 循环 clip | Apply 时把 tick 折进周期（`tick % period`），与拖动路径同一规则；越界增长 / 邻居上限仍由命令层 `curve_upsert` 负责。 |
| D6 | 生命周期 | 焦点切走、clip 被删、泳道折叠时编辑窗关闭（校验「仍是 focused 且 clip 还在」）。 |

## 3. 接口

- `OverlayLane` 增加 `map: MapSpec`（调用方本就在为 caption 计算它，顺手带进组件）。
- `RollState` 增加 `curve_edit: Option<CurveEdit>`，`CurveEdit { clip, from, tick, value, pos }`——纯视图态，不进文档。
- 编辑窗用 `egui::Window`（`fixed_pos` 锚在锚点旁），不改既有意图集合。

## 4. 边界

- 值输入超出轴范围时夹到 `-1..1`（命令层同样 clamp，界面先夹一次避免视觉跳变）。
- 双击空白处不打开窗口（第一下已落一个新锚点，属既有语义）。
- 同 tick 已有锚点时 `CurveUpsert` 覆盖它，不新增第二个。
