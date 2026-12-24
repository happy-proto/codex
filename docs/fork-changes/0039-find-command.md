# 0039 会话内搜索命令

默认设置下按 F3 不方便，部分键盘还需要配合 Fn。因此保留 `/find`，
让用户无需改键就能从输入框搜索当前会话。先执行 `/find`，再输入关键词。
命令不接受行内参数。F3 和用户自定义快捷键仍然可用。

## 实现

- `codex-rs/tui/src/slash_command.rs` 注册命令。任务运行中和侧边会话均可用，
  断线时可搜索已经加载的内容。
- `chatwidget/slash_dispatch.rs` 发送本地 `AppEvent::FindTranscript`，
  由 `app/event_dispatch.rs` 调用 `app/input.rs` 的搜索入口。
  全屏模式直接在当前视图搜索，普通滚动模式打开记录阅读器并沿用历史分页状态。

## 验证与同步

`workspace_find_command_opens_search_without_a_key_binding` 由 CI 的 `workspace_` 过滤器运行，
覆盖解绑 F3 后在两种模式下输入命令。手动验证时用 Ctrl+P、Ctrl+N 切换匹配，Esc 退出。
同步时核对上游搜索入口、命令可用条件和侧边会话命令列表。若上游新增同名命令，检查行为后合并。
