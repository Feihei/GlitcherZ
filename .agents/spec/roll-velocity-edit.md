# 钢琴卷帘力度编辑：滚轮 / 单击 / 轨迹刷

> ID: F-066 · 域: EDIT / UI
> 状态：M1 交付（2026-12-14）
> 关联：`roll-multiclip.md`（F-029：力度泳道本体与 `velocity_target` 命中）、`editing-model.md`（D-velocity：力度泳道独立手势，不进状态机）

## 1. 问题

力度泳道目前只有一条交互路径：按住左键拖动，**选区非空时把每个选中音符设成同一个高度**（`piano_roll.rs` 旧 drag 分支），无选区时才按 `velocity_target` 刷鼠标下的 bar。结果：

| 诉求 | 现状 | 缺口 |
| :--- | :--- | :--- |
| 框选后整体抬/降力度（保留相对大小） | 无入口 | 需要相对调整，不是绝对值覆盖 |
| 单击一次把选中音符统一到某个力度 | 按下即全量覆盖，但拖动时也走同一条路径 | 单击与拖动语义混在一起 |
| 沿轨迹逐个刷力度 | 选区非空时被「全部跟随指针」取代 | 选区反而让刷子失效 |

## 2. 决策

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| D1 | 滚轮的力度语义 | **相对增减**（`add`），不是绝对覆盖：选中音符各自 `+delta`，相对大小关系在 `clamp(1,127)` 之前保持不变。鼠标向上 = 增大。 |
| D2 | 滚轮步长 | 每 40 点滚轮行程（原生一格）计一步，每步 ±5。行程用累积器 `velocity_wheel_accum` 跨帧结算，因为 egui 的 `smooth_scroll_delta` 会把一格拆到多帧。 |
| D3 | 滚轮作用于谁 | 选区非空 → 选区全部；否则 → 指针下的 bar（`velocity_target`）。两侧都没有目标则不产生意图。 |
| D4 | 单击 | **绝对统一**：选区非空 → 全部选中设成点击高度；否则设指针下的 bar。与滚轮的相对语义分开。 |
| D5 | 拖动 | **轨迹刷**：只改本帧扫过区间内的 bar，不碰未扫过的。选区非空时只刷选中的那些；无选区时刷区间内全部。快速拖动跨过的 bar 由 `[上一帧 x, 本帧 x]` 区间补齐。 |
| D6 | 单击 / 拖动的区分 | 力度条改 `Sense::click_and_drag()`：释放且位移 < `max_click_dist` → `clicked()`；超过阈值 → `drag_started` / `dragged`。两者互斥。 |
| D7 | 滚动与导航的冲突 | 只读**力度条 hover** 时的滚轮；音符区滚轮仍是滚视图（与 LMMS 一致，用户 2026-12-14 裁定）。`Shift+wheel` 被 egui 转成水平滚动（y 归零）、`Ctrl+wheel` 被转成缩放（`smooth_scroll_delta` 归零），两者天然不会误入力度分支。 |
| D8 | 撤销粒度 | 一次手势 = 一步 undo：手势序号进合并键（`roll-vel:{track}:{clip}:{gesture}`、`roll-vel-wheel:{track}:{clip}:{gesture}`），滚轮以「连续有滚动帧」为一个 burst。 |
| D9 | 命令层 | **不改**。`midi.change_velocity` 已支持 `indices` + `add`（相对）与 `set_each`（绝对），UI 只负责把意图翻成这两组参数。 |

## 3. 接口

新增/修改的 `RollIntent`：

```rust
/// F-066: relative velocity change (the velocity lane's wheel). `delta` is
/// added per index; the command clamps to 1..=127, so the selection's spread
/// survives until it hits a bound.
AdjustVelocities { indices: Vec<usize>, delta: i64, gesture: u64 },

/// F-066: absolute per-note values (click / brush). One gesture = one undo.
SetVelocities { updates: Vec<(usize, u8)>, gesture: u64 },
```

新增状态（`RollState`，均为视图态，不进文档）：`velocity_wheel_accum: f32`、`velocity_wheel_live: bool`、`velocity_brush: Option<f32>`、`velocity_seq: u64`。

## 4. 边界

- 力度硬界 `1..=127` 由命令层 `clamp` 保证；滚轮在边界处静默停住（相对关系被压缩是边界语义，不是 bug）。
- 和弦共用同一 x：`velocity_target` 取排序后第一个；轨迹刷逐个覆盖，同一 x 的多个 bar 都会刷到。
- 触控板两指滚动走 `smooth_scroll_delta.y`（Point 单位、无平滑延迟），累积器同样适用。
- 拖动被中断（指针在别的窗口释放）：`!pointer.any_down()` 时清 `velocity_brush`，与既有 drag 清理同帧。
- 无选区且指针不在任何 bar 上：拖动不产生意图（不会「画空」）。
