# hok-shim vs Scoop develop shim（0.6.1）对标

Status: active
Updated: 2026-12-06（SH3 落地后复核）

> 参考对象：`ScoopInstaller/Scoop` develop 分支 `fbd529c`（2026-12-02）自带的
> `supporting/shims/<arch>/shim.exe` 0.6.1（`version` 文件声明能力 `cwd env env-force expand dp0 elevate`）。
> 旧的 `kiennq` / `71` / `scoopcs` 三条 lane 在 develop 已标 `.to_be_removed`，只作历史对照。
> 结论由实测得出（探针对比 + 复用 `scripts/benchmark_shims.py`），不是读源码推断。

## 0. 结论

1. **语义已对齐**：`.shim` 的字段集、上限、引号/展开/`%~dp0`、`env:` 前缀行为与 0.6.1 一致
   （§2 的 6 组探针逐字节相同）。hok-shim 之前的 511 单元 / 4096 字节截断是 hok 独有缺陷，已修。
2. **体积与速度为 hok 优势**：18.0 KB、+28.6 ms（0.6.1 为 25.0 KB、+166.9 ms，见 §4/§5；
   速度数据取自 SH1 的 13.5 KB 构建，SH2 诊断只增启动失败路径）。
3. **诊断已对齐**（SH2）：启动失败打印命令 + Win32 错误码/系统文案并 exit 1；
   畸形行 fatal，invalid UTF-8 行与空 `env:` 名警告后跳过；与官方 0.6.1 逐字节相同。
4. **"外围面"已对齐（SH3）**：能力声明与 `shim info -v`（G2）、`shim update`/`alter`
   与 `shim` 模板包（G3）均已落地；仅剩 x86/arm64 内置模板未做（§6 G3 附带项）。
