# 改造记录和日常交付

先读 [AGENTS.md](../../../../AGENTS.md) 和 [编号索引](../../../../docs/fork-changes/README.md)，
确认 `origin` 指向 `happy-proto/codex`、默认分支为 `main`，再 fetch 并核对本地与远端状态。

以 `git diff "$(cat scripts/fork/upstream-tag)" HEAD` 和当前源码确认差异，不把旧 PR 描述或文档当作行为证据。
已有改造从索引找到对应记录，修改代码时同步更新动机、实现边界、入口和验证信息；
新改造按仓库约定分配编号，检查本次历史整理以来已删除的编号，用中文描述最终行为，避免记录临时调试过程。
有相关上游 Issue 时，核对正文后在对应记录中保留链接，说明与本改造重合的行为及范围差异。
记录维护注意事项，编号不绑定 commit SHA。后续修正继续更新原文件。

本轮包含上游同步时，按 [同步与发布](../../codex-upstream-sync/references/upstream-sync.md) 确定上游 alpha 候选。
在 `main` 完成已授权的代码和文档变更，做与风险匹配的检查；
提交前核对范围，使用英文 Conventional Commit，保留用户已有改动。
没有 PR 创建步骤，不运行 `gh stack`；只有用户另行要求时才创建 PR。

推送前保存远端期望 SHA。普通更新使用快进推送；
同步上游需要改写历史时，先演练并验证，再使用明确旧 SHA 的 force-with-lease。
推送后核对远端 `main`、默认分支和最新提交的 CI；不把排队或运行中当作通过。

文档只证明维护记录存在。代码、CI、发布产物和本机安装分别验收并报告。
