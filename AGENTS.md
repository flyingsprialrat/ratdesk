# AGENTS.md（RatDesk 仓库入口）

本文件适用于整个仓库，供在此项目中工作的 AI 编码助手与开发者阅读。
开始任何开发任务前，先按下方「任务路由」按需加载对应规范 Skill，**不在本文件重复复制各 Skill 正文**，避免多处规则漂移。

## 仓库概览

- `pc/`：Windows / Linux（X11）双平台被控端与控制端，核心为单文件 [pc/ratdesk.py](pc/ratdesk.py)（纯 Python 3.8+ 标准库）。
- `android/`：纯 Kotlin 安卓控制端（`android/app/` 界面层 + `android/protocol/` 协议与自测层），与 PC 端逐字节兼容 `PROTO_VER = 2`。

## 任务路由

- **开始任何会改动仓库的任务前（Issue 查重、新建与认领）**：先读 [git-workflow](.agents/skills/git-workflow/SKILL.md) 的「Issue 先行与认领」
- **创建、迁移、更新或审查架构决策笔记（`.agents/notes/`）**：先读 [agent-notes](.agents/skills/agent-notes/SKILL.md)
- **记录、检索、回写缺陷台账或轮次测试索引（`docs/bug-records/`）**：先读 [bug-record](.agents/skills/bug-record/SKILL.md)
- **提交 PR 前代码自审或独立审查 diff / 分支**：先读 [code-review](.agents/skills/code-review/SKILL.md)
- **分支选择、原子提交、安全推送、worktree 隔离与 PR 交付**：先读 [git-workflow](.agents/skills/git-workflow/SKILL.md)
- **编写开发计划、开发日志、协议文档与文档链接体检**：先读 [project-docs](.agents/skills/project-docs/SKILL.md)
- **起草面向用户的版本发版说明与发布前校验（`docs/releases`）**：先读 [release-notes](.agents/skills/release-notes/SKILL.md)
- **编写或审查测试代码、异步/并发测试稳定性与静态扫描**：先读 [stable-tests](.agents/skills/stable-tests/SKILL.md)

> 改代码前先按关键词检索 `.agents/notes/implemented/` 中与当前模块相关的决策笔记（不要全文通读）。
> 若本次改动包含明显架构/产品取舍、被否方案或长期约束（含防回归缺陷修复），须在宣布完成前同步新增或更新对应决策笔记。

## 全局红线

- **语言约定**：使用简体中文回复与编写项目文档；代码标识符、路径、命令与专业术语保留真实拼写。
- **诚实交付**：只有真实运行过的验证才能报告为「通过」；未运行的检查必须如实写明「未运行及原因」，不得猜测或省略。
- **PC 端零外部依赖**：`pc/ratdesk.py` 必须保持纯 Python 3.8+ 标准库单文件实现（系统集成优先通过标准库或 `ctypes` 调 Win32/X11 API），严禁引入第三方 Python 包；其他模块写通用工具能力前也先确认标准库或既有依赖是否已提供。
- **跨端协议逐字节兼容**：PC 端（`pc/ratdesk.py`）与 Android 端（`android/protocol/`）共用 `PROTO_VER = 2` 及帧空间坐标约定；凡涉及握手、认证、帧流编解码、输入事件、能力协商（`caps`）或中继协议改动，必须双端同步核对兼容性。
- **Android 路径与构建约定**：Windows 下 Android Gradle Plugin 拒绝非 ASCII 工程路径，统一使用 [android/build_apk.bat](android/build_apk.bat) 与 [android/run_check.bat](android/run_check.bat) 在 ASCII 临时目录构建或自测。
- **显式失败处理**：不吞异常、不用异常控制正常业务流；错误需带上下文处理或上抛，对外错误信息可执行且不泄露内部堆栈与敏感值。
- **敏感信息零入库**：严禁在代码、日志、测试夹具、文档、提交信息中写入真实连接密码、中继密码、私钥/证书、Token、公网/内网真实凭据或隐私数据。
- **进程与临时资源精准清理**：除非用户明确要求保留，本次任务中启动的任何本地被控端、中继、测试进程与临时目录，必须在任务结束前关闭并确认无残留；遵循 `ratdesk stop` 原则，只停止本次任务自己启动或核验确属 RatDesk 的进程，严禁按 `python.exe` 等通用进程名批量查杀。
- **Issue 先行与认领**：会改动仓库的任务开工前，先在主仓库 `flyingsprialrat/ratdesk` 查重并显式指定 `--repo`（不落到 fork）：无对应 Issue 须先按 Issue 模板新建并认领，已有 Issue 须确认认领状态；被他人认领且在推进的任务不得开工，先向用户报告。认领以 Issue 评论为准（约定格式 `/claim`）；仅用户在当前任务明确要求跳过时可豁免。审查时 PR 未关联 Issue 或未见认领记录，按 P2 流程缺口报告，不作为阻塞项。
- **Git 与 PR 授权边界**：
  - 本仓库采用单主干默认目标分支 `main`（主仓库为 `flyingsprialrat/ratdesk`，通过 fork 协作时推送前须核实来源仓与目标仓）。
  - 未经用户明确要求，不自动执行 `git commit` 或 `git push`；**新建 PR、重开 PR 或向已有开放 PR 推送新提交前，先向用户确认目标仓库、来源分支、目标分支与操作**。
  - 合并 PR、强推、改写已发布历史、打远程发布 tag 或发布线上 Release 均需另行明确授权。
- **冲突解决顺序**：用户当前明确请求 > 现行代码与自动化测试体现的约束 > 正式跨端协议契约（`PROTO_VER = 2`）与已落地决策笔记 > 未确认提案。

## 最小验证矩阵

日常开发按改动范围跑最小验证，准备发版/提审时按影响范围跑完整验证（未运行的项须如实说明原因）：

| 改动类型 | 最小验证命令 |
| :--- | :--- |
| 决策笔记（`.agents/notes/`） | `node .agents/skills/agent-notes/scripts/verify-agent-notes.mjs` |
| 文档与链接（`README.md`、`AGENTS.md`、`.agents/`、`docs/`、`.github/`） | `node .agents/skills/project-docs/scripts/check-docs-links.mjs` |
| 测试代码稳定性静态扫描（原版支持 TS/Java/Rust/Swift/Go；Python/Kotlin 测试按 `stable-tests` 红线人工自查） | `node .agents/skills/stable-tests/scripts/verify-test-stability.mjs` |
| PC 端语法检查（`pc/ratdesk.py`） | `python -m py_compile pc/ratdesk.py`（涉及画面/输入/拖拽回归时结合 `RATDESK_AUTOTEST_LOCAL=host:port:pw` 本地自连验证） |
| Android 端构建（`android/`，需 JDK17 + Android SDK 34） | `android\build_apk.bat` |
| Android 协议自测（`android/protocol/`，需连接运行中的被控端） | `android\run_check.bat <ip> <port> <密码> [画质]` |
