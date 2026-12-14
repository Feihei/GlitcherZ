# AGENTS.md — GlitcherZ

> 本文件是**索引与硬规范**。架构约定、实现细节、计划分别见 `.agents/` 下文档；动代码前先读对应文档。

## 项目简介

**GlitcherZ** 是一个使用 Rust 开发的跨平台（Windows / macOS / Linux）桌面数字音频工作站（DAW），参考 LMMS 的工作流，包含：

- 内置音源合成器（含 Modal / Pluck / Organ / Wavetable / SF2 / 鼓机 / 采样播放器）
- 内置效果器（EQ、压缩、延迟、混响、Ring/AM·FM/PM Modulator、Vocoder 等）
- 钢琴卷帘与编曲时间轴（clip 共享数据、淡入淡出、MIDI 输出）
- 多轨混音器
- VST3 / CLAP 插件宿主（扫描、GUI 嵌入、状态持久化）
- 录音、音频剪辑、WAV / FLAC 导出，CLI 与 MCP 命令接口

## 技术栈

| 层级 | 技术 |
| :--- | :--- |
| 语言 | Rust（edition 2024，stable toolchain） |
| 音频设备 | `cpal` |
| 硬件 MIDI | `midir`（端口枚举、输入回调、每轨 MIDI 输出） |
| 信号处理/合成 | 自研 DSP（`glitcherz-engine/src/realtime/`）；算法参考 `fundsp`（**非依赖**，取其思路不引 crate） |
| 音频解码 | `hound`（WAV）、`symphonia`（FLAC / MP3 / Ogg Vorbis / AAC / AIFF） |
| SF2 合成 | `rustysynth-ext`（vendored fork，`.vendor/`） |
| GUI | `egui`（`eframe`） |
| 线程通信 | `rtrb` / `crossbeam-queue`（实时无锁队列） |
| 序列化 | `serde` + `ron` |
| 导出编码 | `flacenc`（FLAC 流式编码）、`claxon`（仅测试解码） |
| 插件宿主 | `clack`（CLAP）、`vst3`（VST3，COM 绑定） |

## 目录结构

```
glitcherz/
├── Cargo.toml              # workspace
├── crates/
│   ├── glitcherz-engine/       # 音频引擎：处理图、调度、合成器、效果器
│   ├── glitcherz-model/        # 数据模型：轨道、片段、自动化、项目文件
│   ├── glitcherz-command/      # 命令注册表：事务性编辑 + undo 历史（持有 Arc<Project>）
│   ├── glitcherz-ui/           # egui 界面：走带、音序器、钢琴卷帘、混音器
│   ├── glitcherz-clap-host/    # CLAP 插件宿主：扫描 / 实例化 / 守卫管理
│   ├── glitcherz-vst3-host/    # VST3 插件宿主：架构镜像 clap-host
│   ├── glitcherz-test-plugin/  # CLAP 测试插件 fixture（cdylib）
│   ├── glitcherz-test-vst3/    # VST3 测试插件 fixture
│   └── glitcherz-app/          # 可执行入口，粘合 engine/model/ui
├── .agents/               # agent 开发文档（见下方「文档索引」）
└── docs/                  # 用户文档与 assets 素材
```

## 实时音频铁律（最高优先级）

音频回调线程中**严禁**出现以下行为，任何 PR 违反即拒绝：

1. **禁止内存分配/释放**：不使用 `Vec::new()`、`Box::new()`、`String` 等，所有缓冲区预分配。
2. **禁止锁**：不使用 `std::sync::Mutex`、`RwLock`。UI → 音频线程通信只用无锁队列（`rtrb`）或原子变量。
3. **禁止系统调用**：不做文件 IO、日志、内存映射、加载插件。
4. **禁止 panic**：回调内使用 `expect` 之外的错误处理方式，任何 panic 都会崩溃整个音频流。
5. 音频回调代码集中在 `glitcherz-engine` 的 `realtime` 模块，评审时逐行审查。

## 编码规范

