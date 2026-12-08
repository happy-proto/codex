---
name: codex-upstream-sync
description: 将 happy-proto/codex 同步到已发布的上游 alpha，验证并提交推送同步结果，跟进 Actions 和 GitHub Release，更新中文发布说明。也用于只读评估候选 alpha 或补写指定版本的发布说明。
---

# 同步 Codex 上游

先读 [仓库约定](../../../AGENTS.md) 和 [同步与发布](references/upstream-sync.md)。

默认同步到最新已发布的上游 alpha。核对 fork 改造、内置第三方 skills 和内置会话工具的发布门槛，
提交并推送同步结果，跟进对应 SHA 的 Actions，验收实际发布的 GitHub Release、平台包和发布清单，
更新并回读中文发布说明。当前基线已是最新且无需新提交时，验收已有的对应 Release。

用户指定候选版本或交付范围时遵循其要求。只读评估时检查候选版本和影响，保留当前基线。
单独补写发布说明时处理指定 Release。本机安装单独授权。
