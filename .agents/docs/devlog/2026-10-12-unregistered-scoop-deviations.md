# 补登 24 条未登记的 Scoop 偏差

> 2026-10-12 ｜ 提交 `7e9a926` ｜ worktree 主树 ｜ 分支 `dev`

起因是「还有没有与 Scoop 的较大偏差没登记」。做法：4 个子代理静态读码比对官方 `../Scoop`（tag `v0.6.0`，
含 `git log v0.5.3..v0.6.0` 的 76 提交）与工作树，逐条在六份登记文件里 grep 反查，**零命中**才收录；
主会话另做 CLI 表面逐命令 diff 并复核了其中 8 条。结论：**24 条**（2×P1、13×P2、9×P3），全部落在
2026-09 那次审计的口径之外——那次只收「同名子命令的可观察行为」。

## 四条盲区

- **横切层（9）**：shims 目录从不写入持久 PATH（官方每建一个 shim 都 `Add-Path`）；`$SCOOP`/`$SCOOP_GLOBAL`/
  `$SCOOP_CACHE` 输给配置文件的同名键；环境变量写入不广播 `WM_SETTINGCHANGE`；`Complete-ConfigChange`
  （隔离 path 迁移、开缓存建库）整体缺失；`GH_TOKEN`/`GITHUB_TOKEN` 不在 token 链；`bucket add|rm` 不维护 sqlite。
- **安装引擎（8）**：安装期 shim 目标不解析也不校验；`env_set` 不做 `ExpandString`；`installer.file` 缺两处
  守卫且 `.ps1` 钩子被删；shortcuts 参数不替换也不校验；persist 第三态类型不同；ARM64 回退只做了字段选择。
- **0.6.0 新增（4）**：URL/本地清单安装的包 `update <app>` 不重解析来源；GitHub token 未收紧为 HTTPS-only；
  sqlite 不取语义最新行；下载失败少了预填 issue 链接。
- **工具面（3）**：`bin/describe.ps1` 无对应（维护者工具）；`checkhashes` 输出流与通过行文案；`--version`
  少列各 bucket HEAD。

## 两条待拍板项的处置

`env_add_path` 安装侧（空项过滤 + `is_in_dir` + `-Force` 前移）⇒ **对齐官方**（`X8`，代码未落地；
卸载侧本就是官方口径，两侧不对称即缺陷面）。persist 第三态 ⇒ **登记为有意偏离**（`X9`）：上游造目录、
hok 按扩展名造空文件，上游注释自认这是猜测，故保留更精确的猜测并记下「带点却应为目录」的反例。

## 顺带：7 处登记落后于代码/上游

`which` 的三行"行为缺失"其实已对齐；`SCOOP_GH_TOKEN` 已被读取；ARM64 回退登记过宽；`upstream-0.6.0-impact`
的 `^https?://` 口径、`aria2-fallback-enabled` 行号、`198818a` 的「同口径」概括、`scoop-gap-status.md:26`
的复核范围各有一处漂移。全部进新节的「反向核查」表，回填留给各自落地会话。

## 边界

全部静态读码（8 条经复核），**未实测**；`internal/archive.rs` 后段、`operations/script.rs` 中段、
`checkver.rs` 库体为定点读，0.6.0 约 15 条纯 CI/依赖/文档提交未核。
门禁 `doc-links.mjs`、`docs-index-check.mjs`、`devlog-index.mjs --check` 均 exit 0。