- **语言约定**：代码注释、doc comment、日志、UI 文案、错误消息、**提交信息（commit message）** 一律**英文**（UI 语言约定；CJK 字形由内嵌 Noto Sans SC 兜底，仅服务用户数据如轨名/片段名）；术语以 `.agents/glossary.md` 为准，新概念先登记再使用。`.agents/` 与本文件等项目文档可用中文。
- **提交信息格式**：`<type>(<scope>): <summary>`，type 用 `feat` / `fix` / `docs` / `refactor` / `test` / `chore`，summary 用英文祈使句；正文用要点列表说明 why。历史中文提交不回溯。
- `cargo clippy -- -D warnings` 必须零警告。
- `cargo fmt` 格式化所有代码。
- 禁止 `unsafe`，除非：模块顶部有 `// SAFETY:` 注释 + 理由 + 测试。当前允许的边界：`glitcherz-clap-host` / `glitcherz-vst3-host` 的插件绑定层，以及 `glitcherz-ui` 的 `plugin_window` 模块（Win32 `HWND` / AppKit `NSView` / X11 子窗口容器，spec `embedded-view.md` F-062；X11 走 `x11rb`，是安全 Rust，不占 `unsafe` 名额）。
- 浮点数统一使用 `f32`（音频路径）/ `f64`（UI 与时间计算），转换点集中在 `glitcherz-engine::convert`。
- 错误处理：应用层用 `thiserror` 定义错误枚举，不使用 `anyhow` 跨 crate 边界。
- **UI 层不得直接修改 model**：两种等价路径，都记录 undo——
  ① 命令：`GlitcherZApp::execute(id, params)`（报错/panic 自动回滚）；连续手势用 `execute_merged(id, params, key)`；
  ② 编辑守卫：`let before = self.begin_edit(); ... project_mut() 修改 ...; self.commit_edit(label, before)`。参数拖动用 `begin_param_edit`/`commit_param_edit(label, before, key)` + 拖动结束 `end_param_edit()`。
  复合操作（内部会触发其他可撤销编辑）先 `session.suspend_history()`，收尾 `resume_history()` 再 commit——只记外层一步。
  组件层（钢琴卷帘/timeline）**只读文档 + 返回意图**（`RollIntent`/`TimelineAction`），由 app 层翻译成命令或守卫编辑；组件不得持有 `&mut` 文档。U4b 之后曲线编辑并入 timeline 的 inline 带（`TimelineAction::CurvePoint` / `CurveRemove`），独立的 automation lane 组件（`lane::show` + `LaneIntent`）已退休，模块改名 `curve.rs`，只剩轴映射（`axis`/`to_norm`/`from_norm`/`SNAP_TICKS`）。
- **MIDI ops 纯函数化**：签名一律 `fn(&mut [Note], Options)`，原地修改、**不改变 slice 长度**（故可作用于选区），不碰 clip/track/context；随机部分走 seeded XorShift 保可测可复现。
- **`glitcherz-ui` 面板方法分模块**：`impl GlitcherZApp` 的方法分布在 15 个同级模块（`transport` / `inspector_panel` / `mixer_panel` / `timeline_ops` / `patch_ops` / `file_ops` / `voices` / `recording` / `editing` / `engine_sync` / `settings` / `status_bar` / `keyboard` / `export_ops` / `midi_out`），`lib.rs` 只留结构体、`new`、编辑守卫与 `ui()`。新方法写进对应模块，且必须 `pub(crate)` 才能被父模块与兄弟模块调用（私有方法对父模块不可见）。

## 特性编号（F-ID）

**一个特性 = 一份独立 spec = 一个 `F-###`。** 编号是身份，域是标签，二者分离——跨领域的特性不必拍板归属。

