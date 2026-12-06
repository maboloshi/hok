# AGENTS.md — `.agents/docs/` 文档规范

本文件是 `.agents/docs/` 的**规则本体**。DSH 会在文件工具触碰本目录下文件时自动加载它，
所以下面的规则常驻生效，不依赖 `[[hok-report-archive]]` 技能被加载。

## R1 双轴归属

每篇文档同时有两个轴：**生命周期**（放哪、是否归档）与**类型**（子目录）。

| 生命周期 | 目录 | 含义 |
|---|---|---|
| 活 | `active/` | 仍在指导当前工作 |
| 活 | `research/` | 调研结论已定，不再驱动计划（但未被取代，故不归档） |
| 活 | `devlog/` | 开发日志：**按月一文件、append-only**（2026-12-06 起；此前 94 条一条一文件为冻结区） |
| 死 | `reports/` | 已被取代 / 已闭环 → **永久冻结** |
| 死 | `legacy/` | 失效提案、上游 issue/PR 草稿与补丁 |

| 类型 | `active/` 下子目录 | 判定 |
|---|---|---|
| 规格 | `active/spec/` | **会被修订**：设计、行为规格、参数契约 |
| 计划 | `active/plan/` | **会被执行掉**：有决策门 / 验收标准 / 提交拆分 |
| 审计 | `active/audit/` | **随修复更新**：对标差距、违规清单、性能基线 |
| 调研 | `research/` | 结论一次性给出，之后只读 |
| 日志 | `devlog/` | 见 R7 |
| 会话输入 | `reports/prompts/` | 交给子代理/会话的 prompt 原文，非文档 |

判定口诀：**会变的进 `active/`（按怎么变选类型），不会再变的进 `research/` 或 `reports/`。**

## R2 命名

全小写 kebab-case；**日期只在"名不副实"时才有意义**，按文档性质分档：

| 文档性质 | 形式 | 例 |
|---|---|---|
| 活文档（持续演进） | `<主题>.md`，**不带日期** | `active/spec/output-system-design.md`、`active/audit/unsafe-audit.md`、`active/plan/pending-tasks.md` |
| 一次性快照（审计 / 调研） | `<主题>-<YYYY-MM>.md`，日期到**月** | `active/audit/command-deviation-audit-2026-09.md`、`research/cleanup-delete-perf.md` |
| 日志条目 | 当月文件 `<YYYY-MM>.md`，片段标题写在文件内 | `devlog/2026-12.md` |
| 索引 / 规范 | 固定名 | `README.md`、`AGENTS.md` |

- **slug 一律英文 kebab**（历史日志条目同，它们已冻结；新日志条目用中文片段标题，见 R7）。
- **禁冗余后缀**：`-research`（已在 `research/` 内）、`-audit` / `-investigation`（已在 `audit/` 内）。
- **禁**无主题名（`analysis-report`）、全大写（`FINAL_AUDIT.md`）。
- **规则只管新建**；历史文件不强制改名。唯一例外——**名字会说谎就立即改**：
  2026-09-26 把 `active/plan/pending-tasks-2026-09.md` 改为 `pending-tasks.md`
  （开放式待办总表，月份后缀注定过期）。
- `reports/**` 是冻结区，**永不改名**（R5）；从 `reports/` 提回 `active/` 时，若名不符规则就在同一次改动里改。

## R3 头块

`active/**` 与 `research/**` 的新文档，前 5 行固定：

```markdown
# <标题>

Status: active | closed | superseded-by <相对链接>
Updated: YYYY-MM-DD
```

- 归档时在 `Status:` 下一行插入 `Archived: YYYY-MM-DD`（见 R5）。
- `reports/` 中历史冻结文档**不回填**。

## R4 归档判定

满足其一即归档：

1. 被新报告明确取代；
2. 结论已吸收进技能记忆（`.agents/skills/`）；
3. 会话性总结已完成使命；
4. **计划类：全部条目已落地，或已转入新计划** —— 归档时保留一行「未落地项去向」。

`active/` 与 `reports/` 之间的移动是**双向**的：`reports/README.md` 状态列写着"当前有效"的，
说明归档判断当时就错了，应提回 `active/`。2026-09-26 已按此提回 5 篇。

## R5 归档动作（自由化）

