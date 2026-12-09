# GlitcherZ v0.1.0-preview.2

第二个公开预览版。自 `v0.1.0-preview.1`（2026-11-09）以来共 168 个提交，覆盖 F-041–F-060。
这是**功能量最大**的一次预览：编排编辑、Patch 与音色、导出与外部设备三条线都有成型的改动。

> 仍是不带自动更新的手动预览版；工程格式升到 v14，preview.1 的工程能直接打开。

## 编排与编辑

- **clip 与数据分离（F-041）**：同一轨的多个 clip 可以共享同一份 MIDI / 曲线数据，改一处全改；
  loop 从隐式变成显式周期；`tile` 是一次性平铺；单轨上限提到 128 个片段。
- **吸附三档（F-045）**：`Bar` / `Beat` / `Step`，边缘会磁性吸附到音符头尾与曲线锚点；
  拖动时按 `Ctrl` 临时关掉吸附；`G` / `T` / `Shift+T` 的步进跟随档位。
- **数据分栏（F-046）**：时间轴下方多了 `Data` 面板，可重命名数据块、跳到引用它的 clip、
  `Purge Unused`；Inspector 不再挤 clip 区，clip 改用右键菜单（Mute / Group / Link / Unlink / Delete）。
- **时间轴缩放（F-047）**：滚轮缩放、`-` / `=` 键，工具栏的小按钮删掉了。
- **Editor（F-048 / F-049）**：独立标尺与播放头、`Play` / `Space` 试听当前 clip、
  曲线焦点并入钢琴卷帘（非焦点淡显，曲线写时增长）。
- **拍号变化**：可在标尺上编辑，音序器与 SMF 导出全程跟随分段拍号。

## Patch 与音色

- **Modulator（F-052 / F-053）**：Ring 与 AM 合并成一个节点，`depth` 连续覆盖两端；
  同一节点新增 FM / PM 模式（泄漏积分器，τ 250 ms），`mode` 三档直接在节点上切。
- **内联选项按钮（F-054）**：enum 渲染成一排按钮、bool 渲染成 `Off` / `On`，不用再开 Inspector。
- **Patch 预设（F-055）**：`.glzpatch` 片段格式。单节点预设**原位应用**，保留节点 id、连线与自动化终点；
  多节点片段整体实例化；`Presets ▸` 菜单读 `presets/patch/`，另有重命名 / 删除 / 覆盖确认；
  选中一根音频线时可直接把片段插进线里。
- **波表导入（F-043）**：单周期 WAV 可作为 Wavetable 音源的第 5 帧。
- 内置合成器加**白噪声**波形。
- **录音延迟自动补偿**：按输入缓冲 + 输出缓冲 + 目标音频轨内置效果链 PDC 自动前移，手动 `Latency offset` 仍可微调。

## 导出与外部设备

- **FLAC 导出（F-059）**：16 / 24-bit，WAV / FLAC 由扩展名决定；离线导出可选 44.1 / 48 / 88.2 / 96 kHz，不需要对应采样率的声卡。
- **每轨 MIDI 输出（F-058）**：`MIDI ▸ Output…` 给每条 MIDI 轨绑硬件端口，发该轨写下的音符与 CC；
  可勾 `Send clock (24 ppqn) + start / stop`；`All Notes Off` 手动清挂音。绑定随工程保存。
- **工程信任（F-042）**：打开工程时审计目录外的媒体 / SF2 / 波表 / 插件，默认只认工程内部；
  GUI 弹确认框，`File ▸ Allow External Files…` 可补授权，CLI / MCP 用 `--trust-project` 显式放行。
- **命令行与 MCP**：`--commands` / `--ops` / `--do` / `--mcp`，命令表补了 `clip.add`、稳定的节点参数名、
  音色与内置效果槽读写——现在可以用脚本或 AI 从零搭一首。

## 界面与平台

- 状态栏显示**歌曲时间**：`Pos 1.1 · 0:00.000`（按 tempo 曲线积分，取代没有意义的 `Uptime`）。
- **macOS**：命令键统一为 `Cmd`（`Ctrl+字母` 不再误弹音）、触控板捏合缩放、插件默认目录补齐（F-050）；
  发布包带 `.app`（F-051）。
- **容量（F-060）**：32 条 MIDI 轨 / 16 条音频轨、单轨 128 个片段、编曲 1024 小节、
  曲线 512 个锚点、128 个节点 / 512 根接线、每轨 64 个待释放长音。

## 升级注意

- 工程格式 **v14**。preview.1 及更早的工程能直接打开（v11→v12 / v12→v13 / v13→v14 都有迁移），
  但 **preview.1 读不了 preview.2 存的工程**——升级后建议先另存一份。
- `ring_mod` 节点名保留为别名，旧工程里的 Ring Mod 会读成 Modulator 的 Ring/AM 模式。
- 首次启动按键盘就该出声（默认工程已把 `Keyboard In` 接到 `T1`）；
  录音需要先在 Patch 里把输入接到轨道，否则按 `R` 只会提示 `no input`。

## 已知限制

- **macOS 未 notarize**，首次启动走 System Settings → Privacy & Security → Open Anyway（只需一次）。
- **Windows 发布包只有 WASAPI**（没编 ASIO feature）；要更低延迟需自己装 ASIO SDK 后本地编译。
- 插件延迟补偿上限 16384 帧（48 kHz 下约 341 ms），更长的延迟会被截断；per-node 按需分配排在下一版。
- MIDI 输出只发「该轨写了什么」，不含琶音器 / LFO 等乐器侧事件，也不发 MTC；离线导出不发 MIDI。
- 没有自动更新，新版本手动下载覆盖即可（工程与预设不受影响）。

## 校验

每个归档的哈希在同页的 `sha256sums.txt` 里：

```bash
sha256sum -c sha256sums.txt        # Windows: Get-FileHash
```

## 反馈时请带上

1. 平台与版本（窗口标题 / `glitcherz --version` 不需要截图，写清楚系统即可）；
2. 音频设备型号与后端（WASAPI / CoreAudio / ALSA），以及 `Edit ▸ Preferences…` 里的 buffer；
3. 出问题的 `.glz`（有外部素材的话先 `File ▸ Collect Media Files…` 收进 `.media/`）；
4. 崩溃时的 `RUST_BACKTRACE=1` 输出，或自动保存恢复后的现场。

## 质量门禁

| 检查 | 命令 | 结果 |
| :--- | :--- | :--- |
| 格式 | `cargo fmt --all -- --check` | 通过 |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| 测试 | `cargo test --workspace` | 通过：705 passed / 0 failed（先 `cargo build --workspace`，插件 fixture 要在 `target/debug`） |
| 冒烟 | 启动 → 键盘出声 → 录音 → 导出 WAV / FLAC → 重开工程 → 自动保存恢复 | 发布前手工过一遍 |
