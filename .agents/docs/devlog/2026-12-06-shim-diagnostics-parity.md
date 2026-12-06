# hok-shim 诊断对齐 Scoop develop 0.6.1（启动失败 + 畸形行）

> 2026-12-06 ｜ 提交 `6517f99` ｜ worktree `.worktrees/shim-diagnostics` ｜ 分支 `shim-diagnostics`

接续 `ed4e4f9`（字段无上限）与 SH1 收尾 `0e2a23f`。本次只补 shim 的"外围面"诊断：
启动失败不再静默 exit 1，畸形 `.shim` 行不再被静默跳过。

## 官方实测（0.6.1 x64 自带 `shim.exe`）

- 打开失败：`Shim: Cannot open shim file for read: '<path>' (error 2: …).`
- 缺/空 `path`：`Shim: 'path' not found in shim file '<path>'.`
- `path` 以分隔符开头：`Shim: 'path' must not begin with a separator …`
- 启动失败：`Shim: Could not create process with command '<cmd>' (error N: …).`
- 提权失败：`Shim: Unable to create elevated process (error N: …).`
- 畸形行 fatal：`Shim: malformed line '<line>' in shim file '<path>': expected 'key = value'.`
- invalid UTF-8 行、空 `env:`/`env?:`/`env!:` 名：警告后跳过，目标照常启动。

错误码后的系统文案由 `FormatMessageW` 本地化；`<cmd>` 是实际传给 `CreateProcessW` 的命令行。

## 修复（`6517f99`）

- 新增宽字符 stderr 输出：控制台走 `WriteConsoleW`，重定向走 UTF-8，与官方一致；
  新增 `FormatMessageW` 取系统文案，消息格式逐字节对齐。
- 失败点全部接上诊断：module path、`.shim` 打开/读取、缺/空 `path`、分隔符开头、
  `CreateProcessW`、`ShellExecuteExW`、`ResumeThread`（失败时终止挂起的子进程，不再死等）。
- 解析器把"无 `=` / 空 key"判为畸形并按官方 fatal；invalid UTF-8 与空 env 名警告后跳过。
  畸形行取"打印并 exit 1"是用户拍板的方案（官方语义）。
- `.shim` 读取错误区分 open/read；空文件按成功读取处理，随后报缺 `path`（与官方一致）。

## 验证

- 15 组探针对比官方 0.6.1：缺文件、空文件、仅注释、缺/空 path、空 key、畸形行（含前导空格）、
  分隔符开头、目标不存在、目标为目录、坏 cwd、启动命令含引号/空格、invalid UTF-8、空 env 名，
  **stderr 与退出码逐字节相同**。
- `cargo test -p hok-shim`：70 单测 + 4 argv + 9 diagnostics + 8 fields 全绿；
  `cargo clippy -p hok-shim --all-targets -- -D warnings`、`cargo test --workspace` 通过。
- release 体积 17 408 B（17.0 KB，SH1 为 13 824 B；仍小于官方 25 600 B）。

## 影响与未做

- 行为变化：畸形 `.shim` 从"静默忽略该行并继续"改为"报错并 exit 1"。hok/Scoop 生成的 `.shim`
  不会触发；只有损坏或手改错的文件会从"带病启动"变为明确失败。
- 未做（SH3）：PE `Features:` 能力声明、`hok shim info -v` 展示、`shim update|alter` 与模板包、
  x86/arm64 模板。
