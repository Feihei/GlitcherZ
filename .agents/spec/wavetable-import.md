# 用户波表导入（Wavetable Import）

> ID: F-043 · 域: VOICE / PROJ
> 状态：实施中（2026-11-11 立项，2026-12-06 按节点图架构修订）
> 关联：`wavetable-instrument.md`（S3-D2/D3/D10）、`media.md`

## 1. 问题

Wavetable 只有 4 个内置帧（Sine / Triangle / Saw / Square），用户无法导入自己的单周期波形。

## 2. 决策

| ID | 决策 |
| :--- | :--- |
| D1 | model：`VoiceSpec::Wavetable { params, custom: Option<WavetableCustom { path, name }> }`；路径走媒体相对路径，空 / 缺失 = 内置表。`WavetableParams` 保持 `Copy`，不承载文件路径；帧数由文件推导，不入库。 |
| D2 | 只支持**单周期 mono WAV**：长度 2 的幂 64..8192，16/24-bit int 与 32-bit float；多周期文件按首个 `size` 截断并提示。 |
| D3 | 自定义帧作为 bank 的**第 5 帧**，仅当文件加载成功时存在：bank 自带 `frames`，position 0..1 映射 `frames - 1` 个区间；无自定义时仍是 4 帧，旧行为逐样本不变（不能把全局 `FRAMES` 改成 5）。 |
| D4 | 非实时解析 + DFT 谐波谱 + 9 层带限表（复用 S3-D2/D3 的 mipmap 逻辑）；控制侧构造 `Arc<WavetableBank>`，经 `WavetableProcessor::with_bank` 注入；UI 加载用既有 `replace_node` 原位换节点（与 sample 加载一致），**不新增** `GraphUpdate` 命令；RT 线程只读 `Arc`，零分配零锁。 |
| D5 | UI：Inspector 的 wavetable 分区与 patch 节点行加 `Load table…` / `Clear`；缺失文件回退内置并提示；`Project::media_paths` / `rewrite_media_paths` 纳入自定义表路径，保证收集 / 重定位媒体可用。 |
| D6 | 不做 `.wt` / Serum 多帧格式、命名库、缓存淘汰、多表 bank。 |

## 3. 里程碑

| 里程碑 | 内容 | 依赖 | 规模 |
| :--- | :--- | :--- | :--- |
| **M1** 表数据 | model 字段 + 单周期 WAV 解析 + 带限 bank 构造 + 单元测试 | — | 中 |
| **M2** 引擎加载 | 公开 `WavetableBank` / `with_bank` + `headless::Media` 接线 + 动态帧数 | M1 | 中 |
| **M3** UI / 回退 | 文件对话框 + `replace_node` + 缺失回退 + 文档 | M1、M2 | 小 |

## 4. 验收

- 导入单周期 WAV 后音色可听、`position` 可扫到自定义帧；缺失文件回退内置并提示。
- 旧工程（无 `custom`）逐样本不变；实时零分配、零锁。
- `custom` 是带 `serde(default)` 的纯加法字段，旧文件照常加载；`PROJECT_VERSION` **保持不变**（与仓库近期加法字段一致，无需迁移）。
