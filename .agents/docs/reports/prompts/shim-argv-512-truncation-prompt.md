# 提示词：修复 hok-shim 把命令行截断到 511 个 UTF-16 单元（长参数静默丢失）

> **用法**：在新会话里把本文件作为首要输入（`@.agents/docs/reports/prompts/shim-argv-512-truncation-prompt.md`）。
> 这是一份**自包含**交接：新会话没有本议题的历史上下文，全部依据写在这里。
> **前置加载的 skill**：`hok-rust-gate-practice`、`git-commit-practice`、`hok-proactive-review`、`no-patchwork-fixes`、`token-efficient-processing`、`investigate-first`。
> 生成于 2026-12-06，基线 `dev` tip `87b4a51`（工作树干净）。

---

## 0. 一句话目标

hok 生成的 shim 启动器把「argv[0] 之后的全部参数」抄进一个 512 单元的固定栈缓冲，最多保留 **511 个 UTF-16 单元**，超出部分**静默丢弃**（可能连引号都截断，目标程序收到的是坏参数而不是报错）。要修的是这个「长度由数据决定、缓冲却写死」的语义：用户参数尾部按真实长度转发（Windows 命令行上限 32767 个字符），并留下能挡住回归的端到端测试。

## 1. 症状（本机已实测，可直接复现）

### 1.1 现实触发点

DSH（DeepSeek Harness）的「代码评审」页读 GitHub 待评审 PR 列表失败：

```
读取 github.com 的列表失败：gh: Expected NAME, actual: (none) ("") at [8, 51]
```

该页面执行的是 `gh api graphql --hostname github.com -f query=<约 500+ 字符的 GraphQL 文档> -f q=... -F first=50`。同一份查询：

| 走哪个 gh | 结果 |
|---|---|
| `D:\App\Scoop\shims\gh.exe`（当前 PATH 命中，**hok 生成的 shim**） | `Expected NAME, actual: (none) ("") at [8, 51]` |
| `D:\App\Scoop\apps\gh\current\bin\gh.exe`（真实 gh 2.106.1） | 成功，返回 4 条 PR |
| `--input` 走 stdin 传同一查询 | 成功（不经过 argv） |

### 1.2 已确认 shim 就是 hok-shim（不是 Scoop 官方 shim）

```
(Get-FileHash D:\App\Scoop\shims\gh.exe).Hash
# BDC044EBCA171546A27A0F3BD2B1A682557080607E8D0C332513D22362A9493C  （11776 字节）
(Get-FileHash .\target\release\hok-shim.exe).Hash
# BDC044EBCA171546A27A0F3BD2B1A682557080607E8D0C332513D22362A9493C  （11776 字节）
```

sha256 完全相同。对照：Scoop 的 kiennq shim（136192 字节）跑同一命令正常返回 4 条。

### 1.3 阈值实测（就是 511）

用「结尾必须保留 `}` 才合法」的查询做二分（参数前缀 `query=` + 43 字符的 gh 参数前缀）：

```powershell
$p = 'api graphql --hostname github.com -f query='        # 43 字符
# 文档 = "query { viewer { login }" + N 个空格 + " }"
# 文档 466 字符（args 总长 509）→ 通过
# 文档 471 字符（args 总长 514）→ Expected NAME, actual: (none) ("") at [1, 24]
```

即 **argv[0] 之后的参数合计被截到 511 个 UTF-16 单元**，与代码里的 `MAX_U16 - 1` 完全一致（见 §2）。换成 600 个字符填在 GraphQL 注释里（`# aaaa…`）则"看起来正常"——因为截断发生在注释中，这也说明**它不会报错，只会丢**。

### 1.4 影响面

任何「参数合计 > 511 字符」的调用都会中招，例如：`gh api -f`（长 JSON/GraphQL）、`gh pr create --body`、`git commit -m "<长消息>"`、`node -e "<脚本>"`、`claude -p "<长提示>"`、带长路径/长 JSON 的任意 CLI。截断点落在参数中间时，目标程序收到的是**语法错乱的输入**，表现为远端服务报解析错误、或本地工具行为异常——排查成本极高（本次就是从 GitHub GraphQL 的 parse error 一路倒推回 shim 的）。

## 2. 根因（已读代码确认，含行号）

`crates/hok-shim/src/lib.rs`（`#![no_std]`，无全局 alloc，全部固定缓冲）：

```rust
const MAX_U16: usize = 512;                     // :171

struct U16Buf { buf: [u16; MAX_U16], len: usize } // :190-194
fn from_slice(s: &[u16]) -> Self { let n = s.len().min(MAX_U16 - 1); … }  // :213-222
fn set_utf8(&mut self, s: &[u8]) { … if i >= MAX_U16 - 1 { break; } … }   // :224-236

unsafe fn u16_to_buf(ptr: *const u16) -> U16Buf {   // :272-281
    let len = u16_strlen(ptr, MAX_U16 - 1);         // ← 最多 511
    …
}

unsafe fn skip_argv0(cmd: *mut u16) -> U16Buf {     // :285-306
    … // 跳过 argv[0] 及其后的空格
    u16_to_buf(cmd.add(p))                          // ← 用户参数尾部在这里被砍到 511
}
```

