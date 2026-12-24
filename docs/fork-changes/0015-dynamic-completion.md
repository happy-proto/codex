# 0015 Shell 动态补全

Shell 在按 Tab 时调用当前安装的 Codex，根据 CLI 参数定义补全子命令、选项和枚举值。
`resume` 和 `fork` 仍可补全 `--last` 等选项，不查询会话数据库，也不提供会话名称或 ID 候选。

## 启用

`codex completion fish` 输出以下注册入口。已有相同配置的 Fish 用户无需修改。

```fish
COMPLETE=fish command codex | source
```

Bash 在 `.bashrc` 中使用 `source <(COMPLETE=bash codex)`。
Zsh 在 `compinit` 之后使用 `source <(COMPLETE=zsh codex)`。
这两种 Shell 的 `codex completion <shell>` 仍生成静态脚本，避免同时加载两种注册方式。

## 实现与验证

[CLI 入口](../../codex-rs/cli/src/lib.rs) 在 arg0 分发前调用 `clap_complete::CompleteEnv`，
直接使用 `MultitoolCli::command`。依赖需要启用 `unstable-dynamic`。
[集成测试](../../codex-rs/cli/tests/completion.rs) 检查 Fish 注册脚本、子命令和选项候选，
并确认动态补全不会在空的 `CODEX_HOME` 下创建文件。