- **格式**：`F-001`，三位补零，全局递增，**永不复用、不回收**。下一个号 = 注册表当前最大号 +1。
- **域标签**（固定 9 个，可多值）：`ENGINE`（实时 / DSP / sequencer / PDC）、`PATCH`（节点图 / 路由 / 自动化 / 控制信号）、`EDIT`（MIDI / 曲线 / 时间轴 / 卷帘）、`MIX`（混音器 / 内建效果器）、`VOICE`（声源：synth / sample / SF2 / drums / modal / pluck / organ / wavetable）、`PLUG`（CLAP / VST3）、`PROJ`（工程文件 / 迁移 / 媒体 / 自动保存）、`IO`（录音 / 导出 / CLI / MCP）、`UI`（跨面板交互规范：快捷键 / 焦点 / 图标）。
- **写法**：标题 `### F-142 · clip 头裁（EDIT / PROJ，2026-10-26）`；里程碑 `F-142/M1`；spec 头部 `> ID: F-142 · 域: EDIT / PROJ`。
- **登记**：分配号后先写入 `implementation.md` 的「特性 ID 注册表」，再写 spec / 实现；`implementation.md` 的记录标题必须带 ID。F-038 之前的旧 spec 多数没有 `> ID:` 头部，编号以注册表与本文件「文档索引」为准，**不回溯补写**。
- **历史条目**：字母系列（U / W / X / Y / Z / B / I / E / S / M / P / G / R / C / A / SP）保留为别名，不重命名、不回溯编号；新内容一律用 F-ID。
- **无 spec 的特性**：先补一份最小 spec 再领号——编号与 spec 一一对应。

## 测试

- `glitcherz-engine`：单元测试覆盖每个 `Processor`（输入输出数学验证）；使用 `cargo test` 即可，不需要真实音频设备。
- 新增效果器/合成器模块必须附带：
  1. 静音输入 → 输出静音测试
  2. 满幅输入 → 无 NaN/Inf 测试
- `glitcherz-ui`：不强制 UI 测试，但模型层逻辑（音序、自动化求值）必须在 `glitcherz-model` 测试。

## 构建与运行

```bash
# 开发运行
cargo run -p glitcherz-app

# 全量检查（提交前必跑）
cargo fmt && cargo clippy --workspace -- -D warnings && cargo test --workspace

# 发布构建
cargo build --release -p glitcherz-app
```

平台依赖：
- **Linux**：ALSA 开发包（`libasound2-dev`）+ X11 / Wayland / xkbcommon / OpenGL 开发包（winit、rfd、egui glow 后端；不需要 GTK）。完整清单见 `.github/actions/install-linux-deps/action.yml`。
- **Windows**：建议安装 ASIO SDK 后启用 `cpal` 的 asio feature（可选）。
- **macOS**：无需额外依赖。

## 持续集成

| Workflow | 触发 | 做什么 |
| :--- | :--- | :--- |
| `.github/workflows/ci.yml` | push 任意分支（纯文档提交跳过）、PR 到 `main`、手动 | `fmt` → `clippy -D warnings` → 三平台（Linux/macOS/Windows）`cargo build --workspace` + `cargo test --workspace` |
| `.github/workflows/release.yml` | push `v*` tag | preflight（tag 与 `[workspace.package] version` 一致性 + fmt/clippy/test）→ 构建 Windows x86_64 / macOS universal `.app` / Linux x86_64 → 单点发布 Release（归档 + `sha256sums.txt`） |

- 发布前**先改 `Cargo.toml` 的 workspace 版本并提交，再打 tag**（`v0.1.0` ↔ `0.1.0`），不一致 preflight 直接失败。
- Release 正文取自 **`docs/release-notes/<tag>.md`**（如 `docs/release-notes/v0.1.0-preview.2.md`）：首行 H1 会被去掉，末尾自动追加 Downloads / Runtime / License 与提交对比链接；文件缺失时回退成提交列表并打一条 warning。发新版本时先提交这份说明，再打 tag。
- Linux 二进制在 `ubuntu-22.04` 上构建（glibc 2.35），以兼容更多发行版。
- 测试 job 先 `cargo build --workspace`：CLAP / VST3 host 单测会从 `target/debug` dlopen fixture cdylib，只跑 `cargo test` 不保证该产物存在。

## 文档索引

