# 0035 CLI 定时任务

上游 [Issue #40500](https://github.com/openai/codex/issues/40500) 提出在通过 SSH 访问的远端主机上直接使用 CLI 调度任务的需求。

`codex schedule` 管理计划、立即触发和运行历史。`codex schedule list` 默认以 YAML 显示活跃计划。加 `--all` 查看所有状态，加 `--json` 切换输出格式。原来读取全部计划 JSON 的脚本可用 `codex schedule list --all --json`。其它子命令仍输出 JSON。

内置 `codex-schedule` 从自然语言使用相同入口，内置 `codex-session` 负责读取和接手普通会话。

开发者技能目录默认省略描述时，仍为内置 `codex-schedule` 保留触发说明。说明覆盖稍后执行、提醒、重复检查和定时续接会话，并区分当前回合内等待已经启动的操作。目录原有的可见性和元数据预算仍生效。

常驻 app-server daemon 运行唯一调度循环，使用自己的控制 socket 复用普通会话启动和恢复流程。Fork 专用实验 RPC 位于 `fork/schedule`。计划和运行记录保存于 Unix 用户目录下受沙箱保护的 `.codex-daemon-data`，按 `CODEX_HOME` 隔离，不占用上游持久化对象和迁移编号。运行记录链接普通会话及回合。

支持带偏移的单次触发、固定间隔、指定 IANA 时区的每日或工作日触发。过期处理支持最近一次、跳过和宽限期。相同计划的自动触发避免积压。daemon 重启后重新排队尚处于准备阶段的运行，暂停可能已提交但结果不确定的计划。

新会话默认使用只读沙箱，可选择 managed worktree。执行主机已有的显式 ExecPolicy Allow 规则仍按 Codex 的原有规则生效。绑定会话沿用其设置，通过 Core 的原子空闲提交防止向正在执行的回合注入输入。空闲启动成功时保留 Core 分配的用户消息 ID。目标会话缺失或归档时暂停计划。条件结束由成功完成的回合返回结构化结果触发。远程 CLI 必须连接执行主机的 daemon。

TUI 的 `/schedule` 即时查询当前会话的待执行计划，显示名称、等待状态、下次触发的本地时间和计划 ID。原生状态栏约每 10 秒刷新，左侧的 `◷ 2 pending` 表示两个计划，没有待执行计划时自动隐藏。关闭状态栏或使用自定义状态栏时仍可用命令查询。提示不拦截退出或归档。

`fork/schedule` 的 `pending` 查询在同一读事务中核对计划和未结束的运行，按计划计数。保留尚有下次触发的活跃计划，以及当前修订下排队、延后、准备或提交中的运行。一次性计划开始执行后移出列表，周期计划仍有下次触发时保留。查询失败时保留上次成功的计数，命令显示错误。

绑定会话的运行在 TUI 以可展开的记录显示。标题用主题强调色显示时钟图标和 `Scheduled run` 标签，并突出已有的计划名称。触发时间以弱化样式放在标题末尾，有状态时跟在状态之后。结构化结果的摘要用细左边线标记，换行后沿用边线；失败和中断的状态文字单独着色。展开后可读本轮指令和停止条件，原始 transcript 仍提供协议文本。

## 入口与验证

- `codex-rs/cli/src/schedule_cmd.rs` 提供 CLI。
- `codex-rs/app-server/src/fork_schedule.rs` 和同名目录实现调度、日历和独立存储。
- `codex-rs/skills/src/assets/fork-native/codex-schedule/SKILL.md` 提供内置入口。
- `codex-rs/ext/skills/src/render.rs` 保留内置调度入口的触发说明。目录渲染测试覆盖默认省略描述时的表现。
- `codex-rs/tui/src/chatwidget/schedules.rs` 负责查询和提示。存储测试覆盖会话隔离、暂停和到点后的状态变化，TUI 测试检查迟到响应及提示的显示与清除。
- `codex-rs/tui/src/history_cell/scheduled_run.rs` 定义运行记录，显示测试覆盖旧记录、状态着色和窄视口摘要换行。
- 用 CLI 集成测试验证常驻 daemon 经过重启后触发新会话及 heartbeat，并核对列表的默认状态筛选、`--all` 及两种输出格式。日历单元测试覆盖错过触发与 DST。

同步上游时核对 daemon 生命周期、会话归档读取和原子提交接口。保留 fork RPC 命名空间与独立数据库。
Linux 的 bubblewrap 启动器与常驻沙箱 helper 使用同一挂载计划，二者都按上游的挂载别名解析保护调度数据目录。