调用点与第二道上限：

```rust
let user_tail = skip_argv0(GetCommandLineW());                    // :1028
unsafe fn build_cmdline(…, out: &mut [u16; MAX_U16 * 4]) {        // :714-782
    let max = MAX_U16 * 4 - 4;   // 2044                              
    … // path + " " + shim_args + " " + user_tail，超 max 即 break
}
let mut cmdline_buf = [0u16; MAX_U16 * 4];                        // spawn :794
let mut cmdline = [0u16; MAX_U16 * 4];                            // do_elevate :855
```

**数值自洽**：`skip_argv0` 返回的 tail 不含 shim 自己的路径（gh 那例是 25 字符）。tail = gh 参数前缀 43 + 文档长度，466→509 通过、471→514 失败，正好卡在 511。第二道 2044 的上限在本例没触发，但它是同一类问题的下一个悬崖（长路径 + 长 args + 长 tail 叠加时）。

另外三处同源风险（本议题至少要在报告里评估，别默默放过）：

- `.shim` 的 `args` / `cwd` / 环境变量值走 `set_utf8`，同样 511 封顶（`:224-236`）——manifest 里写长 args 的包会丢参数。
- `expand_env` 的 `MAX_U16` 上限（`:432-435`）：`%ENV%` 展开结果超 511 直接退回原文。
- `GetModuleFileNameW(…, MAX_U16)`（`:500-502`、`:517-519`）：shim 自身路径超 511 视为失败（受 MAX_PATH 约束，优先级低）。

## 3. 修复方向（建议，允许合理偏离但要写明理由）

**核心原则**：不要靠调大常量（`no-patchwork-fixes`：那只是把悬崖往后挪，且会按 §5 放大栈占用）。让缓冲长度由数据决定。

1. **`skip_argv0` 改成借用视图**：返回 `(*const u16, usize)` 或 `&[u16]`（指向 `GetCommandLineW()` 的进程内缓冲），长度用 `u16_strlen` 一直扫到 NUL，不再复制、不再设 511 上限。
2. **`build_cmdline` 按需分配**：先精确算 `len(path)+1+len(args)+1+len(tail)+1`；短命令行走栈缓冲（例如 1024 个单元）保性能，超出则 `HeapAlloc(GetProcessHeap(), 0, bytes)`，用完 `HeapFree`。`CreateProcessW` 要求**可写**且以 NUL 结尾的缓冲，长度是 UTF-16 单元数；上限取 Windows 命令行限制 32767 字符（对超限的输入要有明确行为：截到 32767 并写 stderr 告警，而不是无声丢）。
3. **提权分支别漏**：`do_elevate`（`:844-855`，`ShellExecuteExW` 的 `lpParameters`）用同一个 builder。
4. **GUI 变体同源**：`hok-shim-gui` 与 `hok-shim` 共用 `lib.rs`，改 lib 两边同时生效——但验收要两个变体都过。
5. **新 unsafe 必须登记**：`HeapAlloc`/`HeapFree` 是新 FFI 面，按根 `AGENTS.md`「A new `unsafe` must be registered」更新 `.agents/docs/active/audit/unsafe-audit.md`（当前 `hok-shim` 记 47 处、crate 级 allow）。
6. **保持 `#![no_std]` 与零依赖**：禁止引入 `alloc` / `std` / 新 crate；`HeapAlloc` 是 Win32 FFI，符合现有风格。

若调查发现根因与本节不符（例如还有第三处上限在起作用），**先停下写报告**再动手。

## 4. 验收条件（全部必须通过）

1. **端到端长参数（新增，必做）**：准备一个能把 argv 原样落盘/回显的测试目标（建议在 `crates/hok-shim/examples/argv_echo.rs` 或测试辅助 bin 里写一个十几行的 `#[cfg(windows)]` 程序，把 `std::env::args_os()` 逐项以 JSON 行写文件）。测试流程：临时目录内放 `probe.exe`（拷贝构建出的 `hok-shim.exe`）+ `probe.shim`（`path = <echo 目标>`），用 `std::process::Command` 传入 4000+ 字符、含空格/引号/反斜杠的参数，断言**逐项字节一致**。修复前这条测试必须红。
2. **阈值回归**：≥511、512、2044、4096、32767 附近的参数都不丢；32767 以上有明确告警且不崩。
3. **真机回归（本次的原始用例）**：`cargo build -p hok-shim` → 用新 shim 覆盖某个测试 shim（或 `hok reset <app>` 重新生成）→ 跑 DSH 同款 `gh api graphql -f query=<500+ 字符>` 成功；也要跑 `gh api -f` 长 JSON。
4. **不回归**：`cargo test --workspace`；`crates/hok-shim` 的既有单测全绿；`.shim` 解析（引号、注释、`%\dp0`、env 覆盖）行为不变。
5. **门禁**：`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets`（只允许既有 vendored 例外）、`cargo build -p hok-shim`（`libscoop/build.rs:204` 未构建 shim 会 panic）；改动文档则跑 `node .agents/scripts/devlog-index.mjs --check`、`doc-links.mjs`、`docs-index-check.mjs`。
6. **体积**：release `hok-shim.exe` 现为 11776 字节，改动后不得显著增大（见 `.agents/docs/active/audit/binary-size-analysis-2026-09.md` 的口径）；两种变体都量。

