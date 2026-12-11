# clip 窗口跟随的软上限

> ID: F-061 · 域: EDIT / PROJ / UI
> 状态：M1–M3 交付（2026-12-09）
> 关联：`clip-data-instances.md`（F-041：D36 / D37 / D39 / D41 / D42 由本篇收敛）、`timeline.md`、`roll-multiclip.md`、`clipboard.md`（F-040）

## 1. 问题

F-041 M10 把 clip 拆成「共享 data + 私有窗口」之后，右界上还留着四套互不相容的规则，实测表现为「内容只能挪到第二小节末端，但画音符能继续往右，时间轴上什么都看不出来」。

| 路径 | 现状 | 证据 |
| :--- | :--- | :--- |
| 画音符 / 音符尾拉伸（T） | 无上限，写时增长 data + 窗口 | `piano_roll.rs` `draw_end`、`grow_midi_data_to_notes` |
| 移动（G / 拖 / 方向键）/ 缩放（S） | 卡 `loop_ticks = max(data.length, 窗口末端)` → 自指棘轮 | `piano_roll.rs:1618`、`:4316` `clamped_move_deltas`、`:4247` `scale_max_k` |
| 粘贴（Ctrl+V） | 不增长、不推送引擎、不夹上限 | `editing.rs:739-776`（`:802` 早退，跳过 `:1074` 的 sync） |
| 窗口增长 | 无条件 `span = 上取整(内容末端) − offset`，不看邻居、不看 `window_follow` | `command/lib.rs:702-707`；`window_follow` 全仓只写不读 |

另外三处副作用：

- 增长即 COW，且 **COW 发生在写入之后** —— 共享 data 先被写脏，再被拆开引用（tile 的「改一处全变」在第一次向右生长时静默失效）。
- `loop_ticks` 同时充当绘制裁剪线（`piano_roll.rs:2667`）：`data.length` 之外的音符**不画**，但仍能被命中（`note_at` 不裁）→ 看不见却可选。
- 时间轴只在「窗口切进内容」时画锯齿（`timeline.rs:5347`），而自动跟随恰好把窗口推到内容之后，于是被编辑的那份永远没有锯齿；相邻 tile 又按索引顺序覆盖绘制，伸出去的部分被邻居挡住。

## 2. 决策

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| D1 | 内容能不能自由写 | **能**。data 是 pattern，不对编辑设界（编排上限除外）。窗口不再是编辑边界。 |
| D2 | 上限从哪来 | **结构**：`window_cap(track, clip) = 同轨下一个 clip 的 start − 本 clip 的 start + source_offset`（数据坐标）；右邻居不存在 → 无界。按邻居算，不按内容算，棘轮因此消失。 |
| D3 | 隐式跟随（内容写入触发的窗口变化） | 只在 `window_follow == true` 时发生。`span = clamp(上取整小节(内容末端) − offset, 1, cap)`；撞上限即停，**不产生重叠**。2026-12-11 补充：follow=false 但窗口仍覆盖**全部**内容（`offset + span >= length_ticks`）时，这个标志已无东西可裁——视为陈旧（拖边回弹到原尺寸、导入 clip、被 cap 取消的 resize），隐式写入**重开 follow** 并长大；窗口真的短于内容（手裁）时照旧保持尺寸。 |
| D4 | 显式动作 | T / 拖边 / `clip.fit_window` 不受邻居上限约束 —— 允许刻意重叠（尾音探入下一小节、弱起）。`clip.fit_window` 把 `window_follow` 设回 true（D31 生效，D37 的「fit 不改 follow」废除）。 |
| D5 | 共享 data 的扩展传播 | data 变长只影响内容；**其余 clip 的窗口不动**（按原界裁剪）。理由：窗口批量联动不可局域预测，N 份 tile 各自可能撞上不同邻居。已经是「窗口超出数据」的 clip 会自动开始播放新增内容，这是既定语义，不算例外。 |
| D6 | 增长要不要 COW | **不要**。`length_ticks` 是内容元数据，所有引用者共享；窗口私有。COW 只在用户显式 Unlink 时发生。 |
| D7 | 内容比窗口长时卷帘怎么画 | 窗口外音符**照画但降透明**（恢复 D6/D30 的承诺），并画窗口边界；不再按 `loop_ticks` 剔除。 |
| D8 | 粘贴 | 新增 `midi.notes_paste`，走命令层 → 自动获得写时增长、`sync_midi_data_of`、一步 undo。 |
| D9 | 时间轴反馈 | 同轨两 clip 区间相交 → 斜纹重叠带（显式重叠的双份发声必须看得见）。内容比窗口长不加徽章：右缘锯齿（`timeline.rs` `draw_content_extent`）在 cap 生效后自然出现，且只出现在真正被切的那一份上，比一个额外的数字更准。 |
| D10 | 与 F-041 的关系 | 修订 D36（「先 T 右扩才能写」作废：内容永远可写）、D39（「写入不自动扩窗口」作废：跟随开启时扩，但受 cap）、D41（扩窗口加邻居上限与 follow 闸门）、D42（ghost 左缘不再当写界，含单 clip 打开的邻居）；D31 重新生效。 |
| D11 | 写入被截断时的提示 | 状态栏提示（2026-12-10 追加，用户实测发现被裁窗口静默截断写入）。写入后首次出现「内容越过窗口」时：follow=false → 「内容超出被裁窗口，按 F 贴合并重开跟随」；follow=true 仍短 → 「窗口停在邻居左缘，拖右缘可刻意重叠」。只在**进入截断状态的那一次写入**触发（transition），已被裁的 clip 后续写入不再重复提示——降透明音符与锯齿负责持续可见性。 |
| D12 | cap 只挡增长、不放缩 | 窗口被显式动作推到邻居左缘右侧（刻意重叠）之后，后续隐式写入不得把 `span` 拉回 cap：上限参与的是 `min(cap, 内容需求)` 且**不低于当前 span**（2026-12-11 追加，原先的 `min(cap)` 会让深层写入把重叠窗口缩回邻居左缘）。 |

