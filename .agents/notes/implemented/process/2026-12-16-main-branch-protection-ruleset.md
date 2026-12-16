# Agent 笔记：为 `main` 分支建立零绕过 PR 与 CI 自动化门禁

状态：已实现

## 先说结论

主仓库 `flyingsprialrat/ratdesk` 的 `main` 分支启用 GitHub 仓库规则集（Repository Rulesets，一种可声明式管理的分支保护规则）门禁：**包括仓库管理员在内，任何人都不能直接向 `main` 推送、强推或删除分支**；所有改动必须走 Pull Request，合并前必须同步最新 `main`（允许把 `main` 合入工作分支），并通过全部必选 CI 自动化检查后才允许合并。开发与维护记住三件事：一是远端规则以仓库内的 `.github/rulesets/main-protection.json` 为唯一真源；二是远端只锁定 3 个稳定检查项（`CI Required Gate`、`Verify Docs Links`、`Verify Agent Notes`），后续在 `.github/workflows/ci.yml` 新增自动化测试任务只需接入 `ci-gate`，无需再找管理员改远端规则；三是任何协作者都可以运行 `apply-main-protection.mjs --check` 只读核验远端配置是否发生漂移。

## 问题

此前主仓库 `flyingsprialrat/ratdesk` 的 `main` 分支没有启用任何服务端分支保护（`protected: false`、`rulesets: []`）。虽然仓库已经具备多端测试、85% 覆盖率门禁（含 PR 增量覆盖率）、测试稳定性静态扫描、文档链接体检与决策笔记校验，但这些检查仅作为提示信息展示，无法阻止以下风险：

- 有写权限的协作者或管理员误操作直接 `git push` 到 `main`，绕过全部 PR 自动化测试与增量覆盖率校验；
- PR 在某项 CI 检查失败（例如 `PR Diff Coverage Gate (>= 85%)` 未通过）或落后于最新 `main` 导致语义冲突时，仍可被直接点击合并；
- 仅在 GitHub 网页手工点选的保护规则不可见、不可评审，也无法自动发现远端被人误改导致的规则漂移。

## 决策

本仓库采用「**CI 聚合门禁 + 声明式 Repository Ruleset（零绕过）+ 跨平台校验/部署脚本**」的组合方案，并按两阶段上线：

1. **在 `.github/workflows/ci.yml` 新增聚合检查 `CI Required Gate`**：
   - 新增 `ci-gate` 作业（显示名 `CI Required Gate`），显式声明 `if: always()` 并依赖本工作流全部必选作业（`pc-tests`、`pc-coverage-gate`、`android-build-and-test`、`frontend-tests`、`diff-coverage-gate`、`test-stability`）。
   - 在执行步骤中逐项校验上游作业结果：全事件作业必须为 `success`；仅在 PR 触发的 `diff-coverage-gate` 在 `pull_request` 事件下必须为 `success`（非 PR 事件允许 `skipped` 或 `success`）。任何一项不满足即返回非零退出码。
   - **关键防绕过约束**：`if: always()` 不可删除。若省略该条件，上游作业失败会让聚合检查变成 `skipped`，而 GitHub Ruleset 会将 `skipped` 的必选检查视为放行。
2. **使用 GitHub Repository Rulesets 实现「含管理员在内零绕过」**：
   - 规则真源落在 `.github/rulesets/main-protection.json`，精准作用于默认分支 `~DEFAULT_BRANCH`（即 `main`），且 `enforcement: "active"`。
   - `bypass_actors: []`：绕过名单保持为空数组，包括仓库 Owner 与 Admin 在内无人可以直接推送 `main` 或跳过失败 CI 强制合并。
   - 启用 `deletion`（禁删 `main`）与 `non_fast_forward`（禁强推）。
   - 启用 `pull_request`：`required_approving_review_count: 0`（在零绕过前提下，若设为 1 会导致单人维护者或管理员因无法审批自己的 PR 而被锁死），`required_review_thread_resolution: false`，保留 `merge`、`squash`、`rebase` 全部合入方式，且**不启用** `required_linear_history`（确保开发者可以随时将最新 `main` merge 回工作分支）。
   - 启用 `required_status_checks`：开启 `strict_required_status_checks_policy: true`（合入前分支必须同步最新 `main` 并基于最新代码通过 CI），仅锁定 3 个稳定检查项，且全部绑定 GitHub Actions 官方应用 ID（`integration_id: 15368`），防止第三方状态上报伪造同名检查：
     - `CI Required Gate`（来自 `.github/workflows/ci.yml`）
     - `Verify Docs Links`（来自 `.github/workflows/verify-docs.yml`，无 `paths` 过滤）
     - `Verify Agent Notes`（来自 `.github/workflows/verify-agent-notes.yml`，无 `paths` 过滤）
3. **提供声明式核验与部署脚本**：
   - 新增 `.github/rulesets/apply-main-protection.mjs`（纯 Node.js 标准库，通过 `gh` CLI 通信）与配套单元测试 `.github/rulesets/apply-main-protection.test.mjs`。
   - `--dry-run` 校验本地 JSON 规范并输出完整 API Payload 与人工交接指引；`--check` 允许任意协作者只读比对远端 Ruleset 是否缺失或漂移；`--apply` 要求主仓库 `ADMIN` 权限，并在默认前置确认 `CI Required Gate` 已出现在默认分支后再幂等写入并回读核验。