## 5. 陷阱（血泪点）

- **不要只把 `MAX_U16` 调到 4096/8192**：`U16Buf` 是 `Copy`，`spawn` 里还会把 `[u16; MAX_U16 * 4]` 整块复制一次；`entry()` 里同时活着 target/args/cwd/env 多份 `U16Buf`。调大 = 成倍吃栈 + 二进制变大，且长参数迟早再撞墙。这属于补丁式修复，过不了 `no-patchwork-fixes`。
- **不能直接把 `GetCommandLineW()` 的指针当 `lpCommandLine` 传给子进程**：它是本进程的缓冲，`CreateProcessW` 会**就地改写**；必须复制到自己分配的可写缓冲。
- **`skip_argv0` 的引号扫描只认「首参数带引号/不带引号」两态**（`:285-306`），不处理 `\"`、`\\` 等 Windows argv 规则。本议题只改长度，不要顺手改语义——否则会悄悄改变所有现有 shim 的参数转发行为；要动就单独立项并加对照测试。
- **装好的 shim 是旧二进制**：修完 `cargo build -p hok-shim` 后必须 `hok reset <app>`（或手工替换）才生效；本机 `D:\App\Scoop\shims\gh.exe` 是 2026-11-18 的 release 构建，别拿它验证新代码。
- **`libscoop/build.rs` 会嵌入 shim**：全新 worktree 先 `cargo build -p hok-shim`，否则 `build.rs:204` panic「hok-shim binary not found」。
- **别用整包 `cargo fmt`**：仓库存在既有 fmt diff，只 fmt 本次改动文件（`rust-deterministic-gate` / `hok-rust-gate-practice`）。
- **git 一律 `-c core.autocrlf=false`**；本机 `commit.gpgsign=true`；提交信息写文件后 `git commit -F <file>`，别用 PowerShell here-string 直接 `-m`（反引号会被当转义，曾写坏提交信息）。

## 6. 建议的提交拆分

1. `fix(hok-shim): forward the full command line instead of 511 units` —— `crates/hok-shim/src/lib.rs`（含 §2 根因注释）+ `.agents/docs/active/audit/unsafe-audit.md` 登记
2. `test(hok-shim): cover long arguments end to end` —— 新增集成测试 + argv 回显辅助目标
3. `docs(agents): devlog` —— 收尾日志（按 `.agents/docs/AGENTS.md` R7，独立 wrap-up 提交并引用上面两个 sha）

若一并处理 `.shim` 的 `args`/env 值上限，单独拆一个提交，并在报告里写清「已修 / 未修 + 剩余风险」。

## 7. 参考素材

| 素材 | 说明 |
|---|---|
| `D:\App\Scoop\shims\gh.exe` | 现有坏 shim，sha256 `BDC044EB…493C`，11776 字节 |
| `target\release\hok-shim.exe` | 本机构建，sha256 与上面相同（可复现"就是 hok-shim"） |
| `D:\App\Scoop\apps\gh\current\bin\gh.exe` | 真实 gh 2.106.1，绕过 shim 的对照 |
| `D:\App\Scoop\shims\gh.shim` 内容 | `path = "D:\App\Scoop\apps\gh\current\bin\gh.exe"`（`.shim` 格式样例） |
| `scripts/benchmark_shims.py` | 已有 shim 对照/基准的口径与目录约定 |
| `../shim_test/{C#,C++,Rust,Zig}_Shim_v*/` | 四种语言的 shim 实现，可对照长参数行为 |
| Scoop 官方 `supporting/shims/{71,kiennq,scoopcs}/shim.exe` | 官方两版 shim；kiennq 版实测长参数正常 |
| `crates/libscoop/tests/fixtures/scoop-original/shim/shim-test.ps1` | 现有夹具只有 `'Hello, world!'`，**抓不住本 bug** |
| `.agents/docs/devlog/2026-09-13-s14-bucket-shim-args.md` | shim args 语义与 `--` 转发规则的历史 |
| `.agents/docs/devlog/2026-08-16-shortcut-args-loss.md` | 同类「参数静默丢失」教训：先写字节级回归测试（红）再修（绿） |

## 8. 背景（为什么现在做）

2026-12-06 排查 DSH「代码评审」读 GitHub PR 列表失败时定位到：PATH 里的 `gh` 是 hok 生成的 shim，长 `-f query=…` 参数被截断。已用「同查询换真实 gh.exe / 换 Scoop kiennq shim / 改走 stdin」三重对照排除网络、token、DSH 与 GitHub 侧问题，并用 sha256 证明 shim 就是 hok-shim。用户随即决定在 hok 修根因，而不是只给 DSH 配置绕行。

修复后应能删除 DSH 侧 `forge-github.ghCommand` 的临时指向真实 exe 的配置（本机 `~/.dsh/profiles/web/cordis.patch.yml`），改为正常使用 PATH 上的 `gh`。
