# 0006 工作中显式 skill 正文注入

状态：维护中。

## 为什么改

steer 中显式调用 skill 时，补充消息进入上下文，但 skill 正文可能没有加载。
设置 `allow_implicit_invocation: false` 后，模型也不能从隐式目录补找正文。

## 如何改

初始输入与 steer 共用显式 skill 解析、加载、依赖处理和调用事件逻辑。
文本 `$skill` 和结构化附件在下一次模型请求前注入正文；同批消息沿用去重。
只处理被 hook 接受的消息，保留禁用、隐式过滤、Guardian 隔离和宿主显式隔离（SessionIsolation::Explicit），
不重跑 plugin 或 extension 的回合启动流程。
正文加载使用当前 step 的 skill 快照与文件系统访问权限；没有可用快照时不注入，
不回退到绕过当前权限的旧目录快照。
输入收集保留上游的错误返回契约；所选模型不支持上传音频文件时，继续返回明确错误，
不将其转换为普通的 hook 拒绝，也不继续执行该批输入的 skill 注入。
支持音频的模型沿用上游的输入接纳、时长解析及拒绝恢复流程；已接纳输入先记录，
再执行可能等待的音频时长解析，避免中断时丢失已离开队列的输入。
输入过滤复用上游 `recordable_inputs`，正文收集只包含通过过滤及 hook 的用户输入；
提示遥测仍由上游记录入口统一发送，不在收集阶段重复发送。

## 入口和验证

- [采样和 steer 入口](../../codex-rs/core/src/session/turn.rs)、[skill 集成测试](../../codex-rs/core/tests/suite/skills.rs)。
- 历史 red/green：旧实现的 4 个注入用例失败、3 个禁用和未调用用例通过；修复后 7 个用例通过。
  [旧实现 CI](https://github.com/happy-proto/codex/actions/runs/38072026160)、[修复 CI](https://github.com/happy-proto/codex/actions/runs/38071992396)。

## 上游同步

只修复 steer 路径遗漏，不扩展到 skill 名称大小写、点号或 compaction 后调用状态。
测试保留流式响应门控，不能仅证明提示里出现 skill 名称。
上游关联：[Issue #23454](https://github.com/openai/codex/issues/23454)、[Issue #47011](https://github.com/openai/codex/issues/47011)；历史讨论：[PR #19](https://github.com/happy-proto/codex/pull/19)。

通过 [输入记录](../../codex-rs/core/src/session/turn_recording.rs) 返回 hook 接受的用户输入，采样循环只对这批内容解析显式技能。
