# shim 外围能力面对齐 Scoop develop 0.6.1（能力声明 / info -v / update / alter / 模板包）

> 2026-12-06 ｜ 提交 `c6d0b87`, `788b392`, `0a12e79` ｜ worktree `.agents/worktrees/sh3-shim-surface` ｜ 分支 `sh3-shim-surface`

接续 SH1（字段无上限 `ed4e4f9`）与 SH2（诊断 `6517f99`）。本次落地 SH3 的三块，目标仍是
"与官方 0.6.1 语义对齐、并保留 hok 的体积/速度优势"。

## 能力声明与 `info -v`（`c6d0b87`）

- `hok-shim` 现在带 PE `VERSIONINFO`：`ProductVersion` 即 body 版本，`Comments` 写
  `Features: cwd env env-force expand dp0 elevate` —— 与官方
  `supporting/shims/<arch>/version` 的第二行逐字一致。资源由 `build.rs` 读
  `shim.rc.in`、用 `rc.exe`/`llvm-rc` 编译（`RC` 覆盖），能力列表与实现同处一仓。
- 读取端在 `internal::pe` 手写 PE 资源解析（无 FFI，维持 `unsafe_code = deny`）：
  `version_info` + `body_hash`（按官方 `Get-ShimBodyHash` 先清零 subsystem 字段）。
  实测能读官方 0.6.1 的 `shim.exe`：`Body: 0.6.1 (custom)`、
  `Features: cwd env env-force expand dp0 elevate`。
- `hok shim info` 由五列表格改为官方属性列表（补 Path/Type/Target/Args/Cwd/Elevate/
  Env/Diagnostics），`-v` 走全局 verbosity（即 `hok shim info x -v`，与官方向一致），
  按 body 声明的 `dp0`/`expand` 展开值。`.ps1` shim 没有元数据文件，相关字段整体缺席，
  与官方 `if ($shim)` 守卫一致。
- release 体积 17 408 → 18 432 B（+1 KB），仍小于官方 25 600 B。

## `shim update` / `shim alter`（`788b392`）

- `update [<name>...]`：按目标 PE subsystem 选 console/GUI 主体；运行中占用沿用官方
  `.oldshim` 改名重试，失败回滚并计入 `skipped`；顺带把旧 Scoop 的 `\Sysnative\`
  迁成真实 System32 路径（保留 mtime）。不带 `-g` 时更新本地，管理员再更新全局。
- `alter <name>`：列出备选来源并整体改名（`{name}`、`.shim`、`.cmd`、`.ps1`），
  退出码对齐（无备选 2、另一作用域 2 + 提示、找不到 3）。

## 模板包（`0a12e79`）

- 新配置键 `shim`（提供 `shim.exe` 的包）与 `shim_auto_refresh`（默认 true）；模板按
  PE machine 校验，架构不符/包内无 `shim.exe`/包未安装各自告警一次并回退内嵌 body；
  使用模板时翻 PE subsystem（等价官方 `Set-PESubsystem`）。`shim info -v` 把模板来源
  显示为包名。
- 钩子与官方同位：`config set shim`（auto refresh 开时立即刷新，关时提示
  `hok shim update`）与安装模板包后刷新；`refresh_all_shims` 会恢复调用方的 scope 标志。

## 验证

- `cargo test --workspace` 全绿；`clippy -p libscoop -p hok --all-targets -D warnings` 干净。
- 新增 CLI 探针：`tests/shim_info_cli.rs`（3 条）、`tests/shim_manage_cli.rs`（9 条），
  夹具直接写 shim 文件，避免 `shim add` 改真实 PATH。
- 尺寸/内容互证：`hok-shim/tests/*` 70+4+9+8 全绿；解析内嵌 body 的测试同时钉住
  `build.rs` 的资源与 `info -v` 的读取。

## 遗留

- x86/arm64 内置模板未做（需跨架构预构建产物），已登记待办 `SH3-A`，触发条件与形态见
  `shim-parity-2026-12.md` §6 G3。
