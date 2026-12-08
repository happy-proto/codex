# Fork 开发

本仓库是个人 fork `happy-proto/codex`。同步或分析上游 alpha、补写中文发布说明时，使用 [上游同步 skill](.agents/skills/codex-upstream-sync/SKILL.md)。
修改 fork、维护改造记录、单独发布或安装时，使用 [维护 skill](.agents/skills/codex-fork-maintenance/SKILL.md)。

- `origin` 指向 `happy-proto/codex`，`upstream` 指向 `openai/codex`。
- `main` 是唯一长期分支和默认分支，保存上游基线与全部自有改动；直接在此维护，
  不建立长期功能分支、PR 或 stack。确需临时验证分支或 worktree 时，完成后清理。
- `scripts/fork/upstream-tag` 记录选定的已发布上游 alpha；同步时将自有提交 rebase 到新 tag，
  不使用 GitHub 的 Sync fork 合并上游，也不直接跟进移动的 `upstream/main`。
- 用 `git diff "$(cat scripts/fork/upstream-tag)" HEAD` 核对实际改动，维护索引见 [编号改造记录](docs/fork-changes/README.md)。
  每个改造点对应一个 `NNNN-主题.md`，说明动机、实现、代码入口、验证和同步上游的注意事项。
  修改现有改造时同步更新对应记录；新增改造使用下一个编号，编号不重用。
  日常上游同步遇到吸收或移除的改造时保留记录并标明状态，不让文档误报仍有差异。
- 明确要求重新整理提交历史时，将全部仍有效的 fork 改造按一个改造一个提交重组，
  清除已替代、已移除或被上游吸收的改造记录，按当前索引顺序连续重编号并更新引用。
  具体操作见 [历史整理](.agents/skills/codex-fork-maintenance/references/history.md)。
  用户指定保留已发布提交或约束整理范围时，以当次要求为准。
- 编号改造记录只保留长期有效的行为、验证依据和维护约束，不因每次同步或 rebase
  追加版本专属的冲突处理、临时排错或执行流水；这些过程信息放在当次交付说明中。
  同步改变改造的实际语义、长期维护要求，或使其被上游吸收、移除时，才更新对应记录；
  不把单次合并冲突写成长期约束。上游吸收、移除的版本仍应记录，便于判断改造状态。
- 按改造点组织清晰的英文 Conventional Commits；不再设置每个 PR 的提交数约定。
  编号对应当前改造点，不绑定分支、PR 或固定 commit SHA。提交、推送和历史改写遵循当前任务授权。
- 保留上游许可证和声明，不新增 i18n；不为了方便 fork 维护而改变上游 API。
- 保持上游持久化格式原样。Fork 与对应上游版本应能交替读写同一份共享数据；
  会话记录、附件、已有 SQLite 表和迁移沿用上游定义。Fork 专用数据可写入独立文件或独立命名的附加表，
  附加表独立管理，避免改动上游对象、占用上游迁移编号或要求上游理解 fork 字段。
- 功能裁剪以实测构建收益和长期上游同步成本为依据，优先采用修改集中、维护成本低的方案。
  不为少量耗时收益大范围删除上游功能或增加复杂条件分支。
- 沿用 Rust/Cargo/just 工具链。全量或其它重型测试交给 GitHub Actions，未经用户明确要求不在本地执行。
- Fork 自有 Python CLI 使用 uv 管理的 PEP 723 可执行入口，最低 Python 版本为 3.15；
  按 `uv-cli-creator` 维护，合理使用新版本语法与标准库。脚本测试入口为 `scripts/fork/run_tests.py`。
- 仅默认分支允许保存编译和下载缓存、发布产物；其它分支手动验证只读取缓存。
  上游完整 CI 与历史实验 workflow 保持禁用，只启用自有发布工作流。
- Fork 自有维护说明使用中文；用户另行要求 PR 时，标题和正文用中文，commit message 用英文。

## 维护本文件与 skill

- 仓库通用规则集中在 `AGENTS.md`；维护 skill 引用本文件，只保留任务入口和具体操作方法，
  不重复已在本文件定义的规则，包括 skill 的参考文件。
- Fork 自己新增或修改的文档、维护说明使用中文，方便识别来源；上游原有说明保持英文。
  同一文件包含两者时保留清晰边界，不翻译未修改的上游内容。
