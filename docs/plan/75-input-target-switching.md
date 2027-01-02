# 录音中和停录后切换输入框

**目标**

- 用户从输入框 A 换到 B 后，已显示的气泡跟到 B，尚未显示的气泡首次出现时也靠近 B。确认只向气泡对应的输入框写入一次。若恢复目标失败，用户可以保留编辑、重新选框、再次确认。
- macOS 和 Windows 的热键、托盘、HTTP 和 Realtime 共用这套规则。保留确认键释放、取消、历史去重和现有文字注入方式。范围不含持续跟踪窗口移动、模拟点击恢复光标或改变识别结果。

## 验收演示

在同一窗口打开三个普通可编辑输入框 A、B、C，把光标放在 A 并开始录音。下面用现有预览命令表达操作顺序，假定原生捕获能区分三个输入框。坐标是点击位置，气泡位置由原生光标或控件边界决定。

```rust
// Start capture has already selected A. The first click focuses B.
commands.send(PreviewCommand::SelectAt((220.0, 160.0)))?;
commands.send(PreviewCommand::Stop)?;
commands.send(PreviewCommand::Transcribed(Some(transcription)))?;
// After Ready, edit the candidate, click C, then return to the bubble.
commands.send(PreviewCommand::SelectAt((220.0, 260.0)))?;
// Confirm after the bubble has reflected C.
commands.send(PreviewCommand::Confirm("周五下午三点见".into()))?;
```

目前[事件循环](../../src/ui/listener/event_loop.rs)只转发停录后的点击，[预览会话](../../src/ui/preview.rs)取得第一个位置后就拒绝切换。A 有位置时，这段操作会保留 A。按下 Enter 后可能恢复 A，或因当前焦点不同而写入失败。

预期结果如下。

1. 录音时点 B，已显示的流式气泡移动到 B 附近，B 保持焦点。只用 Tab 从 A 到 B 时，停录时在气泡激活前识别 B。HTTP 等到结果就绪再显示。气泡优先放在光标下方，空间不足时翻到上方，并限制在所在屏幕的工作区内。
2. 停录后点 C，无论正在生成还是已经可以编辑，气泡与投递目标一起换到 C。正文、选区、滚动位置、撤销栈和识别警告保留。点击气泡回到编辑器不会重新选框。释放 Enter 后只有 C 收到一次“周五下午三点见”，A、B 不变。另测同一输入框内重新点击，气泡跟随新光标。
3. 点托盘、气泡、按钮、只读区域或密码框不会选中它们。明确识别出可写新目标但拿不到坐标时，气泡居中，不能留在旧框旁。仅拖动气泡不改变投递目标，后续文字更新保留手动位置，下一次有效选框重新定位。
4. 关闭 C 再确认，保留编辑并提示重新选择输入框。点击 B 后回到气泡再次确认，只有 B 收到文字，同一版历史最多一条。若已部分写入或发送结果不确定，保留可复制文本并提示核对，禁止再次投递。Esc 取消后，迟到的点击或识别结果均无效。

## 模块协作与行为

沿用[预览会话与事件循环](../architecture/ui.md)、[平台目标与原生气泡](../architecture/platform.md)的所有权。实施时同步更新这两页和[使用说明](../usage.md)，用上述场景替换“最早位置锁定目标”的说明和测试断言。

### 事件循环负责筛选当前会话的操作

沿用带单调时间的 `PointerReleased`。将 `FinalizationTask` 仅允许停录后点击的时间边界改为本次录音开始时间。在 Recording 和 Stopping 期间把本会话内的点击转给目标工作线程。保留 Stop 命令及首次停录捕获完成后才允许激活气泡的顺序。切换本身不激活气泡。确认处理中、已取消、仅错误和禁止重试时不接收选框。允许重试时，从错误重新显示起接收新的点击，忽略处理期间积压的操作。

### 预览会话负责选择目标和确认

