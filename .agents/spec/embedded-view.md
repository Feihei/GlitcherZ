# Spec — 插件编辑器接入 `egui::EmbeddedView`（embedded-view）

> ID: F-062 · 域: PLUG / UI
> 状态：M1–M4 已交付（2026-12-10）。Windows 通过真实插件实测；macOS（`NSView`）与 Linux（X11）仅过编译门禁，真机待验。关联：`plugin-gui.md` §4.2（容器几何）/ §4.3（销毁时序）/ §6（目标身份）/ §9（resize 握手）、`plan.md`「egui 0.38 升级」。
> 验收锚点：Dexed（CLAP）编辑器在 Inspector 内打开、操作、切 tab、切轨、面板收窄的行为与 0.37 一致；被 egui 悬浮层（菜单 / 模态 / tooltip）压住的部分不再裸露。

## 1 目标与非目标

**目标**

1. 把「原生视图在 egui 里占位 → pass 结束后报告裁剪后的可见矩形 → 不在屏上即隐藏」这套手写逻辑，换成 0.38 的 `egui::EmbeddedView` 契约。
2. 用 egui 报告的遮挡区域给容器窗口加 Win32 window region，让菜单 / 弹窗压住的部分真正被裁掉（今天靠 `SetWindowPos` 收边，做不到局部挖洞）。
3. 让 macOS（`NSView`）与 Linux（X11）也走同一套契约，平台层只差「一个 `apply` 实现」。

**非目标**

- 不把插件编辑器搬进 `ScrollArea`（是否放进去由布局需求决定，另案评估；本 spec 只解除「因为会被裁剪所以不能放」这条理由）。
- 不改弹窗层级（`Order`）：egui 的 popup / tooltip 仍可能被编辑器压住，今天如此，本 spec 不改善。
- 不做 Wayland 原生会话的嵌入（没有 XID 可嵌，Linux 走 X11 / XWayland）。
- 不改参数回接、resize 握手、撤销语义（`plugin-gui.md` §5 / §9 / D8）。

## 2 契约（egui 0.38，已核 docs.rs）

- `ui.add(EmbeddedView::new(id).above().size(points))` 占位并参与 focus / 点击；`EmbeddedView::show_in(ui, rect)` 只报告不占位。
- pass 结束后 `PlatformOutput::embedded_views: Vec<EmbeddedViewOutput>` 逐条给出：`id`、`side`、`z_index`、`rect`（完整矩形）、`visible`（`rect` ∩ 所属 `Ui` 的 `clip_rect`，按物理像素取整）、`egui_paint_areas`、`egui_input_areas`。**不在屏上的 view 不出现在列表里**，集成方负责隐藏缺席者。
- 派生方法：`view_input_areas()`、`view_paint_areas()`、`view_input_and_paint_areas()`。后者文档点名 **Win32 window region**——"一个形状同时管裁剪与命中"，正是独立 HWND 的情形。
- 坐标系：ui points、viewport 坐标；被 transform 的层报的是屏幕落点。
- `PlatformOutput` 经 `Context::output(|p| ..)` 读写。

## 3 决策