4. **两阶段上线顺序**：
   - 先通过 PR 将 `CI Required Gate` 与 `.github/rulesets/` 合入 `main`，待主干成功产出 `CI Required Gate` 检查后，再由主仓库 `ADMIN` 执行 `--apply` 激活远端 Ruleset，避免新检查尚未存在时锁死所有 PR。

### 正确做法

- 所有改动从最新 `main` 切出任务分支，提 PR 到 `flyingsprialrat/ratdesk` 的 `main`；若 PR 落后于最新 `main`，将 `main` 合入工作分支（或点击 GitHub 的 Update branch）并等待 3 项必选检查全绿后合并。
- 未来为 Rust workspace（`crates/`）新增 CI 检查作业时，把新作业名加入 `.github/workflows/ci.yml` 的 `ci-gate.needs` 与 `check_required` 列表，无需改动远端 Ruleset。
- 变更远端保护策略时，先通过 PR 修改 `.github/rulesets/main-protection.json`，合入后由主仓库 Admin 执行 `node .github/rulesets/apply-main-protection.mjs --apply --repo flyingsprialrat/ratdesk`。

### 不要这样做

- 不要在 GitHub 网页端临时添加 Admin 进 Ruleset 的 Bypass list，也不要手工勾选散装子作业导致远端与 `.github/rulesets/main-protection.json` 漂移。
- 不要删除 `.github/workflows/ci.yml` 中 `ci-gate` 的 `if: always()`，也不要给 `verify-docs.yml`、`verify-agent-notes.yml` 或 `ci.yml` 添加 `paths` 过滤，否则未触发的 PR 会永久卡在 `Expected` 或被 `skipped` 绕过。
- 不要把 `required_linear_history` 误开到本 Ruleset 中，否则开发者把 `main` 合入工作分支后将无法常规合并。

## 考虑过的备选方案

### 备选方案一：在 Ruleset 中直接逐一勾选全部 9 个散装 CI 作业

优点是不需要修改 `.github/workflows/ci.yml`，配置当天即可直接生效。未采用是因为每当 CI 调整矩阵平台、重命名作业或新增 Rust workspace 测试作业时，都必须找仓库管理员手工同步修改远端 Ruleset，且在 PR 合入前会出现新旧检查名切换窗口，极易造成临时阻塞或漏保护。

### 备选方案二：使用经典 Branch Protection Rules（勾选 Include administrators）

优点是开发者界面最熟悉。未采用是因为经典分支保护在 REST API 中结构零散，不利于用单个声明式 JSON 纳入仓库版本控制与自动化漂移比对，且 GitHub 官方已将 Repository Rulesets 作为现代标准能力，支持直接导出导入与细粒度 `integration_id` 校验。

### 备选方案三：开启强制 1 人 Approve（`required_approving_review_count: 1`）

优点是能强制双人复核。未采用是因为本方案要求 `bypass_actors: []`（管理员也不能绕过），而 GitHub 不允许 PR 作者审批自己的 PR；在当前小团队/单人高频推进阶段，若强制 1 人审批会导致维护者与管理员自己的修复 PR 无人可批、直接卡死交付节奏。

### 备选方案四：开启强制线性历史（`required_linear_history`）

优点是 `git log` 呈单线更整洁。未采用是因为团队日常允许通过 `git merge main` 将主干最新提交合入工作分支以同步最新基线并解决冲突，强制线性历史会直接拒绝这类合并，增加不必要的 rebase 摩擦。

## 后果

- **收益**：彻底杜绝含管理员在内的直接推送 `main` 与带红 CI 强行合入；远端门禁配置可审查、可测试、可核验漂移；新增 CI 检查项只需维护 `ci.yml` 聚合门禁即可自动生效。
- **代价**：主仓库管理员在极少数紧急修复场景也必须走 PR 跑通 CI（遇到 GitHub Actions 全局故障等极端情况时，须由 Admin 在网页端显式停用/调整 Ruleset，留下审计记录）；PR 合入前若主干有新提交，需再同步一次 `main` 并等待 CI 跑完。
- **需要重新评估的触发条件**：
  - 当固定活跃维护者达到 2 人以上且需要强制交叉 Review 时，可将 `main-protection.json` 中的 `required_approving_review_count` 提升为 `1`（并按需评估 `dismiss_stale_reviews_on_push`）。
  - 当 Rust workspace 达到主干常态测试阶段时，将 `cargo fmt` / `clippy` / `test` 作业接入 `ci-gate`。
  - 若高频合入导致多 PR 反复重跑 `strict` 检查，可评估启用 GitHub Merge Queue。

## 验证

- `node --test .github/rulesets/apply-main-protection.test.mjs`
- `node .github/rulesets/apply-main-protection.mjs --dry-run`
- `node .github/rulesets/apply-main-protection.mjs --check --repo flyingsprialrat/ratdesk`
- `node .agents/skills/agent-notes/scripts/verify-agent-notes.mjs`
- `node .agents/skills/project-docs/scripts/check-docs-links.mjs`
- `node .agents/skills/stable-tests/scripts/verify-test-stability.mjs --all`

## 适用范围

- `.github/workflows/ci.yml`
- `.github/workflows/verify-docs.yml`
- `.github/workflows/verify-agent-notes.yml`
- `.github/rulesets/main-protection.json`
- `.github/rulesets/apply-main-protection.mjs`
- `.github/rulesets/apply-main-protection.test.mjs`
- `AGENTS.md`
