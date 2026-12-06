# hok-shim 对齐 Scoop develop 0.6.1（字段无上限 + .shim 语义）

> 2026-12-06 ｜ 提交 `ed4e4f9` ｜ worktree `.agents/worktrees/shim-develop-parity` ｜ 分支 `shim-develop-parity`

接续 `305c720`（用户参数转发）。该提交只修了 argv tail，`.shim` 字段仍走 `U16Buf::set_utf8`（511 单元），
整文件读取仍封顶 4096 字节。核对发现本地 `../Scoop` 已是 develop 分支（`fbd529c`），其默认 shim 已换成
`supporting/shims/<arch>/shim.exe` 0.6.1——旧 kiennq/71/scoopcs 都已标 `.to_be_removed`。0.6.1 的实测行为：

- 字段与文件**没有任何 511/4 KiB 类上限**（20 000 单元 args、50 KB `.shim` 均正常）；
- `args` 多行累积，引号是命令行语法（`""` 保留为空参数）；`%VAR%` 只在 path/cwd/env 展开，**不展开 args**；
- 环境键有 `env:` / `env?:`（未设置才生效）与 `env!:`（强制），裸键等同 `env:`；
- `%~dp0` 在 args/cwd/env 指目标目录，在 `path` 指 shim 目录。

## 修复（`ed4e4f9`）

- `.shim` 字段改成进程堆 `WStr`（按数据增长、`Drop` 释放），文件整读（`Bytes`），shim 自身路径也改为
  增长式 `GetModuleFileNameW`；新增 `HeapReAlloc`，`GetEnvironmentVariableW` 只用于判断“变量是否已存在”。
- 解析：`key=value` 容忍无空格；`args` 逐行累积且保留引号；path/cwd/env 去一层外层引号并展开 `%VAR%`；
  环境前缀按官方语义落到“默认 / 强制”两档。
- 写入端：每条 manifest 参数写一行 `args = <element>`（仅空白/空元素加引号），与官方 `New-Shim` 一致。

## 测试与对比

- 单测 66、e2e：`argv_forwarding` 4 + 新增 `shim_fields` 8（超长 args、>4 KB 文件、多行 args、引号、cwd、env、args 不展开）。
- 与官方 0.6.1 的 6 组探针输出逐字节相同；两行引号跨行这类官方自身失败的行为，hok 取宽松处理并固化为测试。
- 体积 13 824 B（0.6.1 为 25 600 B），启动中位数 65.8 ms（0.6.1 为 204.1 ms）；方法与数据见
  [`../active/audit/shim-parity-2026-12.md`](../active/audit/shim-parity-2026-12.md)。基准脚本已改为交错采样并纳入官方 shim。

## 已知影响与未做

- 旧 hok 写的多参数 `.shim`（多个元素拼成一行加外层引号）在新语义下会变成单参数；新写入端已修正，
  现有安装需重装或 `hok shim add` 重建才会更新格式。
- 未做：启动失败/畸形行诊断（官方会打印命令与错误码并 exit 1）、PE `Features:` 能力声明、
  `scoop shim update|alter` 与模板包、x86/arm64 模板。已登记 SH2 / SH3。