| 文档 | 内容 | 何时读 |
| :--- | :--- | :--- |
| `.agents/architecture.md` | 架构约定：线程模型、处理图、数据模型 | 动引擎/模型代码前 |
| `.agents/glossary.md` | 术语表：中英对照 + 文案风格约定 | 写注释/日志/UI 文案、引入新概念前 |
| `.agents/implementation.md` | 已落地模块的实现要点、协议细节、版本 gotchas；末尾「系列实施补记」收纳自 plan.md 归位的系列记录 | 改现有功能、排查问题时 |
| `.agents/plan.md` | 路线图、当前状态、未完成项与候选（PDC 环按需分配）、历史系列索引 | 规划下一步、同步进度时 |
| `.agents/spec/` | 特性 spec 全量索引（编号与域的权威映射在 `implementation.md`「特性 ID 注册表」，**新增 spec 必须同时补这张表**）：F-001 `audio-decoding.md`、F-002 `audio-track.md`、F-003 `audio-trim.md`、F-004 `autosave.md`、F-005 `cli-commands.md`、F-006 `control-tracks.md`、F-007 `curve-map.md`、F-008 `drum-kit.md`、F-009 `dual-audio-input.md`、F-010 `edit-audition.md`、F-011 `editing-model.md`、F-012 `effects.md`、F-013 `export-audio.md`、F-014 `instrument.md`、F-015 `lfo.md`、F-016 `mcp-server.md`、F-017 `media.md`、F-018 `meter-map.md`、F-019 `midi-generators.md`、F-020 `midi-nodes.md`、F-021 `modal-instrument.md`、F-022 `node-graph.md`、F-023 `organ-instrument.md`、F-024 `pluck-instrument.md`、F-025 `plugin-browser.md`、F-026 `plugin-gui.md`、F-027 `plugin-state.md`、F-028 `recording.md`、F-029 `roll-multiclip.md`、F-030 `sample-player.md`、F-031 `sf2-loader.md`、F-032 `sidechain-compressor.md`、F-033 `snap.md`、F-034 `tempo-meter.md`、F-035 `timeline.md`、F-036 `vocoder.md`、F-037 `wavetable-instrument.md`、F-038 `midi-commands.md`、F-039 `command-vocabulary.md`、F-040 `clipboard.md`、F-041 `clip-data-instances.md`、F-042 `project-trust.md`、F-043 `wavetable-import.md`、F-044 `curve-port.md`、F-045 `snap-granularity.md`、F-046 `clip-data-panel.md`、F-047 `timeline-zoom.md`、F-048 `editor-view.md`、F-049 `editor-curve-focus.md`、F-050 `platform-keys.md`、F-051 `macos-app-bundle.md`、F-052 `modulator.md`、F-053 `modulator-fm-pm.md`、F-054 `inline-option-buttons.md`、F-055 `preset.md`、F-056 `audio-fade.md`、F-057 `timecode.md`、F-058 `midi-output.md`、F-059 `flac-export.md`、F-060 `capacity-budget.md`、F-061 `clip-window-cap.md`、F-062 `embedded-view.md`、F-063 `track-channel-removal.md`、F-064 `keyboard-input.md`、F-065 `patch-track-channel-removal.md`、F-066 `roll-velocity-edit.md`、F-067 `audition-from-playhead.md`、F-068 `curve-anchor-input.md`、F-069 `automation-restore.md`。参考文档（非特性，在 `.agents/` 根下）：`ref-soundcraft-midi.md`（SoundCraft 的 MIDI 实现对照） | 实施对应特性前 |
| `docs/` | 用户文档：[`README.md`](docs/README.md) 索引、[`manual.md`](docs/manual.md) 主手册、[`shortcuts.md`](docs/shortcuts.md) 快捷键与手势、[`project-files.md`](docs/project-files.md) 工程文件与磁盘布局 | 改 UI 文案 / 交互 / 文件格式后同步；回答用户"怎么用"时 |

目录约定：`.agents/` 只放 agent / 开发向文档；`docs/` 只放面向用户的文档与 assets 素材（图片、示例工程等），二者不要混放。

## 给 AI 助手的特别说明

修改音频回调路径代码时，先完整阅读 `glitcherz-engine/src/realtime/` 下的现有代码并遵守上述实时铁律；对架构有疑问时优先阅读 `glitcherz-engine` 的模块文档注释与 `.agents/architecture.md`，而非自行假设。计划类变更先更新 `.agents/plan.md`，重大设计决策先写 `.agents/spec/` 再实现。
