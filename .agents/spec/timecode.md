# 时间码显示（tick ↔ 秒，按 tempo 曲线积分）

> ID: F-057 · 域: MODEL / UI
> 状态：已交付（2026-12-07 立项并交付，M1–M2）
> 关联：`tempo-meter.md`（U3b tempo 曲线 / `Timeline In`）、`control-tracks.md`（曲线投递窗口）、`curve-map.md`（归一化 → BPM 的 log 映射）

## 1. 问题

1. 状态栏只有 `Pos {bar}.{beat}` 和 `Uptime {:.1} s`（`ui/src/status_bar.rs:174/184`）。后者是**引擎上下文运行时间**（音频回调一直在跑空块），不是歌曲时间，对用户没有意义。
2. 没有任何「歌曲时间」读数。而且 tick → 秒在有 tempo 曲线时**不是乘法**：`Project::sec_per_tick()` 只认 base BPM，而 U3b 的 `AutoParam::Tempo` 曲线会在播放中改写 transport 的 BPM。

## 2. 关键判断：模型侧必须复刻引擎的求解顺序

`realtime/block.rs:404` 的 `evaluate_automation` 是唯一权威，显示值必须跟它同源，否则会出现「显示 1:23、听到 1:25」：

| 引擎语义 | 模型侧规则 |
| :--- | :--- |
| 每条 control 轨**最多一个**生效 clip：按文档顺序取第一个 `value_at_absolute(tick)` 非 `None` 的 | 同序扫描，命中即 `break` |
| `value_at_absolute`：`span == 0` 或 `muted` → 无值；`tick` 不在 `[start, start+span)` → 无值；有 `loop` → 取相位；无 `loop` 且越过 `length_ticks` → 无值 | 逐条照抄（含负 `source_offset` 的前导相位） |
| 多条 tempo 路由：循环按 **track 下标升序**，`tempo = Some(..)` 后被后者覆盖 | 后者胜出（`for` 里直接覆盖变量） |
| 一个都没命中 → `clear_bpm_override()` → base BPM | 回落 `metadata.tempo_bpm` |
| 归一化值经**该电缆的** map（用户改过就用 `CableDoc.map`，否则 `AutoParam::Tempo.default_map` = `log(20, 300)`） | 同左，先 `sanitized()` |

## 3. 决策

| ID | 决策 |
| :--- | :--- |
| D1 | 模型新增 `TempoMap`：`TempoMap::new(&Project)` 产出 `marks: Vec<(u32 tick, f64 seconds)>`（升序）。**只**在 tempo clip 的实际覆盖范围内细分；覆盖范围之外按 base 速率一次算完，不扫满 `MAX_ARRANGEMENT_TICKS`（98 万 tick）。 |
| D2 | 覆盖范围内每 `TEMPO_MAP_STEP = 32` tick 一个 mark（120 BPM ≈ 16.7 ms），取**中点** BPM 做矩形积分；mark 之间线性插值。定位是「显示级」精度（≪ 1 ms），不是采样级——引擎本身也是**按块取一次 BPM**，追求解析精确没有意义。 |
| D3 | `seconds_at(tick: f64) -> f64`：二分查表 + 段内线性插值，O(log n)，可每帧调用；`tick <= 0` 返回 0，超过最后一个 mark 按最后速率外推（不会 panic）。 |
| D4 | 优先级完全按 §2，不做「取所有 tempo 曲线的平均」之类的友好化——显示必须等于听到。 |
| D5 | UI：状态栏改为 `Pos {bar}.{beat} · {m:ss.mmm}`，**删掉** `Uptime`；`bar.beat` 继续走 `bar_beat_at`（拍号分段感知），不复用 tick 除法。 |
| D6 | 缓存：`GlitcherZApp` 持有 `(Arc<Project>, TempoMap)`，`Arc::ptr_eq` 变了才重建——每次编辑重建一次，不是每帧。 |
| D7 | 时间格式 `m:ss.mmm`，≥ 1 小时用 `h:mm:ss.mmm`；**不做** SMPTE 帧号（没有帧参考点时是伪精度，且 29.97 drop-frame 会引入一整类换算 bug）。 |
| D8 | 不做逆函数（秒 → tick）与按时间 seek；真需要时在 `TempoMap` 上加二分即可，接口留好但本轮不写。 |

## 4. 明确不做

- 逆函数、按时间输入 seek、时间轴标尺切「时间刻度」。
- SMPTE / drop-frame、帧率选择。
- 音频片段的时间显示（`Clip` 面板的 `Source` 行已有秒）。
- tempo 曲线之外的时钟源（外部 MIDI clock 跟随时的时间基准）。

## 5. 里程碑

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **M1** 模型 | `Project::tempo_bpm_at` + `control_clip_value_at` 复刻 + `TempoMap` + 单元测试 | — | 中 |
| **M2** 显示 | App 缓存、状态栏 `Pos bar.beat · time`、删 `Uptime`、手册 | M1 | 小 |

## 6. 验收

- **无曲线**：120 BPM 下 `seconds_at(960) == 0.5`、`seconds_at(0) == 0`；`seconds_at(3840) == 2.0`。
- **单 anchor 常量**：一条 200 BPM 的平曲线覆盖 `[0, 3840)` → `seconds_at(960) ≈ 0.3125`。
- **映射**：`MapSpec::log(20, 300)` 下 `map(-1) == 20`、`map(1) == 300`、`map(0) ≈ 77.46`。
- **多轨**：B 轨覆盖处 B 胜出；B 的 clip 结束后回落 A（不是回落 base）。
- **`muted` / 越界 / loop 相位**：muted clip 不参与；`tick` 恰好在 `start + span` 处不命中；`loop` 片段按相位取第二周期的值。
- **缓存**：同一 `Arc<Project>` 连续取两帧不重建（测试里用计数器或 `ptr_eq` 断言）。
- **UI**：状态栏不再出现 `Uptime`；`format_timecode` 覆盖 `0.0`、`59.9995`、`3600.0`、`NaN`。
- 门禁：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（沙箱外）。
