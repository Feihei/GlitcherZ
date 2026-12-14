# 自动化在 seek / stop 后的归位

> ID: F-069 · 域: ENGINE / EDIT / UI
> 状态：M1 交付（2026-12-14）
> 关联：`curve-map.md`（归一化值 + `MapSpec`）、`editing-model.md` / F-049（曲线泳道）。U3b D3 已为**速度**定下同一原则：曲线空隙回到基础 BPM，而不是冻结在最后一个值。

## 1. 问题

自动化只在**播放中**求值（`block.rs` 的 `evaluate_automation` 由 `is_playing()` 把关），而 seek / stop 都不重算。于是：

- 播到结尾（比如音量曲线已降到 0）→ `Home` 回开头：播放头到了 0，但通道增益仍是 0，要等下一次 Play 的第一个 block 才恢复。
- 曲线 clip 不覆盖的位置（clip 之间的空隙）：参数**冻结**在最后一次投递值，而不是回到用户手调的值。这跟速度通道的行为（空隙回落基础 BPM）不一致。

用户心智：`Home` / 点标尺 / 停止之后，自动化应该在**新位置**上「归位」，停着的界面读数也该是那个位置的值。

## 2. 决策

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| D1 | 何时求值 | **Seek 与 Stop 命令处理里各求值一次**（在 `sequencer.seek/stop` 之后），不再只靠播放中的每 block 求值。Pause 不改位置，不重算。 |
| D2 | 新位置有曲线覆盖 | 立即投递该位置的曲线值（等于「跳过去」）。`Home` → tick 0 的曲线值，而不是结尾值。 |
| D3 | 新位置**没有**曲线覆盖 | 回到该目标参数的**手调值**（最后一次非自动化写入），而不是冻结。与 U3b D3 的速度语义对齐。 |
| D4 | 手调值从哪来 | `RtGraph` 记录每条自动化路由的「基准值」，在 `node_set_param`（UI / 文档同步的节点寻址写入）时捕获。只收 `AutoDest::Param`；CC / PitchBend 是绝对事件、无「基准」概念，排除。 |
| D5 | 路由改指向 | 结构更新换 plan 时，比较新旧 `auto_routes[index]`；变了就作废该路由的基准值，避免把旧目标的基准写到新目标上。 |
| D6 | 播放中的空隙 | 同一套逻辑每 block 生效：无曲线覆盖 → 回基准。用 `auto_gap` 标记「已回位」，只在进入空隙的那一次写，避免每 block 重复 `set_param`。 |
| D7 | 速度 | **不改**。`clear_bpm_override` 已保证空隙回到基础 BPM。 |
| D8 | UI | **不改**。界面照旧读文档参数；归位只动引擎侧运行时值。 |

## 3. 接口

```rust
// graph.rs (RtGraph)
auto_base:     [f32; MAX_AUTO_TRACKS],
auto_base_set: [bool; MAX_AUTO_TRACKS],
auto_gap:      [bool; MAX_AUTO_TRACKS],

pub fn auto_restore(&mut self, auto_index: usize);
```

`node_set_param` 命中某条 `Param` 路由时更新 `auto_base`；`auto_deliver` 清除 `auto_gap`；`apply_update` 换 plan 时按路由变化作废基准。

`block.rs`：`evaluate_automation` 增加 `covered[]`，投递完对未覆盖的路由调用 `auto_restore`；`SequencerCommand::{Seek, Stop}` 分支末尾各调一次 `evaluate_automation(position)`。

同时把 block 边界的两个队列 drain 顺序调成**结构更新先、命令后**：同一批里 `SetNodeParam` 常常是给刚装好的拓扑写的（加载工程时尤其如此），命令先行会让它落在旧 plan 上——参数丢失，基准也捕不到。

## 4. 边界

- 基准值未捕获（参数从未被节点寻址写入，且等于引擎默认）：不写，保持冻结 —— 宁可不动作，也不写一个猜的值。
- `NO_EDGE` / `TIMELINE_IN` 目标不参与回位。
- 回位是运行时参数写入，不进文档、不进 undo。
- 每次换 plan 只做 16 次比较，`auto_restore` 每空隙一次，实时预算可忽略。
