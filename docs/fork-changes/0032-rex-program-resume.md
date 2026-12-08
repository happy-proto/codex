# 0032 Rex 终端程序恢复

交互式 `codex` 支持 Rex 的 [OSC 7577 0.5](https://www.superlogical.com/rex/docs/build/program-resume)。
Rex 可以在重启服务器后以 `codex resume <UUID>` 恢复 pane 的主会话。

- CLI 在进程入口读取 `OSC7577_TOKEN`，由上游 arg0 入口保护进程并清理环境变量，再在进程内交给 TUI。子进程环境、日志以及 OSC 报文均不携带 token。
- TUI 在主会话已有本机 rollout 时上报恢复命令和目录。切换到不可恢复的目标会撤销旧记录。用户明确退出时撤销记录，PTY 输入断开和终止信号保留记录。从 job control 挂起回到前台时重发。
- 命令以裸名称 `codex` 启动，目录由独立的 `cwd` 字段提供。只在当前 PATH 的 `codex` 指向当前运行的 CLI 时登记。恢复时按新 shell 的 PATH 查找可执行文件，并采用正常的本机后端选择。自定义 `CODEX_HOME`、显式后端、远端与 Cloud 会话以及无法重建的启动配置暂不登记。
- 普通启动上报 `codex resume <UUID>`，符合 Rex 内置规则。显式使用 YOLO、`--no-alt-screen` 或 `--model`（`-m`）时，将对应参数按原顺序附在 UUID 后，保留启动行为。Fish 函数等包装器追加的参数由 Codex 解析后上报。Rex 需要在其 `init.lua` 中为要自动恢复的参数配置对应的信任规则。

```lua
rex.set("resume.trust.codex.flags.--dangerously-bypass-approvals-and-sandbox", "keep")
rex.set("resume.trust.codex.flags.--no-alt-screen", "keep")
rex.set("resume.trust.codex.flags.--model", { "keep", values = 1 })
rex.set("resume.trust.codex.flags.-m", { "keep", values = 1 })
```

实现入口是 `codex-rs/cli/src/lib.rs`、`codex-rs/tui/src/program_resume.rs` 和 TUI 主事件循环。
启动目标是远程后端或唯一选中的执行环境为远程时，不上报本机恢复命令。选中多个执行环境时，上游不提供默认环境，恢复目录取本机主会话的目录。
上游从 `0.177.0-alpha.1` 起也提供 OSC 7577。Fork 沿用 Rex 的裸命令与启动参数约定，复用上游的启动凭据保护。保持会话格式和现有 resume CLI 兼容。发布 CI 运行 `program_resume` 模块测试。更新时检查参数逐项编码、超限后撤销旧记录、主动退出和 PTY 断开的区别。
