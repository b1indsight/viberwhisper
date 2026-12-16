# 命令行参考

[返回使用指南](../README.md) · [配置指南](configuration.md) · [使用与故障排查](usage.md)

## 运行命令行工具

以下示例使用 `viberwhisper`，请按实际安装位置调用：

- macOS 安装到「应用程序」后，完整路径为 `/Applications/ViberWhisper.app/Contents/MacOS/viberwhisper`。
- Windows 使用 `viberwhisper.exe`；便携版可在解压目录打开 PowerShell，用 `./viberwhisper.exe` 替换下文的 `viberwhisper`。
- Windows 双击启动桌面应用使用 `viberwhisper-app.exe`，命令行操作使用 `viberwhisper.exe`。
- 从源码运行时，用 `cargo run --` 替换 `viberwhisper`，例如 `cargo run -- config path`；构建要求见[贡献指南](../CONTRIBUTING.md)。

```bash
viberwhisper --help
viberwhisper --version
viberwhisper config --help
viberwhisper convert --help
```

## 启动监听与设置

```bash
# 无子命令时启动桌面监听
viberwhisper

# 按需重新运行配置向导
viberwhisper setup
```

监听启动时若配置缺失、无法解析或无效，会进入配置向导；拒绝时退出，不启动未保存默认监听器。
已有可解析配置先从构建时嵌入的示例更新 HTTP、完整 LLM 提示词及 Realtime 组件，补缺、必要时保存后重新读取；读取或保存的 I/O 错误会中止启动。
配置和离线转写命令不启动托盘或录音监听。
在终端启动的监听可用 Ctrl+C 退出，也可从托盘右键菜单退出。

## 配置命令

```bash
viberwhisper config path
viberwhisper config list
viberwhisper config get input.hold_hotkey
viberwhisper config set input.hold_hotkey RIGHTALT
viberwhisper config set audio.input_device null
viberwhisper config check
```

`path` 显示唯一配置文件路径。`list/get` 显示普通字段及密钥来源状态，不显示密钥值。
`set` 只接受[字段表](configuration.md)中的 canonical dotted key，保存前检查类型；跨字段和平台支持情况由 `check` 或实际启动验证。
`check` 构建并检查当前桌面配置，不录音、不发起 API 验证请求；需要实际语音验证时用 `setup`。

`schema_version`、API secret 字段、`transcription.prompt` 和 `post_process.prompt` 只读，密钥可通过向导或[环境变量](configuration.md#配置文件与首次设置)配置。
`setup` 提供普通识别 / Realtime 二选一，并配置所选路径的连接。Realtime 鉴权只填写环境变量名，不录入密钥值。
`dictation.*` 不属于 `list/get/set` 的字段目录；连接和记忆等高级字段仍通过配置文件编辑，向导保留已有值。
提示词自定义暂时关闭：下次桌面启动或普通转换会将手改值实际替换为[示例中的提示词及组件](configuration.md#内置提示词与升级)，清除退役短版；`path/get/list/check` 只读，不更新提示词。
普通字段修改和托盘设备、增益保存不触发 prompt 更新；`check` 对缺少必需指令或仍带旧短版值的配置要求先准备，对 Realtime 全文与组件共存报来源冲突。
修改后需重新启动已运行的应用。

## 离线 WAV 转写

```bash
# 将结果输出到标准输出
viberwhisper convert input.wav

# 写入文件，也可使用 -o
viberwhisper convert input.wav --output output.txt
```

使用当前配置选择的识别路径：默认 HTTP STT，若启用 `dictation.enabled` 则使用 Realtime。
转换前先准备、保存并重新读取配置；缺少配置时要求先运行 `setup`，写入失败不继续识别。
HTTP 路径按 `post_process.enabled` 决定是否整理文字；失败时回退原始 STT。Realtime 不再调用第二个后处理服务。
长 WAV 自动分段，静音分段会在请求前过滤。语言相关的分段拼接规则由 `transcription.language` 决定。

离线转写不显示确认气泡、不输入活动窗口、不写普通识别历史，也不读取、上传或更新个人语境记忆。
`--output` 写入指定文件并覆盖其原有内容。

诊断日志写入 stderr，转写正文和其他命令结果保留在 stdout；可直接将
`viberwhisper convert input.wav > output.txt` 的标准输出作为正文文件。
分享日志前仍需检查内容；应用仅对 HTTP STT 的 endpoint 日志和网络错误移除 URL 凭据，
不保证第三方响应正文或额外启用的依赖调试日志不含敏感信息。

## 独立开发工具 prompt-lab

桌面程序不包含评测命令。开发时可在仓库根目录单独运行工具。

```bash
cargo run --locked --manifest-path prompt_lab/Cargo.toml -- --help
cargo run --locked --manifest-path prompt_lab/Cargo.toml -- record --help
cargo run --locked --manifest-path prompt_lab/Cargo.toml -- evaluate --help
```

`prompt-lab` 提供录音采集、参考文本校正、数据集验证、全量重跑和编码代理语义复核。
完整命令及评分流程见[贡献指南](../CONTRIBUTING.md#stt-prompt-回归调试)，数据格式见[Prompt-lab 架构](architecture/prompt-lab.md)。
Realtime 的临时提示词覆盖与场景评估见[Realtime 回归说明](dictation.md#离线转写与-prompt-回归)。
采集仍使用 HTTP raw-STT。普通评估以 1 倍速 WAV 输入复用桌面 HTTP/Realtime 识别与收尾，
只读取得个人记忆初态，确认学习仅写临时副本；先准备隔离配置，再保存候选并重载后装配服务，不写主配置。
候选只覆盖音频提示词；Realtime 同时清除组件和退役短版，所有段长使用同一字面全文，HTTP 空候选省略 prompt。
`--realtime-cases` 保留独立的冻结时钟诊断合同，不读取个人记忆，不能与普通评估直接比较。
