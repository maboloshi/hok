# `bucket known` 与 `list -k` 统一渲染、`update` 的逐包清单收窄为官方条件

> 2026-10-12 ｜ 提交 `3e10621`, `5bd1f41` ｜ worktree 主树 ｜ 分支 `dev`

用户实机反馈的两条显示问题，都是"同一处输出有两个来源 / 摘要被噪音淹没"。

## 1. `bucket known` 与 `list -k` 显示不一致

`known` 与 `list -k` 是同一查询（内置已知桶）的两种拼法，`render_known` 的文档也写着两者共用，
但 S14 为对齐官方 `scoop bucket known` 的裸名称列表（`lib/buckets.ps1:48-50`，`56d9c1d`）
把 `known` 改成逐行裸名称，而 `list -k` 仍是"表头 + 名称/仓库两列"表格 ⇒ 同一查询两个入口显示不同内容。
用户要求一致 ⇒ 表格胜出：`known` 直接走 `render_known(&bucket::list_known())`，
裸名称改为登记偏离（`pending-tasks.md` EN1、审计 §6.2，撤销 S14 对齐）。
守卫 `tests/bucket_known_cli.rs`：隔离的空 `SCOOP` 下跑两条命令，断言输出**逐字节相同**且含表头与仓库列。

## 2. `update`／`upgrade` 的"已是最新"逐包清单收窄为官方条件

官方只在**显式点名应用**时才逐条打 `<app>: <version> (latest version)`
（`libexec/scoop-update.ps1:454-457`；`*`／`-a` 跳过，两路共用 `:472` 的摘要），
而 hok 原先两条分支都逐包打 ⇒ `hok upgrade` 的查询是 `*`，摘要前会把整个安装列表打在
`所有应用都已是安装的最新版本！…` 前面。现按官方条件收窄：点名查询保留逐包行，
通配（`*`／`--all`／裸 `upgrade`）只留 `cmd.update_all_latest` 一行。
守卫 `tests/update_uptodate_cli.rs` 覆盖两种形态；本条是**对齐**而非新偏离，
审计 §4.5 据此更正 2026-09 那次"已修"的口径。

## 3. 登记与门禁

`bucket known` 那条是**有意偏离**，登记在 `pending-tasks.md` EN1 与
`command-deviation-audit-2026-09.md` §6.2；`update` 那条是收窄回官方条件，审计 §4.5 记录。
门禁：`rustfmt --edition 2024 --check`（4 个改动文件）干净、
`cargo clippy --workspace --all-targets -- -D warnings` 干净、`cargo test --workspace` 0 failed；
`devlog-index.mjs --check`、`doc-links.mjs`、`docs-index-check.mjs` 均 exit 0。