1. `Move-Item` 移入 `reports/`（或 `legacy/`）；
2. **正文一字不动**，只插入 `Archived: YYYY-MM-DD`（`Status:` 下一行）；
3. 更新 `reports/README.md` 索引（R6）；
4. 修 inbound link（`grep -r "<旧文件名>" .agents AGENTS.md README*.md`）。
5. **整目录搬迁的例外**：若归档的是整个目录（如 `active/plan/refactor/` → `reports/refactor/`），
   允许在**同一次改动**里把该目录**内部**的路径前缀统一改掉——只改路径，不改正文。
   不这么做的话，归档件之间会立刻互相断链（DSH 的做法是原样冻结并由门禁跳过归档源，本仓库没有门禁）。

归档后**永久冻结**：不得编辑、翻译、重排、再移动。历史快照不是当前行为的权威。

## R6 索引（与 DSH 相反，故意保留中央索引）

- `docs/README.md` —— 活文档总索引；
- `docs/reports/README.md` —— 归档清单（含"归档原因"列）。

日志**不设索引**：按月文件本身按时间排序（R7）。

**新文档必须在同一次改动里进索引。** 2026-09-26 发现 `reports/README.md` 漏登记 4 篇
（`h3-parse-visibility-design`、`manifest-runtime-tolerance-scoping`、`rars-winsqlite3-handover`、`status-gap-analysis`），
就是"先落文件、忘了登索引"的后果。

> DSH 官方仓库明令禁止中央索引（`.agents/notes/README.md`），因为它有 `verify-agent-note-format` 之类的门禁脚本可替代。
> 本仓库没有门禁，人工索引成本低、收益实，故**保留**。

## R7 日志：按月一文件（append-only）

- **何时写**：本次落地包含**非显然决策、踩过的坑、实测数据或被否决的方案**时写一条。
  判据是"下次还要不要知道"，不是"改动大不大"：纯对齐、纯文案、纯机械改动**不写**。
  常驻闸门见根 `AGENTS.md` → `### Gates (non-trivial changes)` → **Before landing**。
- **落在哪条提交**：**随该主题的提交**。不再单独开 `docs(agents): log …` 收尾提交——条目不再自引 sha，
  拆两条提交的理由随之消失。
- **位置**：`docs/devlog/<YYYY-MM>.md`，一条**追加在文件末尾**（时间正序），当月文件不存在则新建。
  `2026-08` ~ `2026-12` 的 94 条一条一文件条目与旧 `README.md` 索引是**冻结区**：只读，不再新增、不改写正文。
- 条目格式（一条 3–6 行）：

  ```markdown
  ## 2026-12-06 shim 外围能力面对齐
  `c6d0b87` `788b392` `0a12e79` ｜ 结论：…… ｜ 坑：…… ｜ 验证：…… ｜ 详见 <文档相对路径>。
  ```

  首行 `## <YYYY-MM-DD> <中文主题>`；sha 用反引号列在正文行（纯文档改动若条目与所记改动同属一个提交，
  写「本条目所在提交」并不列 sha——唯一无法自引的情形）；结论/坑/验证各一句。
  说不完就写成 `research/` 或 `reports/` 文档，日志只留结论 + 链接（超 6 行即是这个信号）。
- **无索引**：按月文件本身有序。生成器 `scripts/devlog-index.mjs` 已删除（2026-12-06）；
  `docs/devlog/README.md` 保留为那 94 条历史的**冻结快照**，不再重生成、也不再登记新条目。
- 日志不归档、不进 `docs/README.md`。
- 历史：2026-09-26 由 137 KB 单体 `devlog.md` → 月分片 → 一条一文件（94 条，57 条提交）；
  2026-12-06 一条一文件 → 按月一文件（每条 ≤6 行、随主题提交）。

## R8 脚本

- 可复用脚本一律 `.agents/scripts/`；**不得**再出现 `docs/scripts/`。
- 一次性脚本用完即删，禁止散落在 `docs/` 或项目根。

## R9 引用规则

`.agents/docs/**` **已入库**（2026-09-26 起）⇒ 从任何入库文件引用它都是合法的。

- 引用**必须用仓库相对路径**（如 `.agents/docs/active/audit/unsafe-audit.md`），不得写本机绝对路径。
- 历史记录（`reports/`、`devlog/`、`legacy/`、`research/`）里保留作者本机的绝对路径**属正常**——
  那是当时的原始记录，不要"修正"。
- 面向**仓库外**读者、需长期维护的文档仍放仓库根 `docs/`；`.agents/docs/` 是维护者内部语料。
