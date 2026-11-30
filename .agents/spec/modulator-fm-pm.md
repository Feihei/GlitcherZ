# F-053 · Modulator FM/PM 模式 Spec

> ID: F-053 · 域: MIX / ENGINE · 状态：定稿（2026-11-29）
> 上游：`spec/modulator.md`（F-052 Modulator 节点）、`spec/dual-audio-input.md`（Z0 双口）、`spec/effects.md`（E4 调制延迟线先例 / §6 参数框架）。

## 1. 背景

F-052 定稿时 FM / phase 被明确排除（「状态异构需另立项且先想清语义」）。用户已确认用例：给 Modulator 增加 FM 与 PM 两种调制模式。

**为什么现在可以并入**（对比 F-052 时的否决理由）：
- 参数框架余量充足：Modulator 现占 2/12 槽，加 1 个离散 `mode` 槽即 3 槽；
- FM/PM 所需状态极小（一条 4 ms 双声道延迟线 + 2 个标量积分器/DC blocker），远小于 vocoder 的 16 带 SVF 组，作为 mode 相关状态常驻可接受；
- 「音频输入做相位调制」的语义已想清：任意音频信号没有相位概念，唯一物理正确的实现是**调制延迟线**（分数延迟读出 = 相位调制；先例：flanger 的 LFO 调延迟，只是把 LFO 换成 Mod 口音频）。

## 2. 决策

| ID | 决策 |
| :--- | :--- |
| F53-D1 | **并入 Modulator，不另立节点**：新增 slot 2 `mode`（`ParamSpec::enumeration`，`["Ring/AM", "FM", "PM"]`，默认 0 = Ring/AM）。mode 0 的 DSP 与 F-052 逐样本一致（默认零回归）。 |
| F53-D2 | **PM**：延迟偏移 = `depth · SWING · mod`（Mod 口调制器直接映射延迟）。**FM**：调制器经**泄漏积分器**（one-pole，τ = 250 ms）后映射延迟，偏移 = `depth · SWING · acc · INT_NORM`，`INT_NORM = 2π·220/sr`（220 Hz 满幅正弦调制器 → 归一化驱动峰值 ≈ 1，与 depth 的摆幅语义对齐）。泄漏 τ 的权衡：250 ms ≫ 220 Hz 的 4.5 ms 周期，音频调制器几乎无衰减；意外的 DC 偏移被缓慢放掉而不是把 tap 卡死在满摆幅（clamp 在放掉期间保 RT 安全）。实施期勘误：原定的「DC blocker + 纯积分」对阶跃瞬态会积累 `1/(1−R)` 的永久偏移（无回落），被泄漏积分器取代。FM 与 PM 的可听差异由此产生：同一调制器下 FM 是其积分（相位差 90°），且调制器均值只对 FM 产生持续频偏。 |
| F53-D3 | **几何**：`SWING = 2 ms`，`base = SWING + 1 样本`（读指针恒为过去），容量 = `2·SWING + 4` 样本；偏移硬 clamp ±SWING（RT-safe，无 panic）。复用 `ModDelayLine`（flanger 的线性插值分数延迟线）。**固有 base 延迟不报 `latency_samples`**（跟随 flanger/chorus 先例——它们的中心延迟同样不报）；用户文档写明。 |
| F53-D4 | **depth 跨模式复用**：Ring/AM = 调制深度；FM/PM = 延迟摆幅比例（1 → 满摆幅 2 ms）。`mix` 干湿语义不变。 |
| F53-D5 | **mode 切换在实时线程自检**：每块开头 `advance(SLOT_MODE)`（离散块界吸附），与 `self.mode` 不同则清空延迟线 / 积分器 / DC blocker 后应用。不改 `set_param`（结构线程不碰 RT 状态）。 |
| F53-D6 | `mix = 0` 直通不变量跨模式保留（FM/PM 下延迟线照常 push 保持连续，但不写输出）。Mod 口未接线 = 调制器全零 → PM/FM 偏移恒 0 → wet = main 恒定 base 延迟（无调制效果，仅相位延迟）。 |
| F53-D7 | UI 零新增代码：mode 槽 `enumeration` + `inline_row()`（跟随 Saturation mode 先例：inline caption 自动显枚举名、Inspector 自动渲染 ComboBox、CLI/MCP `effect_slot` 词汇表自动获得 `mode` 槽）。 |

## 3. 实现面

| 层 | 文件 | 改动 |
| :--- | :--- | :--- |
| engine | `realtime/modulator.rs` | mode 槽 + `ModDelayLine` × 2 + DC blocker / 积分器状态 + 块头 mode 自检 reset + FM/PM 逐样本路径 |
| model | `model/lib.rs` | `ModulatorParams.mode`（serde default 0）/ slot 轴 / `slot_count` 3 / `slot_value` / `set_slot_value`（离散取整） |
| ui / cli / mcp | — | 零改动（表驱动自动生效） |

## 4. 测试矩阵

- PM：恒定满幅调制器 → wet = main 恒定延迟 `base + depth·SWING`（脉冲跨块位置断言，@48k = 192 全局样本）。
- FM：静音调制器 → 积分器保持零 → wet = main 恒定延迟 `base`（97 样本，@48k 全局 96）——锁 base 几何。
- FM：220 Hz 满幅正弦调制器 → 输出与「恒 base 延迟」（depth = 0 基准）不同且全程有限（调制起效；carrier 用 440 Hz 正弦——恒定输入会掩盖 tap 移动）。
- mode 切换 reset：FM/PM 跑块后切回 mode 0 → ring 数学精确恢复；ring 跑块后切 PM → 恒 base 延迟正常。
- 直通（mix = 0）、静音输入、满幅无非有限输出（FM/PM 模式）。
- model：`slot_count` 3、mode 槽往返与越界取整、旧 tag `ring_mod` 无 `mode` 字段加载 → mode 0（F-052 零回归锁扩展）。

## 5. 验收

- [x] 测试矩阵全绿；`fmt` / `clippy --workspace --all-targets -D warnings` / `test --workspace` 全绿。
- [x] mode 0 零回归（默认参数下 FM/PM 不改变既有行为，测试锁）。
- [x] 用户文档同步（`docs/manual.md` Modulator 行 + `glossary.md` 术语）。