| # | 决策 | 结论 | 理由 |
| :--- | :--- | :--- | :--- |
| D1 | 范围 | 只换**宿主侧几何来源**，编辑器仍是插件自己的 HWND | egui 不能绘制插件 GUI，`EmbeddedView` 在这里的作用就是布局 + 可见性 + 遮挡报告 |
| D2 | 放置 | `.above()` | glow 是不透明 GL surface；`Below` 需要 `Shape::Clear` 把 rect 清成透明洞，走不通。与今天「子窗口天然压在 surface 上」等价 |
| D3 | id | `Id::new("plugin_editor_view").with(doc_node)`，创建编辑器时算好存进 `PluginEditor` | 必须跨帧稳定、per-editor 唯一；换目标即销毁重建，不复用 id（widget id 位置敏感是 0.36 的老坑） |
| D4 | 可见性 | 只认 `embedded_views`：缺席 → `hide()` | tab 切走、折叠头收起、`Ui` 不可见、整块滚出视口都由 egui 统一判定，删掉手写的 `self.view != Inspector` 分支 |
| D5 | 裁剪 | 按 `visible` 收边；遮挡用 `view_input_and_paint_areas()` 组 region；空列表 → 隐藏 | HWND 无法把「绘制裁剪」与「命中选择」分开，只能走合并后的那一个形状 |
| D6 | no-op 短路 | 保留，缓存 `(rect, mask 指纹)` | 同 rect 重复 `SetWindowPos` 会发 `WM_WINDOWPOSCHANGING/CHANGED` 洪水，打断插件侧鼠标拖动（§4.2 老坑）；region 变化才重设 |
| D7 | 时序 | 几何在 `eframe::App::output_hook` 里应用（pass 结束后、eframe 绘制前），不在 `ui()` 里读 | `embedded_views` 在 `Context::end_pass` 才写进 `PlatformOutput`，而 `Context::output` 读的是**本轮进行中**的输出——实测 `ui()` 中途读恒为空。`output_hook` 正是 eframe 文档为「放置 embedded view」准备的钩子，顺带消除了「晚一帧」 |
| D8 | 销毁 | 不变：`close_editor` 先于容器 drop | `embedded_views` 缺席只负责 hide，不负责 destroy（§4.3） |
| D9 | 精度 | 点 → 物理像素在平台层统一乘 `pixels_per_point` 并取整 | `visible` 已按物理像素取整；region 也必须是整数像素 |
| D10 | 平台 | Windows（HWND + region）、macOS（`NSView`）、Linux（X11 子窗口 + SHAPE）都实现同一个 `apply`；Wayland 原生会话仍无容器 | 三个后端都只差「父窗口/父视图 + 单位 + 裁剪形状」三件事，说明接口抽象站得住 |

## 4 现状 → 迁移

| 现状 | 迁移后 |
| :--- | :--- |
| `inspector_panel` 里 `allocate_exact_size(..)` 拿 rect → `editor.rect = Some(rect)` | 同一处 `ui.add(EmbeddedView::new(editor.view_id).above().size(desired))`，外框仍由 `Frame::group` 给 |
| `lib.rs` 每帧 `hide()` / `reposition_screen_rect(frame, rect, ppp)` | `App::output_hook` → `sync_plugin_editor_view(output, ppp)`：在 `embedded_views` 里找 `editor.view_id`，命中 → `container.apply_embedded_view(visible, view_input_and_paint_areas(), ppp)`；缺席 → `hide()` |
| VST3 `ack_editor_size` 在面板帧尾发出 | 移到同一处：容器真正贴到新尺寸后立刻 ack（`pending_ack` 不变） |
| `self.view != MainView::Inspector` 手写隐藏 | 删除：切 tab 时面板不布局，view 自然缺席 |
| 编辑器上半截滚出视口时的 ghosting | `visible` 已裁过：容器直接收缩到可见部分 |

`PluginEditor.rect` 字段随之删除（不再有「上一帧布局矩形」这个中间态），换成 `view_id`。

## 5 平台层接口

```rust
impl PluginWindowContainer {
    /// Places the container at `rect` (points, client space). `mask` is the
    /// part of `rect` the view may still occupy (points, same space);
    /// empty slice = no clipping.
    pub fn apply_embedded_view(&self, rect: Rect, mask: &[Rect], ppp: f32);
}
```

