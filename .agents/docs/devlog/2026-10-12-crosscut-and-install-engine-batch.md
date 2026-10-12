# 横切层 + 安装/卸载引擎 A/B 批次落地（16 条）

> 2026-10-12 ｜ 提交 `595bd57`、`dba74f2`、`a736399` ｜ worktree `.worktrees/ab-{landing,env,engine}` ｜ 分支 `fix/ab-{crosscut-engine,env-path,install-engine}`

把 2026-10-12 补登的 24 条未登记偏差里 **A 组（横切层，9 条）+ B 组（安装引擎，7 条，B5 除外）**
一次修完。三条 worktree 并行（文件集互不重叠），merge 进集成分支后 `--ff-only` 落地 `dev`。

## 分组

- `fix/ab-crosscut-engine`（父会话）：**A2** `$SCOOP`/`$SCOOP_GLOBAL`/`$SCOOP_CACHE` 读侧压过配置文件同名键
  （文件值原样保留；`Session::new_with` 显式路径不套覆盖）、**A9** Scoop 配置发现走 `$XDG_CONFIG_HOME` 优先、
  **A6** token 链补 `GH_TOKEN`/`GITHUB_TOKEN`、**A7** `bucket add|rm` 即时维护 sqlite 缓存。
- `fix/ab-env-path`：**A1** shims 目录写持久 PATH、**A3** 环境变量写后广播 `WM_SETTINGCHANGE`、
  **A4** `Complete-ConfigChange`（隔离 PATH 双向迁移 + `use_sqlite_cache` 立即建库）、**A5** 隔离 PATH 注入
  `%VAR%`、**A8** `env_add_path` 过滤 + `-Force` 前移、**B1** shim 目标解析校验、**B2** `env_set` 展开 `$env:`。
- `fix/ab-install-engine`：**B3** installer/uninstaller 两处守卫 + `.ps1` 钩子不再被删、
  **B4** shortcuts 参数替换 + target/icon 校验、**B6** `$dir`/`$original_dir` 拆分、**B7** 归档扩展名大小写、
  **B8** 安装记录用 `effective_arch`。

## 两点值得记

- **注册表副作用进不了单测**：库测试（shim 生成、安装管道）会经 `persist_shims_dir`/`env::add` 写真实
  HKCU PATH，故 `internal::env::set` 在 `cfg(test)` 下**刻意 no-op**（已登记）。代偿是**受控 e2e**：
  备份 HKCU `Path`（含值类型）→ 跑真二进制 → 断言 → 逐字节还原，实测 shims 写 PATH、隔离 PATH 开/关
  双向迁移、`use_sqlite_cache=true` 建库三项均通过。
- **合并后去重**：`is_in_dir` 两条分支各写一份（字符串前缀式 / `relative_to` 式）⇒ 收敛为
  `internal::path::is_in_dir` 单入口；`complete_config_change` 从 `impl Session`（并行期 `lib.rs` 被占用的
  临时落点）收回自由函数并经 crate root 导出。

## 有意/微偏离（已登记进审计表）

A4 早退按"解析出的变量名"比较而非官方原始值（官方 `unset → false` 会 `Set-EnvVar -Name PATH` 删掉整条
用户 PATH）；B1 报错沿用既有 `Error::ShimTargetMissing` 文案；`friendly_path`（`~\` 缩写）未实现；
B4 的 token 替换面是官方超集；B3 `.ps1` 判定大小写不敏感；B8 无专属单测（`Arch` 是进程级全局）。

## 门禁与余项

`cargo test --workspace`（libscoop 911 passed / 0 failed）、`cargo clippy --workspace --all-targets` 无告警、
改动文件 rustfmt `--check` 干净、三个文档门禁 exit 0。**未修**：C 组（0.6.0 新增语义 4 条）、
D 组（工具面 3 条）与「登记落后」反向表 7 处。回填：审计文档新增「本轮处置」一节，`pending-tasks.md`
的 `X8` 出清（`X9` 保留）。
