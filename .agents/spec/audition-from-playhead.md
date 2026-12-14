# Edit 视图试听从播放头开始

> ID: F-067 · 域: EDIT / IO
> 状态：M1 交付（2026-12-14）
> 关联：`edit-audition.md`（Aud series：Edit 视图的 Space = 一次性试听 clip 范围）、`transport.md` 所属的走带实现（`transport.rs`）

## 1. 问题

Edit 视图里 Space 走的是 `start_audition()`，它无条件 `seek_ticks(clip.start)` 再播，于是：

- 标尺点击（已按小节吸附，`piano_roll.rs` 的 `ruler_active` 分支）把播放头放到第 5 小节，按 Space 仍从 clip 第 1 小节开始——用户刚选的位置被丢掉。
- 想反复听同一处（比如某个和弦）只能整段从头听。

## 2. 决策

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| D1 | 起点 | 播放头落在 `[clip_start, clip_end)` 内 → **从播放头开始**；落在范围外（之前 / 之后 / 正好末端）→ 仍从 clip 起点开始。 |
| D2 | 试听范围 | 取 `[begin, clip_end)`，不是 `[clip_start, clip_end)`。一次性试听结束时引擎回到范围起点，回到用户选的位置比回到 clip 头自然。 |
| D3 | 标尺点击 | **不改**。点击 / 拖动标尺本来就按小节吸附 seek（Ctrl 释放网格），本次只是让 Space 尊重这个位置。 |
| D4 | 与播放/暂停的关系 | 试听中再按 Space 仍是暂停并清掉试听（既有行为）；再按 Space 从暂停处继续（暂停位置在范围内，命中 D1）。 |
| D5 | 范围外点击 | 播放头在 clip 之外时不要「从远处播到 clip」：直接按旧行为从 clip 起点开始，避免一次点击导致 Space 无声。 |

## 3. 接口

`transport.rs` 抽出纯函数便于测试：

```rust
/// F-067: where a one-shot audition starts. The transport position wins when
/// it lies inside the clip; anything outside falls back to the clip start.
fn audition_begin(start: u32, end: u32, position: f32) -> u32
```

`start_audition` 用它算 `begin`，`seek_ticks(begin)` + `set_audition_range(begin, end)` + `Play`，`self.audition = Some((begin, end))`。

## 4. 边界

- `end <= start`（空 clip）保持既有早退与提示。
- 播放头是 `f32` tick，按四舍五入取整后再比较与 seek。
- 试听范围改成 `[begin, end)` 后，UI 的一小节高亮随之缩短，这是有意的（它表示「这一次听的是什么」）。
