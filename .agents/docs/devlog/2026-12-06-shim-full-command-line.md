# hok-shim 转发完整命令行（不再静默截到 511 个 UTF-16 单元）

> 2026-12-06 ｜ 提交 `305c720`, `8585032` ｜ worktree `.agents/worktrees/shim-argv-forward` ｜ 分支 `shim-argv-forward`

`hok-shim` 把 argv[0] 之后的全部参数抄进 `[u16; 512]` 栈缓冲，最多 511 个 UTF-16 单元，超出静默丢弃；
`build_cmdline` 还有第二道 2044 单元上限。表现为 DSH 的 `gh api graphql -f query=<500+ 字符>` 收到被截断的
GraphQL（`Expected NAME, actual: (none) ("")`），换真实 `gh.exe` / kiennq shim 均正常。定位与实测记录见
[`../reports/prompts/shim-argv-512-truncation-prompt.md`](../reports/prompts/shim-argv-512-truncation-prompt.md)。

## 修复（`305c720`）

- `skip_argv0` 返回 `GetCommandLineW()` 的借用视图（`&[u16]`）：不复制、不设上限。
- 新增 `CmdLine`：按「引号化 path + `.shim` args + 用户 tail」精确算长度，<1024 单元仍走栈缓冲，超出用
  `HeapAlloc` 按实际长度分配、`Drop` 里 `HeapFree`；`spawn` 与 `do_elevate` 共用同一个构建器。
- 唯一上限是 Windows 的 32767 单元（含结尾 NUL）：超限截到 32766 并写 stderr，切断点避开代理对后半。
- 新 unsafe 面（`GetProcessHeap` / `HeapAlloc` / `HeapFree`）已登记 `active/audit/unsafe-audit.md`；
  README / ARCHITECTURE / AGENTS 里「固定缓冲、全栈分配」的说法一并更正。
- 双变体共用 lib，release 两个 exe 均为 12800 字节（原 11776，+1024）。

## 测试（`8585032`）

- 新增 `argv-echo` 探针 bin + `crates/hok-shim/tests/argv_forwarding.rs`：把 shim 拷成 `probe.exe`、
  写 `probe.shim`，传 511/512/2043/2044/2045/4096/约 16000 单元、含空格/引号/反斜杠的参数，逐字节比对；
  console 与 GUI 两个变体都跑，并覆盖「`.shim` args 排在用户参数之前」。
- 红/绿证据：临时把 tail 截回 511 后 4 个 e2e 用例全红，恢复实现后全绿。
- 单测另锁 32767 截断与代理对不切断。真机：新 shim 转发 632 字符 GraphQL query，gh 2.106.1 正常返回。
- 门禁：`cargo test --workspace` 全绿（912 passed / 0 failed + 各集成目标）、
  `cargo clippy --workspace --all-targets -D warnings` 干净、改动文件 `rustfmt --check` 干净。

## 剩余风险（未修，可单独开工）

- `.shim` 的 `args` / `cwd` / 环境变量值仍走 `U16Buf`（511 上限，`set_utf8`）；manifest 里写超长 args 的包会丢参数。
- `expand_env` 展开结果超 511 单元直接退回原文；`GetModuleFileNameW(…, 512)` 把超 511 的自身路径视为失败。
