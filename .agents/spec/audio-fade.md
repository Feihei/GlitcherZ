# Audio clip 淡入淡出与边界 declick（Audio Clip Fade）

> ID: F-056 · 域: ENGINE / EDIT / UI
> 状态：已交付（2026-12-07 立项并交付，M1–M2）
> 关联：`audio-track.md`（同轨叠加 / U6）、`audio-trim.md`（U11 播放窗口）、`control-tracks.md`（曲线自动化的能力边界）

## 1. 问题

1. **边界爆音**：`render_clip` 逐样本硬切播放窗口——`elapsed < 0 || elapsed >= len` 直接 `continue`。只要 wav 在窗口首/尾不是零样本（收紧裁剪的鼓、持续音、任意切片、DC 偏移），进出 clip 都是一次阶跃，听感就是 click。这是缺陷，不是缺功能。
2. **用户侧只能用曲线近似 fade**：`AudioTrackProcessor::set_param` 直接 `return false`（`realtime/audio_track.rs:139`），音频轨节点没有任何参数槽；`AutoParam::TrackGain` 落 `ParamId::MixerGain(ch)`（`ui/src/lib.rs:414`），所以"曲线连 volume"实际是**整轨推子自动化**，连不到单个 `AudioClip.gain`。

## 2. 关键判断：fade 是 clip 数据，不是自动化

| 维度 | 曲线自动化（现状能力） | clip fade（本 spec） |
| :--- | :--- | :--- |
| 作用对象 | 节点参数（音频轨 → 混音通道推子） | clip 自身 |
| 采样粒度 | `evaluate_automation(position_before)` 每块一次（`realtime/block.rs:287`），阶梯值 | 逐样本 |
| 边界对齐 | 与 clip 边界无关，误差最多一个块（默认缓冲几毫秒量级） | 精确到窗口首/尾样本 |
| 多 clip 同轨 | 一条曲线只能表达整轨（两个相接 clip 共用一条增益，重叠更不可能） | 每个 clip 独立 |
| 跟随编辑 | 移动 / 裁剪 / 复制 clip 后曲线失效，删 clip 留孤儿 control 轨 | 随 clip 移动、复制、删除 |
| 对象成本 | control 轨 + 自动化电缆 + 控制点 | 两个 `f64` |
| undo | 一次手势产生多对象 | 一步 |
| 编辑分辨率 | 曲线编辑器受像素限制（100 px/s 下 5 ms ≈ 0.5 px） | 拖拽手柄 + 数值框 |

由此**否决两条替代路线**：

- "只用曲线做 fade"：做不到 declick（块对齐），也做不到同轨多 clip。
- "加一个生成曲线的快捷方式"：仍继承上面全部缺陷，还要为一次拖拽造 control 轨 + 电缆，并让曲线在 clip 编辑后失配。

## 3. 决策

