# 上游 hok 恢复活动：评估、两个微移植与文档事实更正

> 2026-11-22 ｜ 提交 `db1c763`, `be0d8ed`, `5ebbb85`, `24e550c` ｜ worktree `.worktrees/upstream-resume-b` ｜ 分支 `chore/upstream-resume-b`

上游 `chawyehsu/hok` 在 2026-10 恢复活动（17 个提交，未发版），本仓自 merge-base 起已 876 个提交、
上游动过的 51 个共存文件全部不同 ⇒ 不合并，只逐条评估。评估表与结论落在
[`../research/upstream-hok-resume-2026-10.md`](../research/upstream-hok-resume-2026-10.md)。

落地三件事，外加一条待办：

- **`remove_symlink` 容错**（`db1c763`，移植上游 `0b49150`）：链接不存在即成功——目标状态已经成立。
  容错从 `unlink_current` 的调用点下移到 `internal::fs`，`persist` / `sync_remove` / `link_current`
  于是不再各自兜底；新增一条 missing-path 测试。
- **rustflags 收敛**（`5ebbb85`，对齐上游 `46c1f95`）：static CRT 改成
  `cfg(all(target_env = "msvc", target_os = "windows"))` 一条表，x86_64 表只留 rust-lld 与两条 link-arg。
  用一个同配置的临时 crate 验证过 cargo 会把两张表的 rustflags **拼接**（`-Clink-arg=/OPT:REF` 与
  `-C target-feature=+crt-static` 同时出现在 rustc 命令行）。
- **文档事实更正**（`24e550c`）：README / README-zh / DESIGN / DESIGN-zh / AGENTS 里"上游已停更"的说法
  过期；改成"2024-12 停更、2026-10 恢复，本仓不合并上游、逐条评估后手工移植"。
- **待办 `UP1`**：把"每季度 + 上游每次 release 扫一次"写进 pending-tasks，附复跑命令。

顺带修了基线红：`sync_remove` 的 `ok_or_else(&not_installed)` 在当前 clippy 上触发 `needless_borrow`
（该行早于本次改动，工具链更新后才红），单独一条 `be0d8ed`。

已覆盖无需移植：前缀元数据名（`install_state` 比上游更集中）、`github` hash（上游只加枚举，本仓有提取逻辑）、
下载缓存命名（本仓已剥离 query）。未采纳：insta e2e 骨架、release profile 调优（另案实测）。

门禁：`cargo test -p libscoop --lib` 912 passed / 0 failed；`cargo clippy --workspace --all-targets -D warnings`
干净；改动文件 `rustfmt --check` 干净。
