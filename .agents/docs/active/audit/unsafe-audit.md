# unsafe 审计清单 — 阶段 5（unsafe_code = deny 落地）

> 生成：2026-08 · 分支 refactor/edition-2024 · 配合 .agents/docs/reports/refactor/prompts/phase-5-prompt.md
> 目的：逐一审计仓库内所有 unsafe 的用途，分类为「可消除 / 必要 FFI / 误报」，
> 作为 unsafe_code = deny 落地的前提与豁免清单。

## 结论摘要

| Crate | deny? | unsafe 数 | 处理 |
|---|---|---|---|
| hok（root） | ✅ deny | 0 | 无 unsafe，直接 deny |
| libscoop | ✅ deny | 18→16 | env.rs 1 处已消除；os.rs/permission.rs 模块级豁免 |
| hok-i18n-derive | ✅ deny | 0 | proc-macro，零 unsafe，直接 deny |
| hok-shim | ⚠️ deny + crate 级 allow | 77 | no_std FFI 本质，整 crate 豁免（方案 B）；2026-12 二次对齐后重新统计（见下） |
| innospect | ✅ deny（既有） | 0 真实 | 1 处「unsafe」字样仅出现在注释中，误报。**2026-09-19 起 vendored crate 已退役**，改用 registry `innospect 0.1.4`（其 manifest 自带同一组 deny lints） |

## 逐处审计

### crates/hok-shim/src/lib.rs（69 处）— 必要 FFI（shim 本质）
no_std、no alloc 的 Scoop shim 生成器，整个实现就是 Win32 FFI：
- shim_memcpy / shim_memset / shim_memcmp（#![no_std] 下为编译器生成的调用提供 CRT 语义）
- unsafe extern "system" { … } Win32 声明块（CreateProcessW、GetModuleFileNameW、Job 对象等）
- core::slice::from_raw_parts 缓冲区读写、u16_strlen、expand_env、create_job、do_elevate、entry 等
- **2026-12 第一批**：`GetProcessHeap` / `HeapAlloc` / `HeapFree` — 命令行长度由数据决定，
  短行仍走栈缓冲（1024 单元），超出才按实际长度分配进程堆缓冲；分配由 `CmdLine` 独占并在 `Drop` 里成对释放，
  `CreateProcessW` 返回后 / `do_elevate` 结束时即释放。上限取 Windows 命令行限制 32767 单元，超限显式写 stderr。
- **2026-12 第二批（对齐 Scoop develop 0.6.1）**：`HeapReAlloc`（`WStr` 扩容与 `.shim` 整文件读取）。
  `.shim` 字段（`path`/`args`/`cwd`/env 值）改为 `WStr`：进程堆缓冲按数据增长，`Drop` 成对 `HeapFree`；
  `.shim` 文件整读（不再 4096 字节截断）；`GetEnvironmentVariableW`（同一声明块）只用于判断
  `env:`/`env?:`/裸键的“未设置才生效”，不做写入。所有缓冲的生命周期都在单次 `entry()` 内，无静态/跨线程共享。
- **分类**：必要 FFI，deny 不现实 → **crate 级 #![allow(unsafe_code)]（方案 B，附理由注释）**

### crates/hok-shim/src/bin/hok-shim.rs / hok-shim-gui.rs（各 4 处）— 必要 FFI
panic handler 调 hok_shim::write_stderr、entry point 调 hok_shim::entry()。
- **分类**：必要 FFI → 随 crate 一并 #![allow(unsafe_code)]

### crates/hok-shim/src/bin/argv-echo.rs / tests/argv_forwarding.rs — 零 unsafe
端到端参数转发的测试探针与测试（2026-12 随长参数修复新增）。

### crates/libscoop/src/internal/os.rs（16 处）— 必要 FFI（Win32 进程/提权/环境广播）
- 5 个 unsafe extern "system" 块（kernel32 进程枚举、shell32 IsUserAnAdmin、ShellExecuteExW、ShellExecuteW、user32 SendMessageTimeoutW）
- CreateToolhelp32Snapshot / Process32FirstW / OpenProcess / QueryFullProcessImageNameW / CloseHandle 等进程扫描
- SendMessageTimeoutW（user32）：`publish_env_change()` 给 `internal::env::set` 在写入后广播 `WM_SETTINGCHANGE`/`Environment`（对齐官方 `Publish-EnvVar`，`lib/system.ps1:5-28`）
- **分类**：必要 FFI → **模块级 #![allow(unsafe_code)]**

### crates/libscoop/src/permission.rs（3 处）— 必要 FFI（Windows ACL）
GetNamedSecurityInfoW / SetEntriesInAclW / SetNamedSecurityInfoW（windows-sys 原生 ACL）。
- **分类**：必要 FFI → **模块级 #![allow(unsafe_code)]**

### crates/libscoop/src/internal/env.rs（1 处）— 可消除 ✅ 已消除
to_utf16_bytes 用 std::slice::from_raw_parts 把 Vec<u16> 重解释为 Vec<u8>。
- **分类**：可消除（非 FFI，纯字节重解释）→ 用安全 u16::to_le_bytes() 循环替代
- **提交**：950489a refactor(libscoop): drop unsafe byte reinterpretation in env.rs

### crates/innospect/src/lib.rs（1 处「unsafe」字样）— 误报
unsafe 仅出现在第 36 行 // The … unsafe_code, … 注释中，非真实 unsafe 代码。
- **分类**：误报（注释）→ 无需处理；[lints.rust] unsafe_code = "deny" 已生效

## 豁免清单（局部 allow）
- libscoop：internal::os、permission（模块级 #![allow(unsafe_code)]）
- hok-shim：crate 级 #![allow(unsafe_code)]（lib.rs + 2 个 bin）
- 其余 crate（hok / libscoop 其余模块 / hok-i18n-derive / innospect）零 allow，deny 全量生效

## 落地提交
- 950489a refactor(libscoop): drop unsafe byte reinterpretation in env.rs
- 10d7cb4 chore: enable unsafe_code = deny guardrail across safe crates