| 时机 | 选择规则 |
| --- | --- |
| 开始录音 | 保留初始目标，允许缺少位置。 |
| 录音中或停录后点击 | 最近一次通过原生命中和可编辑性校验的点击生效。无效点击保留原目标。 |
| 停止录音 | 即使已有位置也检查当前焦点，接纳可验证的编辑框，覆盖键盘切换。托盘或无法验证的焦点不覆盖已选框。同一目标没有新位置时保留已有可用位置。 |
| 确认与重试 | 冻结用户看到的目标，恢复并复核后再写入。仅在明确未投递的失败后重新开放选择。更换目标不会自动发送，仍需再次确认。 |

取消以 `anchor.is_none()` 判断能否选框的规则。由 `PreviewSession` 在同一工作线程串行处理选框、停录和确认，保留原生目标并成对发布目标描述与可选位置。通过既有 `Destination` 更新场景标识和显示信息，后续识别片段沿用现有场景读取机制，已生成内容不重跑。快速点击 B、C 时，迟到结果不能把 C 改回 B。

确认还需要区分同一会话里先后显示的目标。接口草图如下，演示中的旧版 `Confirm` 调用在实施时携带气泡已应用的目标版本。

```rust
// Within one session, Destination and Ready carry the same revision for the same selection.
struct DestinationRevision(u64);
// PreviewCommand variant
Confirm { text: String, revision: DestinationRevision }
// NativePreview on both platforms and the fallback adapter
fn relocate(&mut self, destination: &str, anchor: Option<PreviewRect>,
            warning: Option<&str>) -> Result<()>;
```

目标变更时由工作线程分配版本。UI 在显示或重定位成功后才记录版本并随确认回传。如果用户在选框校验期间迅速确认，版本不一致时不写历史、不发送，重新显示最新目标与编辑后的正文，提示再次确认。定位失败也不能把旧气泡当成新目标已显示。保持 `PendingPreview` 的单次确认约束，取消和退出优先。用失败发生的阶段区分可重试和可能已发送，不能仅凭错误文案判断。

### 平台负责验证输入框及获取位置

保留 `NativeTarget::capture_after_click(point)` 的点命中、焦点一致性和有限等待。新增 `NativeTarget::capture_at_stop() -> Result<Self>`，复用平台对焦点控件的可编辑性检查，无需鼠标命中。目标是否可写与位置是否可得分别判断。两端的 `DeliveryTarget::validate` 在保存历史前和实际注入前复核已选目标，已失效、变只读或无法再核实原有身份时，保留预览供重新选框。禁止悄悄改投旧框或当前其他焦点。

- macOS 复核应用、窗口和可用的 AX 元素，拒绝已知安全控件。保留原生选区插入及 Chromium 的 Cmd+V 兼容路径。浏览器未暴露编辑元素时，原有窗口级粘贴仍有局限，不能据此认定点击命中了新的可编辑框。
- Windows 保留窗口、进程、线程和焦点句柄校验。对通过 UI Automation 识别的输入框保留可复核的元素身份，在同一渲染窗口内也要区分 B 和 C。原生对象由目标线程管理，不交给 UI。已验证的控件身份丢失时禁止退回仅按窗口发送。保留 SendInput 部分写入保护。

## 取舍

- 保留首次定位并只在缺少坐标时补选，会继续忽略从 A 主动切换到 B 的操作。
- 只在 Enter 时读取前台焦点，可能读到气泡自身，也无法提前显示将要写入的输入框。
- 全程轮询焦点或直接把点击坐标当成光标，会增加跨进程查询，还可能把无关点击误判为选框。采用点击和停录时的校验，代价是录音中纯键盘切换到停录才反映，停录后需要点击新框。无法识别的自定义控件仍需手动复制。
- 写入失败后一律重发，可能重复输入部分已送达的内容。保留用户编辑并在能确认未写入时由用户主动重试。