| ID | 决策 |
| :--- | :--- |
| D1 | **model**：`AudioClip` 增 `fade_in_s` / `fade_out_s`（`f64` 秒，`#[serde(default)]` + 零值 `skip_serializing_if`）。旧工程序列化字节不变，`PROJECT_VERSION` **不 bump**（纯加法字段，与仓库近期做法一致）。 |
| D2 | **语义相对播放窗口**：fade 从 `source_offset` 起算、到 `source_offset + source_len` 结束，不是文件绝对时间。头/尾裁剪后 fade 值不变（跟着可见窗口走），不需要迁移。 |
| D3 | **形状**：线性幅度，`in = min(1, elapsed / fade_in)`、`out = min(1, (len - elapsed) / fade_out)`，两者相乘。`fade_in + fade_out > span` 时中间到不了 1.0（自然成三角），不做额外 clamp——行为可预期，且短 clip 用长 fade 本就该有过渡。 |
| D4 | **无条件 declick**：`DECLICK_S = 0.002`（2 ms），实现为 `effective = max(fade_s, DECLICK_S)`，不新增分支。旧工程因此只在首尾 2 ms 有差异，这正是修复目标。 |
| D5 | **RT 形态**：`RtAudioClip` 增 `fade_in_s` / `fade_out_s`（原样携带用户值），`render_clip` 用 `max(fade, DECLICK_S)` 折叠 declick，倒数在循环外算一次，循环内两次比较 + 两次乘。零分配、零锁；表仍由 `headless::audio_clip_table` 在控制线程构造。字段非有限值（外部构造的 `RtAudioClip`）按 declick 处理，不 panic。 |
| D6 | **校验**：`validate` 只拒 NaN / 负值；编辑侧把 fade clamp 到 `[0, span_sec]`（面板与拖拽同一套 clamp），`source_len` 缩短后残留的超长 fade 由 D3 的乘法自然收敛。 |
| D7 | **时间轴手柄**：音频 clip 顶部两角各一个 fade 三角；命中带为 clip 顶部 8 px，且**优先于边缘 trim 抓取**（否则顶部角落永远只能裁）。拖拽水平位置 = fade 长度（`tick_delta × sec_per_tick`），`clamp [0, span_sec]`；窄 clip（宽度 < 3 × `EDGE_GRAB`）不出手柄，改用属性面板。 |
| D8 | **undo**：拖拽用 `begin_param_edit` / `commit_param_edit(key = "clip-fade")` / `end_param_edit`，与推子手势同一套合并；一次拖拽一步 undo，未改变不记录。 |
| D9 | **属性面板**：clip 面板 audio 段加 `Gain` / `Fade in` / `Fade out` 三个 `DragValue`（gain `0..=2`，fade 秒、`0..=span`）。`gain` 字段早已存在但无 UI，这次一并暴露；同样是合并手势 + 一步 undo。 |
| D10 | **验收口径**：重叠 clip 已经是逐样本相加（`render_clip` 用 `+=`），因此两个反向 fade 的 clip 重叠天然等于 crossfade，本 spec 不额外实现自动 crossfade。 |

## 4. 明确不做

- 等功率 / 自定义曲线形状的 fade（先线性；重叠 fade 的配平留后续）。
- fade 与 automation 互转、自动 crossfade 配平、多 clip 批量设 fade。
- MIDI / control clip 的 fade（它们没有音频边界；音量走曲线）。
- `PROJECT_VERSION` bump、`AudioClip` 新依赖、实时线程新增分配点。

## 5. 里程碑

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **M1** 边界 declick | `DECLICK_S` + `render_clip` 斜坡 + 阶跃抑制测试；不碰文档 / UI | — | 小 |
| **M2** 用户 fade | model 字段 + validate + `RtAudioClip` + 表构造 + 时间轴手柄 + 属性面板 + 手册 | M1 | 中 |

## 6. 验收

- **M1**：`declick_suppresses_edge_step`——窗口起点落在正弦峰值时，首样本相对峰值不超过 2 ms 斜坡的比例，且相邻样本最大跳变低于阈值（对比：关掉 declick 的同一输入跳变接近峰值）。
- **M2**：
  - `fade_in_is_linear_in_seconds` / `fade_out_is_linear_in_seconds`（采样点按 `t / fade` 递增 / 递减）；
  - `fades_clamp_at_window_length`（fade ≥ span 时全程斜坡，不越界、不 panic）；
  - `AudioClip` RON 往返：零值不写、缺字段的旧文档加载后 `fade_* = 0`；
  - `validate` 拒 NaN / 负值；
  - 时间轴：手柄拖拽改的是秒、`span` 随之不动（只有窗口决定 tick 宽度），一次拖拽一步 undo。
- 旧工程（无 fade）仅首尾 2 ms 与历史渲染不同；实时与离线共用 `render_clip`，导出必然一致。
- 门禁：每里程碑独立 commit；`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全绿（沙箱外）。
