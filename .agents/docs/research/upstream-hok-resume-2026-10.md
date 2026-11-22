# 上游 hok 恢复活动（2026-10）：影响评估与移植决定

Status: active
Updated: 2026-11-22

## 结论

- 上游 `chawyehsu/hok` 在 2024-12（`v0.1.0-beta.7`）后停更近两年，2026-10-17～10-26 推了 **17 个非 merge 提交**，
  **至今没有新发布**（最新 tag 仍是 `v0.1.0-beta.7`）。
- 我们的 merge-base 停在 `24421ea`（= 上游 beta.7）；此后本仓有 **876 个提交**（v0.3.0），上游那 17 个提交触及的
  88 个文件里，本仓存在的 51 个**全部与上游不同** ⇒ 不存在干净合并面，**只逐条评估、手工移植**。
- 实质改动 9 个：**3 个我们已独立实现且更完整**（前缀元数据名、`github` hash、下载缓存命名），1 个只是"能解析"的补齐，
  **1 个真实小修复（已移植）**，其余为构建/测试/风格。
- 本轮落地：`remove_symlink` 容错（`db1c763`）、rustflags 收敛（`5ebbb85`）、文档事实更正（`24e550c`），
  外加本表与扫描项。

## 上游提交清单（2026-10-17 ～ 10-26）

| 上游提交 | 内容 | 我们的状态 |
|---|---|---|
| `3f9a02d` | 支持 `scoop-manifest.json` / `scoop-install.json` 前缀名（#39） | **已覆盖**：`package::install_state` 统一新名优先 + legacy 回退，写侧只写新名 |
| `152aff1` | `HashExtractionMode` 增加 `github` 枚举 | **已实现完整行为**：`checkver_hash` 走 GitHub releases API digest jsonpath；上游仅解析、无提取逻辑 |
| `a525619` | 用 `Download` 结构重构下载模型、缓存文件名词法归位 | **能力等价**：`package::cache_file_name` 已是 Scoop `cache_path` 语义，且剥离 query |
| `0b49150` | `remove_symlink` 遇 `NotFound` 返回 Ok | **已移植**（`db1c763`）：容错下移到 `internal::fs`，`unlink_current` 的重复臂删除 |
| `10b5cba` + `1d361f7` | `scoop_hash` crate 内联进 `internal/hash.rs`，编码改用 `hex` | **无影响**：本仓依赖族相同（md-5/sha1/sha2），从未有该 crate |
| `46c1f95` | static CRT rustflags 收成一条 `cfg(all(msvc))` 表 | **已移植**（`5ebbb85`）：x86_64 表只留 rust-lld 与两条 link-arg |
| `7bd6679` + `29f5f4f` | clippy + edition 2024 迁移 | 已是 edition 2024，纯风格 |
| `0de5a4d` | insta/assert_fs 快照 e2e 骨架 | **不采纳**：`tests/` 已有 CLI 集成测试，引入第二套测试框架无收益 |
| CI 6 条 | 拆分 build/coverage/test、nightly artifact、release-please、badge 等 | **不适用**：本仓 CI 手动禁用、发布手工维护 |

## 已覆盖、不需移植的细节

- **前缀元数据名**：本仓比上游更彻底——解析集中在 `package::install_state`（新名优先、legacy 回退、写侧只写新名），
  上游则在 `operation` / `query` 两处各调一次解析函数。附带一条**有意偏离**：同一版本目录同时存在两套名字时，
  上游按"较旧的 mtime"给目录排序，本仓用解析出的那个文件的时间（见 `install_state` 注释）。
- **`github` hash**：上游只加了枚举（`fetched` 清单能解析），提取逻辑仍缺；本仓 `checkver_hash` 已落到
  `Substitution::with_url` + `github_releases_list_api_url`，与官方 `lib/autoupdate.ps1` 同源。
- **下载缓存名**：本仓 `package::cache_file_name` 与上游 `cache_path` 同形（`<name>#<version>#<7 位 sha256><ext>`），
  且已处理 `?query` 不得进入文件名；上游这轮把这套词法收进独立模块，属重构而非行为变更。

## 互操作

上游能读 `scoop-*.json` 之后（**待其发版**），两边装的 app 可互认：本仓写的元数据上游不再判为"损坏安装"；
本仓本来就读 legacy 名。我们侧无需改动。

## 仍未采纳（另案）

- 上游 release profile 调优（`lto=fat`、`panic=abort`、`split-debuginfo`、strip）与 nightly artifact：本仓发布走
  `scripts/build-hok.ps1 -Mode winsqlite3 -Verify`，要不要动 binary 形状需要单独实测。
- 版本号与命名：两条同名的 hok 线并存（本仓 0.3.0 vs 上游待发 0.1.0），是否改名另行讨论。

## 复跑方式

```powershell
git fetch --no-tags https://github.com/chawyehsu/hok.git main
git log --oneline --no-merges 24421ea..FETCH_HEAD
git diff --stat 24421ea FETCH_HEAD
```

判据：只有"上游改的是我们已经实现过的语义"才跳过；其余逐条按 `investigate-first` 出报告再决定。
