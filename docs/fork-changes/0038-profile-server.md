# 0038 独立 profile 服务与跨实例委派

共享历史只能证明会话曾经存在。默认 daemon 未加载另一个 profile 的模型提供方，
不能代替正在运行的实例恢复目标。向队列写入也无法给出已受理的回合 ID。

## 启动与退出

- Unix 启动器可设置 `CODEX_FORK_PROFILE_SERVER=<名称>`，再调用
  `codex --profile <名称>`。例如 upkeep 使用 `opencode-go`。
  标记与当前 profile 相符、仅因 profile 选择内嵌服务的本机交互启动才创建子进程。
  显式远端、云端、`--no-daemon`、独立执行器、工作负载身份、OSS、绕过 hook 信任
  和非交互命令保留原来的启动路径。
- [CLI](../../codex-rs/cli/src/lib.rs) 的 `codex app-server --profile <名称>`
  复用现有 profile 加载器。子进程继承最终工作目录、配置覆盖和严格模式，
  不写默认配置，不注册托管 daemon，不启用远程控制。
  [TUI 启动](../../codex-rs/tui/src/startup_orchestration.rs) 仅将自己启动并验证的
  socket 作为本地服务连接，不改变普通自定义 `--remote` 的权限语义。
  本机线程参数沿用本地目录、模型、沙箱和审批设置，MCP 由所选 profile 提供。
- [生命周期](../../codex-rs/tui/src/profile_server.rs) 使用私有目录
  `$CODEX_HOME/profile-servers` 下随机 UUID 命名的 socket 别名。监听文件位于上游
  受保护目录。TUI 持有管道写端，关闭或崩溃后子进程从 EOF 得知退出，
  先请求排空，超时后强制退出。下一次启动清理可验证且已拒绝连接或失去目标的别名。
  不从文件读取 PID 杀进程。退出前应等待重要任务完成。

## 定位与送达

[会话命令](../../codex-rs/tui/src/session_task_commands.rs) 仅对隐式连接的
`read`、`send`、`wait` 及 `create` 的来源查找实例。显式 `--remote` 始终只使用指定连接。
有独立实例时校验本地 socket 派生路径、所有者、目录和服务端报告的主目录。
并行读取各服务的 `thread/loaded/list`，按目标 ID 选取唯一持有者。探测不完整时仅允许读取或等待已明确定位的目标。多处同时加载时
拒绝猜测。未命中沿用默认 daemon 及原恢复逻辑，默认 daemon 不在线时仍可操作已命中的目标。

发送时在来源所属服务核实会话，在目标所属服务沿用带来源标记的 `turn/start`。
保留服务端回合 ID。连接丢失不转发重试，先读回再决定是否重新发送。
[等待](../../codex-rs/tui/src/dynamic_tools.rs) 按目标复用已选连接，
混合等待仍按原顺序、同一时间预算和逐目标游标判断唤醒。等待过程中不自动迁移连接。
沙箱拦截 socket 时沿用已有命令审批，不修改沙箱白名单。

## 验证与同步

- `codex-cli` 的 `app_server_daemon` 测试用 `task_read_and_send_to_an_empty_thread_by_id`
  筛选单实例和双实例。隔离主目录及两个模拟模型，验证首轮、双向来源、回合 ID、混合游标、
  显式连接及退出后默认服务可用。TUI 的 `session_task_commands` 测试检查归属歧义。
- 启动器验收使用临时主目录和伪终端，核对目录、模型、MCP 及正常退出和意外终止后的监听文件。
- 上游变更时复核 profile 加载、Unix socket 别名验证、启动目标分类、退出信号和等待快照。
  若上游提供等价实例发现，优先移除本地路由。共享存储没有新增表、迁移或会话字段。