- `rect` 退化成零面积 → 等同 `hide()`。
- Windows：`mask` 为空或覆盖整个 `rect` → `SetWindowRgn(hwnd, null)` 复位；否则 `CreateRectRgn` 逐块 + `CombineRgn(RGN_OR)` → `SetWindowRgn`（拥有权移交），坐标换成窗口本地像素（`rect.min` 为原点）。复位/缩小后必须能恢复：region 与 `placed` 缓存一起失效。
- macOS：容器是一个裸 `NSView`，`addSubview` 到主窗口的 content view；`apply_embedded_view` = `setFrame:` + `setHidden:false`，零面积 = `setHidden:true`。**坐标要按 `parent.isFlipped()` 换算**（egui 是左上原点，AppKit 默认左下；winit 的 content view 恰好 `isFlipped == YES`，所以常态是恒等映射，但不能假设）。macOS 不做 mask：`NSView` 没有逐视图裁剪形状，而 AppKit 的菜单 / 弹层本身是更高层的窗口，天然压在嵌入视图之上。
- Linux（X11）：容器是一个未映射的子窗口（`create_window` 到 winit 的窗口上，depth / visual 都 `CopyFromParent`，背景 `None` 以免 expose 闪烁）；`apply_embedded_view` = `configure_window` + `map_window`，零面积 = `unmap_window`。**单位与 Windows 相同**（X 坐标是物理像素，`rect * ppp`），与 macOS 相反。`mask` 走 SHAPE 扩展：同时设 **bounding**（绘制）与 **input**（命中）两种形状，空 / 覆盖全窗口 → `ShapeMask(None)` 复位；扩展缺失时降级为「只按 `visible` 收边」（即 macOS 的行为）并打一条 warning。X 资源是 server 全局的，所以宿主开**自己的连接**驱动容器，不必共享 winit 的事件循环；`main_window_handle` 补 `Xlib` / `Xcb` 两种句柄。
- 其它平台（Wayland 原生会话等）：`apply_embedded_view` 为 no-op 桩（容器本身也建不出来）。

## 6 里程碑

- **M1 布局与可见矩形**：D2–D4、D7、D8。行为与 0.37 等价（先不加 mask）。✅ 2026-12-10
- **M2 遮挡裁剪**：D5、D6、D9。菜单 / 模态 / tooltip 压住编辑器时被 region 挖掉；面板收窄、半截滚出视口不再越界。✅ 2026-12-10
- **M3 平台后端（macOS）**：`NSView` 容器。✅ 2026-12-10，**仅编译验证**（`cargo check/clippy --target aarch64-apple-darwin` 干净），真机未测。
- **M4 平台后端（Linux / X11）**：X11 子窗口容器 + SHAPE 裁剪 + `main_window_handle` 的 `Xlib` / `Xcb` 分支。✅ 2026-12-10，**仅编译验证**（`cargo clippy --workspace --all-targets --target x86_64-unknown-linux-gnu -- -D warnings` 干净），真机未测。
- **M4 顺带修掉的宿主层硬编码**（不做这一步，M3 / M4 的容器都白搭）：CLAP 宿主原本无条件用 `GuiApiType::WIN32` + `Window::from_win32_hwnd`，而 `clap_window` 自带 **api 字符串**，插件按它解释句柄——macOS / Linux 上插件会直接拒绝；VST3 宿主原本无条件问 `kPlatformTypeHWND`。两者现在按平台取值（`GuiApiType::default_for_current_platform()` / `HWND` · `NSView` · `X11EmbedWindowID`），两个测试 fixture 也改成「按本平台应答」，三平台 CI 的协议测试保持绿。

## 7 验收

- 平台层单测（`plugin_window.rs`，Windows）：创建 → `apply_embedded_view` 无 mask → `GetWindowRgn` 为空；带 mask → region 非空且面积缩小；复位 → 再次为空；destroy 往返不泄漏。
- headless 帧测试（`crates/glitcherz-ui/tests/`）：`ui.add(EmbeddedView::new(id).above())` 后 `PlatformOutput::embedded_views` 含该 id 且 `visible` 等于布局矩形；同 `id` 不再绘制的那一帧列表为空（对应「必须隐藏」）。
- 实测（Windows，真实插件）：**2026-12-10 用户实测通过，无异常**——打开 / 操作 / 拖参数 / 切轨 / 切 tab / 关面板 / 退出全程无崩溃，容器跟随与遮挡裁剪符合预期。
- macOS：**只有编译门禁**（`cargo check` / `clippy -D warnings`，`aarch64-apple-darwin`）。真机要验的是：编辑器在 Inspector 里出现的**上下位置**（翻转坐标一旦错了会整体跑到面板另一头）、随面板收窄跟着缩、切 tab 后消失、关面板/退出不残留视图。
- Linux：**只有编译门禁**（`cargo clippy --workspace --all-targets --target x86_64-unknown-linux-gnu -- -D warnings`，`alsa-sys` 的 pkg-config 用一个假 wrapper 顶过去——`cargo check` 不链接）。真机要验的是：X11 会话下编辑器位置与尺寸（`rect * ppp`，Xft.dpi 非整数时看取整）、菜单压住时 SHAPE 是否真的挖掉（`xshapeinfo` 或截图）、切 tab 后消失、Wayland 原生会话下**明确报「需要原生父窗口」而不是崩**。
- 门禁：`cargo fmt && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`。

