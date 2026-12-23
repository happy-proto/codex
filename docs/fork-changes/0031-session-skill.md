# 0031 内置会话管理 skill

TUI 的任务 MCP 由各客户端托管。客户端全部退出时，常驻 app-server
仍有会话状态，但模型无法调用这些跨会话工具。新实现将会话操作作为普通
app-server RPC 执行，TUI 可以独立退出或重新连接。

**Breaking change** 交互式 CLI 默认不启动 `codex_tui` 任务 MCP。
模型使用内置 `codex-session` skill 和 `codex task`。依赖旧工具的调用者
可在启动 fork TUI 时使用 `--enable tui_task_mcp`。
已使用 `-c features.tui_task_mcp=true` 的调用也受兼容清单支持。
该兼容开关启用原有客户端托管实现。
支持文件预览的本地 TUI 可单独提供上游 `open_in_codex`，由调用会话所属的 TUI
排队显示文件。本地普通文件由 TUI 按当前用户的读取权限自动预览，大小上限为 8 MiB。
远程文件和超出上限的文件由用户手动打开。只启用预览时，MCP 工具列表和调用分发均只允许预览，
跨会话委派与 managed worktree 继续使用 `codex task`。

`codex task` 默认连接当前 `CODEX_HOME` 的常驻 app-server，
也支持显式选择 `--remote`。任务命令本身不启动服务。存在[独立 profile 实例](0038-profile-server.md)时，
读取、发送和等待可按目标选择本机服务，并在同一实例复用探测时的连接。
受限 shell 连接受保护 socket 时沿用现有命令审批流程。
跨会话发送直接向已加载的普通目标提交带来源的回合。需要恢复时沿用上游 TUI MCP 的历史兼容重试。
创建和发送均使用上游的 `toolOutput.kind = "delegation"` 标记。历史回放和预览复用上游解析，兼容旧版无标记委派。该标记不授予权限。
命令返回服务端受理的回合 ID。同一 app-server 中已加载的普通会话可凭 ID 读取并接收首条委派。
回合查询通过本地 writer 确认 rollout 尚未写入时返回空页，沿用当前回合快照和分页逻辑。
读取不触发写入，列表仍按原有条件从存储查询。发送和创建复用上游的提示词长度校验。
创建会话继承源会话的权限配置和审批策略。目标审批由 app-server 处理。
连接丢失后先检查目标回合再决定是否重试。摘要读取与等待复用 TUI 任务工具的
分页、输出边界、状态判断和游标。Fork 复用任务工具的历史读取和回退逻辑，
保留临时会话属性并排除进行中的回合。归档沿用原工具对调用会话的保护，按 UUID 比较目标。会话列表提供 `codex://threads/<id>` 导航提示，
可在 TUI 中直接打开对应会话。worktree 创建复用现有管理器、任务附件与本地执行环境检查。
`codex task worktree-create` 为当前会话创建并登记 checkout，使用命令执行器跟踪运行状态。
`codex task create --worktree` 创建 checkout 后在其中启动独立会话，并绑定其 worktree 附件。
两条路径均返回可用路径或登记失败时的恢复信息。
创建前用与 TUI 相同的分层项目配置检查来源信任，并核对 daemon 的有效项目配置。
信任检查独立于执行权限解析，避免 CLI 因只能由 daemon 解析的权限配置而拒绝受信任的来源。

- [内置 skill](../../codex-rs/skills/src/assets/fork-native/codex-session/SKILL.md)
- [CLI 操作实现](../../codex-rs/tui/src/session_task_commands.rs)
- [app-server 回合查询](../../codex-rs/app-server/src/request_processors/thread_processor.rs)
- [旧 transport 开关](../../codex-rs/tui/src/app/startup.rs)
- [上游同步检查](../../.agents/skills/codex-upstream-sync/references/upstream-sync.md#内置会话管理-skill-的发布门槛)

验收在隔离 daemon 中创建两个已持久化的会话，退出所有 TUI 后用
`codex task send` 发送并读取目标回合，检查回合内容及来源，并核对
CLI 未创建 MCP 注册或其它 app-server 实例。等待和读回均使用同一 daemon。
CI 还验证两种 worktree 创建命令的参数，以及实际 checkout、任务附件登记、权限与重新连接后的读取。
空会话回归测试验证默认读取返回工作目录和空页，随后委派启动首轮，从目标历史读回委派标记，模拟模型收到消息及来源，
并用默认读取匹配已完成的回合和回复。app-server 测试验证空页读取不会提前写入 rollout。

TUI 文件预览集成测试在任务工具关闭时验证模型调用、调用会话路由、
后台排队和读取权限。

摘要复用上游的路径归属规则。文件和图片的 ownerGroup 只在一次响应中有效，不能用来选择其他会话的执行环境。

## Cloud 引用和后台模型

本地会话通过 TUI 的动态工具 `read_thread` 读取用户在当前会话中选取并提交的 Cloud 引用。关闭任务 MCP 时仍注册该只读工具。沿用上游的会话绑定、登录状态和授权检查，不能用 CLI 指定任意 Cloud ID 代替选取。切换账号后重新选择。

`codex task create` 和 `send` 复用 TUI 的后台访问程序选择逻辑。新建时读取执行端目录配置，继续已有会话时保留目标的 Daybreak 偏好和侧聊限制。校验 `dynamic_tools_tests` 的模型访问限制与 `cloud_task_reads_tests` 的授权边界。
