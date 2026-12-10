# hok-shim — Native shim launcher for hok

A zero-dependency Windows executable that reads Scoop `.shim` metadata files and launches the target program.

It implements the [Scoop Shim File Format](https://github.com/ScoopInstaller/Shim) with
the semantics of the shim bundled by Scoop's `develop` branch
(`supporting/shims/<arch>/shim.exe`, 0.6.1), so a `.shim` written by either
package manager behaves the same.

hok ships **one** body of this binary. GUI targets get a copy whose PE
`Subsystem` field is flipped when the shim is written, selected from the target
program's own subsystem — see [Shim Variants](#shim-variants).

## What it does

When hok installs a package with executables (`.exe`), it:

1. Writes `shims/{name}.exe` from the shim body, with the subsystem matching
   the target (GUI-subsystem image for GUI targets, console otherwise)
2. Writes `shims/{name}.shim` with target info

When the user runs `{name}` from the command line, the shim reads the `.shim` file, resolves the path, and launches the real executable.

## Shim Variants

The core (`src/lib.rs`, `#![no_std]`) is compiled once; a shim then runs under
one of two PE subsystems, which is the only difference between the two shapes:

| Subsystem | Used for | Behavior |
|-----------|----------|----------|
| console | console apps (`git`, `python`, `reasonix`, …) | The invoking shell **waits** for the shim, so interactive children keep working (stdin is not pre-empted by the shell prompt) |
| GUI | GUI apps (`vscode`, `notepad`, …) | **No console window** on double-click; the shell does **not** wait — same UX as running the GUI program directly |

hok picks the subsystem at shim-creation time by reading the target's PE
`Subsystem` field (`2` = GUI, `3` = console), then writes the body with that
field flipped (`internal::pe::set_subsystem`). Unknown or unreadable targets
default to the console subsystem — conservative, since a console flash on
double-click is a lesser evil than breaking interactive console programs.

This is the route Scoop's develop shim takes as well: one template per
architecture plus a `Set-PESubsystem` rewrite of the copied binary. The two
images therefore differ in exactly one byte (the low byte of the field), which
`gui_stub_is_the_console_body_with_the_subsystem_flipped` pins down.

## Shim File Format

`.shim` files are plain text (UTF-8, CRLF or LF), one field per line. `key =
value` and `key=value` are both accepted. Lines starting with `#`, `;`, or
`//`, as well as blank lines, are ignored as comments.

### Syntax

```text
path = <path to executable>
args = <arguments>          # repeatable; the lines accumulate
cwd = <working directory>
elevate = true|false|1|0|yes|no
NAME = <environment variable override>
env:NAME = <default value>  # only set when the variable is absent
env?:NAME = <default value> # same runtime behaviour; body-provided default
env!:NAME = <forced value>  # always overrides the parent environment
```

### Fields

| Field | Required | Aliases | Description |
|-------|----------|---------|-------------|
| `path` | ✅ | | Target executable path. Supports `~\..\` (hok extension, resolved against the shim dir) or absolute/relative paths |
| `args` | | | Arguments passed to the target. Each `args` line is command-line text; repeated lines accumulate in order |
| `cwd` | | `workdir` | Working directory for the target process |
| `elevate` | | `runas` | Request UAC elevation. Valid values: `true`, `1`, `yes` |
| `env:NAME` / `env?:NAME` | | | Environment default — set only when the parent environment does not define `NAME` |
| `env!:NAME` | | | Environment override — always set, even when the parent defines `NAME` |
| Any other name | | | Same as `env:NAME` (a default, not a forced override) |

### Value Quoting

`path`, `cwd`, and environment values may be wrapped in double quotes (e.g.
`path = "C:\Program Files\app.exe"`); one surrounding pair is stripped. In
`args`, quotes are command-line syntax and are passed through as such — `args =
"a b"` is one argument, `args = ""` is one empty argument.

### Variable Expansion

- **`%ENV%`** — Expands environment variables in `path`, `cwd`, and environment
  values via `ExpandEnvironmentStringsW`. Unknown variables (e.g.
  `%NONEXISTENT_VAR%`) are preserved as-is. **`args` is never expanded**: it is
  command-line text, and pre-expanding it would substitute the parent's value
  even when the same `.shim` overrides that variable.
- **`%~dp0`** — Expands to the **target executable's directory** with a trailing
  backslash in `args`, `cwd`, and environment values; in `path` it expands to
  the **shim's directory**. All occurrences are replaced.

### Argument Passing

User-provided runtime arguments are appended after those defined in `args`. For example, with `args = --verbose` in `.shim` and running `app.exe --output file`, the target receives `--verbose --output file`.

There is **no fixed cap** on `.shim` field values or on the file itself: strings
and the file are sized to the data. The only limit is Windows' own
`CreateProcessW` ceiling of 32767 UTF-16 units (terminating NUL included); a
longer command line is truncated there and reported on stderr instead of
failing silently.

### Environment Variables

Any line whose key is not `path`, `args`, `cwd`, `workdir`, `elevate`, or
`runas` is an environment entry. `env!:` forces the value; a bare key, `env:`,
and `env?:` only set it when absent, matching Scoop's develop shim.

### Comments

| Prefix | Example |
|--------|---------|
| `#` | `# this is a comment` |
| `;` | `; also a comment` |
| `//` | `// also a comment` |

### Exit Codes

The shim waits for the child process to finish and forwards its exit code. If the shim fails internally, it exits with code 1.

### Diagnostics

Startup failures match Scoop's develop shim (0.6.1): the shim writes to stderr
and exits 1. Platform errors include the Win32 code and the system text, and a
failed launch prints the command it tried to run:

- cannot open or read the `.shim` file —
  `Shim: Cannot open shim file for read: '<path>' (error 2: ...).`
- missing or empty `path` — `Shim: 'path' not found in shim file '<path>'.`
- `path` beginning with a separator —
  `Shim: 'path' must not begin with a separator in shim file '<path>'.`
- launch failure —
  `Shim: Could not create process with command '<cmd>' (error N: ...).`
- elevation failure — `Shim: Unable to create elevated process (error N: ...).`

A malformed line (no `=`, or an empty key) is fatal:
`Shim: malformed line '<line>' in shim file '<path>': expected 'key = value'.`
An invalid UTF-8 line or an empty `env:` / `env?:` / `env!:` name is reported
and skipped; the target still starts.

## Capability Declaration

Both binaries carry a `VERSIONINFO` resource, which is where Scoop's
`Get-ShimFeatures` reads a shim's self-description from:

- `ProductVersion` — the body version (`hok-shim`'s crate version).
- `Comments` — `Features: cwd env env-force expand dp0 elevate`, the
  capabilities this body actually implements.

`hok shim info -v` reads the same two fields (plus `FileVersion` as a
fallback) out of the shim in front of it, so a replaced body is described by
what it declares rather than by what hok expects. The list is deliberately
honest: each flag corresponds to a shipped behaviour (`cwd`, `env`/`env?:`,
`env!:`, `%ENV%` expansion, `%~dp0`, `elevate`), and Scoop's own reader
resolves values only for the flags it finds.

The resource is compiled by `build.rs` from `shim.rc.in` with `rc.exe` or
`llvm-rc` (set `RC` to pick one explicitly). A body without a declaration is
still a valid shim: `hok shim info -v` shows `unknown` for its version and
features.

## Features

- **Two variants** — console shim for console targets (shell waits, interactive
  stdin works), GUI shim for GUI targets (no console window, shell does not wait)
- **GUI detection** — Hides console for GUI apps (`FreeConsole`)
- **Console attach** — Attaches to parent console for console apps
  (`AttachConsole`), avoiding costly console allocation (+416ms → +29ms
  overhead) when the GUI shim launches a console child
- **Elevation** — Auto-relaunch via ``ShellExecuteExW`` ``runas`` when UAC is required; waits for the child and forwards its exit code
- **Job object** — `KILL_ON_JOB_CLOSE` ensures child process is cleaned up
- **Ctrl+C forwarding** — Ignores Ctrl+C in the shim so the child receives it
- **`.shim` parsing** — `path`, accumulating `args`, `cwd`, `elevate`, and the
  `env:` / `env?:` / `env!:` environment entries
- **Data-sized buffers** — every `.shim` field, the `.shim` file, and the
  command line are sized to the data (process heap); nothing is silently cut at
  512 units or 4 KiB
- **Scoop-parity diagnostics** — startup failures report the command and the
  Win32 error; malformed lines are fatal, like Scoop's develop shim
- **Full-length argument forwarding** — up to the Windows command-line limit

## Performance

> Measured on the **console variant** with `scripts/benchmark_shims.py`
> (2026-12, Windows x64, console target `whoami.exe`, 80 interleaved rounds,
> median). Numbers move with AV/scheduler state; compare medians, not single runs.

| Implementation | Median | Overhead vs direct | Size |
|---------------|--------|-------------------:|-----:|
| Direct (no shim) | 37.2 ms | — | — |
| **hok-shim** | **65.8 ms** | **+28.6 ms** | **13.5 KB** |
| Zig shim 0.1.2 | 68.0 ms | +30.8 ms | 71.5 KB |
| Rust shim 0.1.1 | 68.8 ms | +31.7 ms | 121 KB |
| C++ shim 0.1.1 | 70.6 ms | +33.4 ms | 158 KB |
| kiennq 3.1.2 (Scoop, deprecated) | 87.5 ms | +50.3 ms | 133 KB |
| shim 71 (Scoop, deprecated) | 87.7 ms | +50.5 ms | 112 KB |
| scoopcs 1.1.0 (Scoop, deprecated) | 154.5 ms | +117.3 ms | 9.5 KB |
| C# shim 0.1.1 | 181.2 ms | +144.0 ms | 14.5 KB |
| Scoop develop 0.6.1 (default) | 204.1 ms | +166.9 ms | 25.0 KB |

The size column is from the measured (SH1) build; the SH2 diagnostics and the
SH3 `VERSIONINFO` resource grew the release binary to 18.0 KB. hok-shim still
has the **smallest native binary**
(18.0 KB vs 25 KB for Scoop's current template and 70–160 KB for the
third-party shims) and is the **fastest native shim** in this harness. The
~167 ms fixed cost measured for Scoop's 0.6.1 template has not been root-caused;
it is visible for both `whoami.exe` and `cmd /c exit` targets, so it is
shim-side, not target-side.

Key optimization: `AttachConsole` for console targets avoids Windows allocating a new console (~400ms penalty) when a GUI-subsystem shim starts a console child.

## Benchmarking

To reproduce benchmark results:

```powershell
# Build hok-shim
cargo build -p hok-shim --release

# Run benchmark (requires Python; reads the sibling ../Scoop checkout when present,
# override SCOOP_SHIMS / SHIM_TEST for another layout)
python scripts/benchmark_shims.py
```

## Specification Compliance

| Requirement | Status | Notes |
|-------------|--------|-------|
| `path` | ✅ | `~\..\` (hok extension), absolute and relative paths |
| `args` | ✅ | Repeatable; lines accumulate as command-line text |
| `cwd` / `workdir` | ✅ | Both field names accepted |
| `elevate` / `runas` | ✅ | Both field names accepted |
| Environment overrides | ✅ | Bare, `env:`, `env?:` (default) and `env!:` (force) |
| Comments `#` `;` `//` | ✅ | |
| Value quoting `"..."` | ✅ | Field values unquoted; `args` keeps quotes as syntax |
| `%ENV%` expansion | ✅ | `path`, `cwd`, env values — not `args` |
| `%~dp0` expansion | ✅ | Target dir in `args`/`cwd`/env; shim dir in `path` |
| No field / file size cap | ✅ | Sized to the data |
| User argument forwarding | ✅ | Appended after `args` from `.shim` |
| Exit code forwarding | ✅ | |
| UTF-8 BOM | ✅ | Automatically stripped |
| Case-insensitive keys | ✅ | |
| `~\..\` path resolution | ✅ | Resolved relative to shim directory |
| GUI subsystem detection | ✅ | Via PE header parsing (no `shell32`) |

## Implementation

- Language: Rust (`#![no_std]`, `#![no_main]`)
- Dependencies: **zero** — all raw Win32 FFI via `extern "system"`
- Memory: no `alloc` crate; `.shim` field strings and the file are process-heap
  buffers sized to the data and freed on drop; the command line uses an inline
  1024-unit buffer for short lines and a heap buffer beyond that
- Binary size: **18.0 KB** release build (17.0 KB before the `VERSIONINFO`
  resource, which `hok shim info -v` reads)
- Imported DLLs: `kernel32.dll` + `shell32.dll` (elevation only)
- Ctrl+C forwarding via `SetConsoleCtrlHandler(ignore_ctrl_c, TRUE)` — real handler function returns TRUE, letting child process receive the signal via console inheritance

## Build

```powershell
cargo build -p hok-shim --release
```

The binary is at `target/release/hok-shim.exe` (console subsystem); GUI shims
are produced from it when a shim is written.

`build.rs` compiles `shim.rc.in` into the binary, so a resource compiler must
be reachable: `rc.exe` (MSVC) or `llvm-rc`, discovered on `PATH`; set `RC` to
point at one explicitly.

## Embedding

Since hok 0.2.0, the `hok-shim` body is automatically built and **embedded into
`hok.exe`** at compile time via `libscoop/build.rs` (`HOK_SHIM_BYTES`). No
separate build step is needed for normal usage.