5. hok 独有扩展：`~\..\` 相对目标（历史 hok 元数据），0.6.1 只当普通相对路径处理。

## 1. 方法

- **字段语义**：把官方 `shim.exe` 与 hok release 分别拷成 `probe.exe`，写同一份 `probe.shim`，
  目标是 hok 的 `argv-echo` 探针（逐参数落文件）或 `cmd.exe`（观察 cwd/env）。用例见 §7。
- **体积**：`target/release/hok-shim.exe` 与官方 `supporting/shims/*/shim.exe` 的字节数。
- **速度**：`python scripts/benchmark_shims.py`，目标 `whoami.exe`，8 轮预热 + 80 轮
  **交错**采样（每轮依次跑全部实现，抵消系统抖动），取中位数；另用 12 次 `Measure-Command`
  手测复核。2026-12-06，本机 Windows x64。

## 2. 功能矩阵

| 能力 | Scoop 0.6.1 | hok-shim（本次之后） |
|---|---|---|
| `path` / `args` / `cwd`·`workdir` / `elevate`·`runas` | ✅ | ✅ |
| 多行 `args` | ✅ 按行累积 | ✅ 按行累积 |
| `args` 里的引号 | 命令行语法（`"a b"` = 1 个参数，`""` = 1 个空参数） | ✅ 相同 |
| `env:` / `env?:`（未设置才生效）/ `env!:`（强制） | ✅ | ✅ |
| `%ENV%` 展开范围 | `path`/`cwd`/env 值；**不展开 `args`** | ✅ 相同 |
| `%~dp0` | `args`/`cwd`/env → 目标目录；`path` → shim 目录 | ✅ 相同 |
| `.shim` 字段大小上限 | 无 | ✅ 无（按数据分配进程堆） |
| `.shim` 文件大小上限 | 无（50 KB 实测可读） | ✅ 无（整读） |
| `key=value`（等号不带空格） | ✅ | ✅ |
| 畸形行 | 报错并 exit 1（`Shim: malformed line …`） | ✅ 相同（SH2） |
| 启动失败诊断 | 打印命令 + Win32 错误码，exit 1 | ✅ 相同（SH2） |
| 能力声明（PE VersionInfo `Features:`） | ✅（`scoop shim info -v` 依赖它） | ✅（G2，`shim.rc.in` + `build.rs`） |
| `scoop shim update` / `alter`、模板包、`shim` 配置、auto refresh | ✅ | ✅（G3） |
| 架构模板 | x86 / x64 / arm64 | 仅构建宿主架构（G3 附带，未落地） |
| PE 子系统处理 | 单模板 + 安装时 `Set-PESubsystem` 改写 | 两个预构建变体，按目标 PE 选择（等效，省一次改写） |
| `~\..\` 相对目标 | ❌（按普通相对路径解析） | ✅（hok 扩展，保留） |

## 3. 一致性探针（hok vs 0.6.1，逐字节比对）

`args` 6000 单元、两行 `args` 累积、`args = "a b" c` + `args = ""`、`path=` 无空格、
6 KB 注释后的 `args`、`%~dp0` 在 `args` —— 6 组输出**全部 SAME**。
补充用例（两行引号跨行、空 `args` 行）官方自身行为不一致（跨行引号直接失败），hok 取"逐行拼接后
交给命令行解析"的宽松处理并已在测试中固化。

## 4. 体积

| 实现 | 字节 | 说明 |
|---|---:|---|
| **hok-shim（SH3 能力声明后，本次）** | **18 432** | 18.0 KB；+1 KB 换 PE `VERSIONINFO` |
| **hok-shim（SH2 诊断后，本次）** | **17 408** | 17.0 KB，console/GUI 各一份；+3.5 KB 换官方诊断 |
| hok-shim（SH1） | 13 824 | 13.5 KB；+1 KB 换取无上限字段 |
| hok-shim（对齐前） | 12 800 | 12.5 KB |
| Scoop 0.6.1（x64） | 25 600 | 官方现役模板 |
| scoopcs 1.1.0 | 9 728 | 更小，但需 .NET |
| kiennq 3.1.2 | 136 192 | 官方旧 lane |
| shim 71 | 115 200 | 官方旧 lane |
| Rust / Zig / C++ 0.1.x | 123 904 / 73 216 / 161 792 | shim_test 对照实现 |

## 5. 速度

中位数（ms），`whoami.exe`，80 轮交错（SH1 的 13.5 KB 构建；SH2 只改诊断路径，未重测）：

| 实现 | median | 相对 direct | 体积 |
|---|---:|---:|---:|
| Direct（无 shim） | 37.2 | — | — |
| **hok-shim** | **65.8** | **+28.6** | 13.5 KB（SH1 构建） |
| Zig shim | 68.0 | +30.8 | 71.5 KB |
| Rust shim | 68.8 | +31.7 | 121 KB |
| C++ shim | 70.6 | +33.4 | 158 KB |
| kiennq 3.1.2 | 87.5 | +50.3 | 133 KB |
| shim 71 | 87.7 | +50.5 | 112 KB |
| scoopcs 1.1.0 | 154.5 | +117.3 | 9.5 KB |
| C# shim | 181.2 | +144.0 | 14.5 KB |
| **Scoop 0.6.1** | **204.1** | **+166.9** | 25.0 KB |

手测复核（12 次 `Measure-Command`，median）：hok 72.9 / 0.6.1 217.7 / kiennq 87.5 / direct 40.3。
0.6.1 的约 160 ms 固定开销对 `whoami.exe` 与 `cmd /c exit` 都在，属 shim 侧；**未定位根因**，
报告只陈述测量结果。数据随杀软/调度波动，比较中位数而非单次。

## 6. 差距清单（"比官方更好"还差什么）

| ID | 差距 | 建议 |
|---|---|---|
| **G1（SH2）** | ~~诊断：启动失败只有 exit 1；畸形行被静默忽略~~ **已修** | 启动失败按官方格式打印命令 + Win32 错误并 exit 1；畸形行按官方 fatal；invalid UTF-8 / 空 `env:` 名警告后跳过。14 组探针与官方 0.6.1 逐字节相同 |
| **G2（SH3）** | ~~能力声明：0.6.1 在 PE VersionInfo 写 `Features:`，`scoop shim info -v` 据此展示 body 版本/来源/能力~~ **已修** | hok-shim 写同样的 VersionInfo；`hok shim info` 改为官方属性列表并新增 `-v`（Body/Features，按能力展开 `%~dp0`/`%ENV%`） |
| **G3（SH3）** | ~~`scoop shim update` / `alter`、shim 模板包（`shim` 配置 + `shim_auto_refresh`）~~ **已落地**；**余项：x86/arm64 内置模板** | update/alter 语义与退出码、模板包回退告警、安装/配置变更自动刷新均对齐；架构模板需跨架构预构建产物，另立决策 |

## 7. 复跑

```powershell
cargo build -p hok-shim --release
# 官方 shim 来自兄弟目录，worktree 里用环境变量指过去
$env:SCOOP_SHIMS = '<...>\Scoop\supporting\shims'
python scripts/benchmark_shims.py
```

`build.rs` 会用 `rc.exe` 或 `llvm-rc` 编译 `crates/hok-shim/shim.rc.in`（`RC` 可覆盖），
没有资源编译器的环境无法构建 shim；能力声明的读取端测试在
`crates/libscoop/src/shim.rs`（解析内嵌字节）。

字段探针在 `crates/hok-shim/tests/shim_fields.rs`，诊断探针在
`crates/hok-shim/tests/diagnostics.rs`（两者随 `cargo test -p hok-shim` 跑）。

## 8. 迁移影响（一次性行为变化）

旧 hok 写 `.shim` 时把多个 `args` 元素用空格拼成一行再加外层引号，例如
`args = "--flag value"`；按 Scoop 语义这是**一个**参数。新解析器执行官方语义，
因此旧安装里这种多参数 shim 会退化为单参数。写入端已改为每个元素一行
（空元素或含空白的元素单独加引号），新安装与 `hok shim add` 重建的 shim 不受影响。
现有安装需要重装或重建对应 shim 才会得到新格式。

SH3 的两处呈现变化：`hok shim info` 从五列表格改为官方属性列表（新增 Path/Type/
Target/Args/Cwd/Elevate/Env/Diagnostics），`-v` 走全局 verbosity 开关；`hok shim
update` 会把旧 Scoop 写入的 `\Sysnative\` 路径迁移成真实的 System32 路径（保留
mtime），因此对导入的旧 shim 树是首次写盘。
