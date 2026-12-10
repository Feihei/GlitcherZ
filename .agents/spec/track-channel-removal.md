# 任意轨道 / 通道删除

> ID: F-063 · 域: EDIT / MIX / UI
> 状态：交付（2026-12-10）
> 关联：`timeline.md`（reorder）、`control-tracks.md`（D20/U4c）、`mixer-map.md` 相关的 P5f D15/D21

## 1. 问题

删除入口只有「删每类最后一个」：

- timeline 工具栏的 `- MIDI` / `- Audio` 只删最后一轨，轨道头没有任何删除入口；中间的轨删不掉（`remove_last_midi_track` 注释里明确写着「中间轨删除……随 T3 编曲视图一起做」，一直没做）。
- `- Curve` 虽然删的是选中轨，但实现只 `control_tracks.remove(index)`——后方轨在文档里前移后，引擎侧的 route / clip 表槽位没有跟着重编号，且未走 `apply_document` 重建。
- mixer 的 `- Ch` 只删最后一个通道；想删中间某个空通道做不到（`mixer_remove_channel` 硬编码 `last = inputs - 1`）。

## 2. 决策

| ID | 问题 | 结论 |
| :--- | :--- | :--- |
| D1 | 删除中间轨道的引擎一致性 | **复用 reorder 的机制**：文档重排（删项 + 后方索引前移）后调 `apply_document()` 全量重建——undo/redo 本来就走这条路，节点、连线、轨道寻址表、活跃轨数全部按文档归位，不新增引擎 API。 |
| D2 | 后方索引的重编号范围 | MIDI 轨：轨成员节点 `track` 字段（Instrument / Effect / ChannelStrip；Mixer / Keyboard / Feedback 是 patch 分组，不动，同 reorder 的排除）+ `MidiTrack(t)` 出线。音频轨：`NodeDoc::AudioTrack.track` + `TrackIn{Audio}` 录音输入。控制轨：`AutoTrack(t)` 出线 + `TrackIn{Curve}` 输入。mixer 通道：`MixerChannel { channel }` 自动化线。 |
| D3 | sequencer clip 表 | `apply_document` **不**重推 MIDI clip 表（引擎表按轨经结构队列逐轨替换）——删除 / 重排 MIDI 轨后必须逐轨补发 `send_track_clips`；控制轨同理补发 `send_control_clips`（reorder_control_track 既有做法）。**顺带修复**：`reorder_midi_track` 原先漏了这步，重排后引擎仍按旧顺序发声。 |
| D4 | mixer 通道删除 | `mixer_remove_channel(mixer_doc, index)`：占用检查按 `index`；自动化线 `channel == index` 删除、`> index` 重编号；被删通道驱动的控制轨 `clear_auto_route`；引擎走 `apply_document()` 重建（音频连线落位 + 通道参数随文档）。原 remove-last 语义收敛为 `mixer_remove_last_channel` 委托。 |
| D5 | UI 入口 | timeline 轨道头名字格右侧加一个小 `×`（与名字格共享 HEADER_WIDTH 足迹，列宽不变；重命名编辑态不显示）→ 新 action `TimelineAction::RemoveTrack { lane, track }`。mixer 每个通道条 S/M 旁加 `×`（`inputs` 到最小通道数时删除入口照常可点，真正删除时拒绝并提示）。**旧的 remove-last / remove-selected 入口整体移除**（用户拍板 2026-12-10）：timeline 工具栏 `- MIDI` / `- Curve` / `- Audio`、mixer 面板 `- Ch`、patch 时间轴节点的 `- MIDI` / `- Curve` / `- Audio` 与 mixer 节点的 `- Slot` 都删掉，`+` 按钮保留——删除只发生在「东西自己身上」，工具栏不再有按索引猜目标的删除。 |
| D6 | 应用层索引 | 选中轨 / 编辑目标（roll context）/ 时间轴选择 / `edit_selection` 快照跟随：落在被删轨上的成员丢弃（整段编辑目标有被删轨成员则 `edit_clip = None`），后方索引前移——与 reorder 的 remap 同构。 |
| D7 | undo | 全部一步 undo；文档拓扑变化，undo/redo 经 `sync_engine` 走 `apply_document` 重建，无需额外路径。 |

## 3. 触点

| 层 | 文件 | 内容 |
| :--- | :--- | :--- |
| ui | `mixer_panel.rs` | `remove_midi_track(index)` / `remove_audio_track(index)`（remove-last 改为委托）；`mixer_remove_channel(mixer_doc, index)` + `mixer_remove_last_channel`；通道条 `×`；`reorder_midi_track` 补发 MIDI clip 表 |
| ui | `editing.rs` | `remove_control_track_at(index)`（重建路径 + 重编号），`remove_control_track` 改为选中委托 |
| ui | `timeline.rs` | `TimelineAction::RemoveTrack`、轨道头 `×` 按钮 |
| ui | `timeline_ops.rs` | `RemoveTrack` 分发 |
| ui | `patch_ops.rs` | `RemoveMixerSlot` 走 `mixer_remove_last_channel` |

## 4. 验收

- 三种轨的中间任意一轨可删：文档轨表、节点归属、连线、引擎发声、时间轴选择全部正确，一步 undo 可还原。
- mixer 中间的空通道可删，后方通道的自动线与增益/声像等参数随重编号生效；占用（有音频线）与低于最小通道数时拒绝并提示。
- 删除 / 重排 MIDI 轨后播放内容与轨道顺序一致（D3 的回归项）。
