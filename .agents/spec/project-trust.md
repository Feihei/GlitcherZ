# 工程信任模型（Project Trust）

> ID: F-042 · 域: PROJ / IO
> 状态：实施中（2026-11-11 立项，2026-12-07 按节点图 / Media 架构修订）
> 关联：`cli-commands.md`、`mcp-server.md`、`media.md`、`plugin-host.md`、`wavetable-import.md`

## 1. 问题

`--root` / `--allow-plugins` 只约束**客户端传入的路径**与插件加载；工程文件内部引用的媒体 / SF2 / 波表 / 插件路径在打开时照单全收。打开一个不信任的 `.glz` 等于允许它读取工程目录外的任意文件，或在允许插件时 `dlopen` 任意二进制。

## 2. 决策

| ID | 决策 |
| :--- | :--- |
| D1 | 信任单位是**工程**：一次打开一个工程，确认覆盖它引用的全部外部文件；确认后本次会话不再逐文件询问。 |
| D2 | 「外部」= 绝对路径，或解析后不在工程目录子树内。相对路径 + 工程内文件永远可信；未保存工程没有可信根，绝对路径一律按外部处理。 |
| D3 | GUI 打开 / 崩溃恢复时先审计媒体（AudioClip / Sample / DrumKit / Wavetable）、SoundFont、CLAP / VST3 路径。有外部引用 → 弹确认框，默认**仅内部**：外部媒体 / SF2 / 波表不加载（走既有回退），插件不实例化；文档路径保留。`File ▸ Allow External Files…` 可对当前工程重新授权并重建图。 |
| D4 | CLI 的 `--open` / `--render` 默认仅内部，`--trust-project` 显式允许；`--trust-project` 与 `--open` 同生命周期。MCP 的 `--open` / `project_open` / `render_wav` 使用启动参数，客户端不能自行提权。 |
| D5 | 不迁移文件格式、不改路径存储、不自动重写绝对路径；只改**加载策略**。 |
| D6 | 不做签名 / 哈希白名单 / 插件二进制验证（宿主无法跨平台稳定验证）。 |

## 3. 实现要点

- `Project::external_refs() -> Vec<ExternalRef { kind, path }>`：审计媒体 / SF2 / 波表 / 插件；`path_is_external(base_dir, stored)` 是唯一的判定口径。
- 装配层：`headless::Media` 增加 `allows_path`；`AppMedia` 读应用会话的 `trust_external`，`FreshMedia` 读 `RenderOptions.trust_external`。样本 / SF2 / 鼓组 / 波表 / 音频 clip 在 `Media` 边界拒绝外部路径，走既有失败回退。
- 插件：`spawn_node` 在 `policy.plugins()` 之外再检查 `media.allows_path`，外部插件按「未加载」回退（乐器静音、效果用内置）。
- 实时线程不参与判定：信任检查只发生在控制侧装配 / 文件 IO。
- CLI / MCP：`--trust-project` 映射到同一个 `trust_external`;未授权时在 stderr / 状态栏说明被跳过的引用数量。

## 4. 里程碑

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **M1** 核心门禁 | 模型判定 + `Media` 拦截 + 插件回退 + `RenderOptions` | — | 中 |
| **M2** CLI / MCP | `--trust-project` 贯穿 GUI 启动 / render / batch / MCP | M1 | 小 |
| **M3** GUI / 文档 | 打开与恢复确认框、重新授权菜单、状态汇总、手册 | M1、M2 | 中 |

## 5. 验收

- 未授权时外部媒体 / SF2 / 波表不被读取、外部插件不被实例化；内部路径与无外部引用的工程行为不变。
- 确认框可显式授权；授权后重建图能加载外部引用；取消不替换当前文档。
- CLI 未加 `--trust-project` 时外部引用不加载并给出明确提示；MCP 客户端无法自行提权。
- 无新 crate、不碰实时线程、`PROJECT_VERSION` 不动。
