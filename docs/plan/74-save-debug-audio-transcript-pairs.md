# 74 - 诊断测试包保存录音与识别文本

## 目标

在 macOS 和 Windows 的 `diagnostic-logs` 桌面测试包中，日常听写自动生成本地训练素材。沿用[现有测试包](../releasing.md)的构建开关。普通包、未启用该 feature 的 cargo run、离线 convert 和 prompt-lab 保持原行为。无需迁移配置或更改打包流程。

## 方案

### 验收演示

在已配置的机器上运行以下命令，聚焦文本框，按住 F8 说“明天十点开会”，松开后假设最终预览为“明天四点开会。”。改为“明天十点开会。”并按 Enter。

```sh
cargo run --locked --features diagnostic-logs --bin viberwhisper
```

当前只有诊断日志和文字历史。预期在 config.json 同级的 training-samples/ 下出现一个唯一目录，例如：

```text
20261220-101530-001/
  audio.wav       完整可播放的单次录音
  transcript.txt  明天四点开会。
  confirmed.txt   明天十点开会。
```

两个文本文件使用 UTF-8，保留换行。识别文本指用户编辑前的最终预览，可能经过 LLM 整理。确认文本只代表用户提交的内容，训练前仍需核对。再次用 F9 跨多个分段录音，即使不编辑也应生成独立的一组文件，音频按原顺序包含尾段。Esc 取消、空结果、录音不完整或部分识别失败均不发布样本。写入失败时原有确认、历史和输入流程仍可用。

### 模块边界与行为

- [桌面监听器](../architecture/ui.md)在诊断构建的 Delivery 路径按 SessionId 创建可选样本句柄。对 HTTP 和 Realtime 都从[录音器](../architecture/audio.md)输出取音频，覆盖实时就绪及停止时排出的 WavChunk。每段只接收一次，避免模型重试或二阶段识别重复录入。
- 诊断归档模块拥有临时目录和后台 WAV 写入。拟议接口如下，句柄绑定单次会话，跨进程及重启使用独占目录防止覆盖。

```rust
fn begin(session: SessionId) -> Option<TrainingSample>;
impl TrainingSample {
    fn push(&self, chunk: WavChunk);
    fn finish(self, transcript: String, confirmed: String);
}
```

- 监听器通过有界队列转交音频。归档端按采样格式顺序写入一个 WAV。队列满、格式不一致或 I/O 出错时放弃本次样本，仅报告错误类别。不得阻塞录音回调或 UI。
- 预览工作线程保留完整可确认的最终文本，首次接受有效确认时消费句柄，投递重试不重复保存。未确认即释放则丢弃临时数据。后台写完三份文件再原子发布目录。异常退出可能留下临时目录，采集工具应忽略它们。
- 更新[使用说明](../usage.md)和[测试包说明](../releasing.md)，说明录音与文本属于敏感数据，保存在本机，不自动上传或随日志轮转，需手动删除并关注磁盘空间。同步更新 UI 和音频架构页。行为测试覆盖上述演示、取消、重试、跨会话隔离及归档失败。

### 取舍

- 日志按天清理，模型请求与整次听写也可能是一对多，无法靠时间戳可靠配对。
- prompt-lab 已能采集原始 HTTP 转写，但单独运行它会绕开正常预览校对。选择保存最终预览与确认稿，代价是无法从样本还原每次模型调用的原始输出。
- 等待确认可排除主动放弃的录音，代价是未确认的听写不会进入训练集。
