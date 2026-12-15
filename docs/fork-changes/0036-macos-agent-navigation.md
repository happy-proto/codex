# 0036 macOS 子代理切换快捷键

状态：维护中。

## 动机与实现

Rex 和 Ghostty 等终端即使启用增强键盘协议，也可能将 Option + 左右方向键映射为
Alt+B/F。上游仅在传统键盘模式下兼容这种映射，导致增强模式下无法切换子代理。

在 `codex-rs/tui/src/app/input.rs` 中，快捷键预判和实际切换共用
`agent_navigation_direction`。输入框无文本（含待处理输入）时，两种键盘模式均允许
`multi_agents.rs` 的 macOS 兼容匹配。直接按 Alt+B/F 也会切换到上一个或下一个代理。
有草稿时保留按词移动，沿用弹窗和覆盖层限制。其他平台继续只识别原有方向键。

## 验证与上游同步

- `app/tests/key_chords.rs` 的 `agent_word_motion_respects_drafts_in_both_keyboard_modes`
  覆盖两种键盘模式、平台差异及有无草稿。
- 在 macOS Rex 中从主会话按 Option+右进入子代理，按 Option+左返回。
  输入多个单词后再试，确认只移动光标。
- 上游若调整快捷键优先级或终端能力判断，核对预判与切换是否一致。
  若已兼容增强模式下的按词映射，可移除本差异。
