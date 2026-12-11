# patch 里的逐轨 / 逐通道删除

> ID: F-065 · 域: PATCH / EDIT / MIX / UI
> 状态：交付（2026-12-11）
> 关联：`track-channel-removal.md`（F-063 D5「删除只留在东西自己身上」）、`timeline.md`、`node-graph.md`（端口与行布局）

## 1. 问题

F-063 把删除入口统一成「东西自己身上的 `×`」：timeline 每个轨道头的名字格右侧有 `×`，mixer 每条通道条的 S/M 旁边有 `×`。patch 里的 **Timeline 节点**和 **Mixer 节点**是这两批对象的另一半表现形式——它们的每一行就是一个轨道 / 一个通道（outlet / inlet + 实时名字），但行上没有删除入口：想在 patch 里删掉第 3 条 MIDI 轨或第 2 个通道，只能切回时间轴 / 混音器。

patch 与它们共享同一份文档，所以「删除只留在东西自己身上」在这里同样成立：Timeline 盒子的每一行、Mixer 盒子的每一行，各自带自己的 `×`。

**这不是「删节点」**：patch 上的乐器 / 效果 / 混音器盒子本身没有删除徽章——那会与「删一条轨」混淆，且 `Del` 已经覆盖节点删除。

## 2. 决策

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| D1 | 入口粒度 | **一行一个 `×`**：Timeline 节点每个 outlet 行一个（删该轨），Mixer 节点每个 inlet 行一个（删该通道）。节点级删除不新增入口。 |
| D2 | Timeline 行的位置 | **该行最左端**，距盒左边缘 `ROW_DELETE_GAP`，所有行的 `×` 排成一列：`[×] … [轨名] ●`。与 caption 之间隔着整段空白（caption 右对齐贴端口点），因此永不压文字、也永不压端口点（端口仍是拉线锚点）。 |
| D3 | Mixer 行的位置 | 通道条**最右端**：`[fader rail] [M] [S] [×]`。`×` 收尾整行（与混音器通道条从左到右的读法一致：推子、S、M、删除），fader 取左侧剩余宽度（`ChannelStripCells` 的 `delete` 单元由 `strip.right()` 反推，`solo` / `mute` 依次左移）。 |
| D4 | 复用删除路径 | 不新增删除实现：Timeline 行发 `PatchAction::RemoveTrack { kind, index }` → `remove_midi_track` / `remove_control_track_at` / `remove_audio_track`（F-063 的三个按索引入口）；Mixer 行发 `PatchAction::RemoveMixerChannel { node, channel }` → `mixer_remove_channel`。文档重排、引擎 `apply_document` 重建、sequencer clip 表补发、undo 全部沿用。 |
| D5 | 被拒的情况 | Mixer 通道上有音频线、或通道数已到下限时 `mixer_remove_channel` 拒绝并写状态栏——徽章不自己判，避免两处规则漂移（hover 提示已写明这两个前提）。 |
| D6 | 缩放门槛 | Timeline 行的 `×` 与 caption 同档（`PORT_NAME_MIN_ZOOM`，0.6）；Mixer 行的 `×` 随通道条一起出现（通道条现有的 `INLINE_MIN_ZOOM` 门槛）。 |
| D7 | 视觉与确认 | 常驻中性灰底，hover 转危险红；不加确认弹窗，与另外两处 `×` 一致（一步 undo）。 |
| D8 | 命中层级 | 徽章在画布之后 `ui.interact`，press 落在徽章上即删行，不启动节点拖动——与键盘静音徽章、fader rail 同一套分层。 |

## 3. 触点

| 层 | 文件 | 内容 |
| :--- | :--- | :--- |
| ui | `patch.rs` | `ROW_DELETE_GAP`、`title_badge_size`、`timeline_row_delete_rect`、`row_delete_chip`；`ChannelStripCells::delete`（由 `strip.right()` 反推，`solo` / `mute` 依次左移）；Timeline 逐行绘制 pass；Mixer strip 内绘制 `×`；`PatchAction::RemoveTrack` / `RemoveMixerChannel` |
| ui | `patch_ops.rs` | 两个 action 分发到既有的 `remove_*` / `mixer_remove_channel` |

## 4. 验收

- patch 的 Timeline 节点每行一个 `×`，点它删掉那一轨（MIDI / 曲线 / 音频各自正确），时间轴、混音器、引擎发声、选择集全部跟随，一步 `Ctrl+Z` 可还原。
- patch 的 Mixer 节点每行一个 `×`，点它删掉那个通道；通道上有线或到下限时被拒并提示；后方通道的自动化线与参数随重编号生效。
- 任何 `×` 都不遮挡 caption 文字、端口点或 fader；fader 在最小缩放仍可拖。
- 节点本身（乐器 / 效果 / 混音器盒子）没有删除徽章。
- 几何测试：`timeline_row_delete_clears_the_caption_and_the_port`、`channel_strip_leaves_room_for_the_delete_chip`、`mixer_channel_strips_clear_the_ports_at_any_zoom`（含 `delete` 单元）。