## 3. 公式

```
cap      = next_clip_start(track, clip) − clip.start + clip.source_offset   // None = ∞
content  = max(note.start + note.length)                                   // 全 data
if window_follow && content > 0:
    span = min(max(ceil_bar(content) − offset, bar), cap).max(1)
```

`cap` 小于一小节时 `min` 优先（半小节空隙就长到半小节）。`content == 0`（内容被删空）时 `data.length_ticks = 1`，窗口按 1 小节处理。

## 4. 接入面

| 层 | 位置 | 改动 |
| :--- | :--- | :--- |
| model | `lib.rs` `Project` | 新增 `next_midi_clip_start` / `next_curve_clip_start`（同轨、严格大于本 clip 的 start 的最小值） |
| command | `lib.rs` `grow_midi_data_to_notes` | 去 COW、读 `window_follow`、按 `cap` 夹住 span |
| command | `clip.rs` `fit_window` | 右缘改用**全 data** 的末 note-off（可恢复被裁掉的尾巴）；去 COW；置 `window_follow = true` |
| command | `midi.rs` | 新增 `midi.notes_paste {track, clip, notes: [{start,length,note,velocity?,channel?}]} → {indices}` |
| ui | `editing.rs` `paste_roll_notes` | 改走 `midi.notes_paste`（保留剪贴板与锚点换算） |
| ui | `piano_roll.rs` | 删 `loop_ticks` 的移动 / 缩放 clamp 与 `ghost_floor`；窗口外音符降透明而非剔除；画窗口边界与「内容超出窗口」提示 |
| ui | `timeline_ops.rs` `curve_growth` | 同样按 `cap` 夹窗口（控制 clip 的 anchor 写入） |
| ui | `timeline.rs` | 同轨重叠斜纹带（`blocks` 收集 + 两两求交） |
| ui | `status_bar.rs` + `lib.rs` `execute` / `execute_merged` | 写入后首次越过窗口 → 状态栏提示（D11） |

## 5. 验收

1. `tile N` 后在中段 clip 卷帘写到第 2 小节：`data.length` 增长、`refs` 不变（仍 N）、中段 clip 的 span 停在本槽（被邻居 cap）、其余 clip 的 span 不变、**没有产生重叠**。
2. 同样的写入落在**最后一个** clip（无右邻居）：span 增长到内容末端。
3. 手动裁剪（`T` / 拖边，follow=false）后再写内容：span 一格不动。
4. `F`：窗口回到内容边界并把 follow 设回 true；右缘可越过邻居（显式重叠）。
5. `T` 拖过邻居：允许，且时间轴出现重叠带。
6. 卷帘粘贴到第 3 小节：音符可见（窗口外降透明）、可发声、一步 undo、返回的索引被选中。
7. 中段 clip 的 `G` 不再撞自指棘轮：拖到当前窗口之外仍成立，窗口被 cap 住，内容留在 data 里。
8. 共享 data 在任意次内容编辑后 `refs` 仍等于原引用数（除非显式 Unlink）。

## 6. 测试

- model：`next_clip_start` 的严格大于、同 start、跨轨不串。
- command：cap 生效（中段 tile）/ 无邻居（末段）/ follow=false 不动 / 空内容；`fit_window` 恢复被裁尾巴且置 follow；`midi.notes_paste` 追加 + 排序 + 返回索引 + 触发增长；`grow` 不 COW（refs 不变）。
- ui：`clamped_move` 不再夹右缘（改写 `clamped_move_keeps_notes_inside_the_clip_and_pitch_range`）；paste 走命令后 `sync` 被调用。

## 7. 不做

- 精确恢复「裁剪前的窗口」（`untrimmed` 字段）——内容派生的 `F` 已覆盖尾音 / 弱起两个场景。
- ripple 编辑（增长时把邻居依次右推）。
- 按 repeat override、音频窗口（音频仍走 F-048/F-056 的秒级窗口）。