## 8 风险与待确认

- `embedded_views` 的矩形是否真为 client 相对坐标：0.37 那次踩过「多减 `ClientToScreen` 原点导致整体上移一个标题栏」，M1 实测时先核对再决定是否偏移。（结论：是 client 相对，直接 `rect * ppp`。）
- `Context::output` 在 `ui()` 中途读到的是**本轮进行中**的输出（`embedded_views` 要到 `end_pass` 才写入，实测恒为空）；几何因此改在 `eframe::App::output_hook` 应用（D7），`§7` 的那条测试就是这个事实的回归网。
- 打开当帧面板还没画过 view，`output_hook` 会先 hide 一次；下一帧才贴上去（与迁移前一致，用户不可感知）。
- 连续多块 mask 的 `CombineRgn` 开销：块数等于被遮挡的 area 数，通常 ≤ 2；如出现抖动再考虑合并包围盒降级。
- **macOS 的 DPI**：egui 的 points 与 AppKit 的 points 是同一单位，`pixels_per_point` 在这里**只做栅格化**，不参与 `setFrame:`——把它乘进矩形是这条路径最容易犯的错。Retina 上错乘 2 会让容器正好大一圈。
- **macOS 的宿主契约**：`Retained<NSView>` 持有父视图（content view）+1，容器 drop 时先 `removeFromSuperview` 再释放；AppKit 对子视图是弱引用，插件若比宿主活得久也不会拿到悬空父视图。
- **macOS 的 `set_scale` 与尺寸单位**（M4 顺带发现，尚未处理）：clack 文档明确说 Cocoa 的 `set_scale` **不该被调用**（缩放由系统管），且 Cocoa 用**逻辑**尺寸；宿主目前仍无条件 `set_scale`，并把插件报回的尺寸按 `ppp` 折成 points（`voices.rs`）。这两条只有 Mac 真机能确认——真机若发现编辑器小一半、或 `set_scale` 被插件拒绝，就改这里。
- **X11 的 DPI 与 macOS 相反**：X 的窗口坐标是物理像素，必须 `rect * ppp`（与 Windows 同）；照抄 macOS 的「points 即 points」在 HiDPI 上会让容器缩小。Xft.dpi 给出非整数缩放时按边取整，与 Windows 同一条路径。
- **X11 的 Wayland 边界**：`main_window_handle` 在 Wayland 原生会话下返回 `None`（压根没有 XID 可嵌），UI 报「需要原生父窗口」而不是崩。Linux 上 VST3 / CLAP 的嵌入契约本身也只有 X11（`X11EmbedWindowID`），主流 Linux DAW 同样靠 XWayland，原生 Wayland 不做。
- **X11 的键盘焦点**：X 的焦点是显式模型，宿主不替插件 `SetInputFocus`，焦点仍留在 winit 的顶层窗口上——插件里打字可能需要先点一下它的视图。真机若发现插件收不到键盘输入，再补「指针在视图内 → 焦点交给容器的子窗口、离开时还给顶层」。
- **X11 的 SHAPE 缺失**：扩展几乎无处不在，但缺失时容器只按 `visible` 收边（不裁剪），已降级处理并打一条 warning，不会失败整帧。

