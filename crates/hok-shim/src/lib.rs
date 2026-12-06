//! hok-shim — Shim launcher for hok (no_std, no alloc).
//!
//! Conformant with the Scoop Shim File Format specification
//! (https://github.com/ScoopInstaller/Shim) and with the semantics of the
//! shim shipped by Scoop's `develop` branch (`supporting/shims/<arch>/shim.exe`
//! 0.6.1):
//!
//! - `args` lines accumulate (each line is command-line text, quotes are
//!   syntax, not a wrapper to strip);
//! - `path` / `cwd` / environment values drop one pair of surrounding quotes
//!   and expand `%ENV%`; `args` is never environment-expanded;
//! - `%~dp0` expands to the target's directory in `args`/`cwd`/env values and
//!   to the shim's directory in `path`;
//! - environment keys accept the `env:`, `env?:` (set only when absent) and
//!   `env!:` (force) prefixes; a bare key behaves like `env:`;
//! - no fixed field/file caps: strings and the `.shim` file are sized to the
//!   data (process heap), the only ceiling is Windows' own limits;
//! - diagnostics match the official shim: startup failures print the command
//!   and Win32 error, malformed lines are fatal, and invalid UTF-8 / empty
//!   `env:` names are reported and skipped.
//!
//! Reads `{exe}.shim` → finds target path → launches with CreateProcessW.
//! Handles GUI detection, elevation, job object, Ctrl+C forwarding.
//!
//! This library crate holds the shared core used by both shim variants:
//! - `hok-shim` (console subsystem — console targets; the invoking shell
//!   waits for the shim, so interactive children keep working)
//! - `hok-shim-gui` (GUI subsystem — GUI targets; no console window on
//!   double-click, and the shell does not wait, like running the GUI
//!   program directly)
//!
//! The PE entry points and the panic handler live in the bin targets.

// `hok-shim` is a `no_std` shim launcher whose whole body is Win32 FFI
// (CreateProcessW, job objects, GUI detection) — unsafe is inherent here, so
// this crate carries a deliberate, documented exemption to the crate-level
// `unsafe_code = deny` guardrail instead of module-local allows.
#![allow(unsafe_code)]
#![no_std]
#![cfg_attr(test, allow(dead_code))]

#[cfg(test)]
extern crate std;

// ── C runtime intrinsics ────────────────────────────────────────────

// Provide memcpy/memset/memcmp for compiler-generated calls.
// Duplicate with CRT symbols — resolved via /ALTERNATENAME in build.rs.
// Uniquely named (shim_*), so exporting them under `cargo test` too is
// harmless and avoids the lib test harness's memcpy/memset references
// being redirected to missing symbols.

// MSVC C++ exception-handling frame function, referenced by the prebuilt
// `core` rlib's `.xdata` EH tables. Never invoked — the shims build with
// `panic = "abort"` — but the symbol must resolve at link time. Not needed
// under `cargo test` (std links the real vcruntime symbol).
#[cfg(all(windows, not(test)))]
#[unsafe(no_mangle)]
pub extern "C" fn __CxxFrameHandler3() -> i32 {
    0
}

#[unsafe(no_mangle)]
/// Copy `n` bytes from `src` to `dst`.
///
/// # Safety
///
/// `dst` and `src` must be valid for reads/writes of `n` bytes and must not
/// overlap.
pub unsafe extern "C" fn shim_memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    unsafe {
        for i in 0..n {
            *dst.add(i) = *src.add(i);
        }
        dst
    }
}
#[unsafe(no_mangle)]
/// Fill `n` bytes of `dst` with `c` (as an unsigned byte).
///
/// # Safety
///
/// `dst` must be valid for writes of `n` bytes.
pub unsafe extern "C" fn shim_memset(dst: *mut u8, c: i32, n: usize) -> *mut u8 {
    unsafe {
        for i in 0..n {
            *dst.add(i) = c as u8;
        }
    }
    dst
}
#[unsafe(no_mangle)]
/// Compare `n` bytes of `a` and `b`, returning a negative, zero, or positive
/// value like `memcmp`.
///
/// # Safety
///
/// `a` and `b` must be valid for reads of `n` bytes.
pub unsafe extern "C" fn shim_memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    unsafe {
        for i in 0..n {
            let diff = (*a.add(i) as i32) - (*b.add(i) as i32);
            if diff != 0 {
                return diff;
            }
        }
        0
    }
}

// ── FFI ───────────────────────────────────────────────────────────────

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleFileNameW(hModule: isize, lpFilename: *mut u16, nSize: u32) -> u32;
    fn GetCommandLineW() -> *mut u16;
    fn GetFullPathNameW(
        lpFileName: *const u16,
        nBufferLength: u32,
        lpBuffer: *mut u16,
        lpFilePart: *mut *mut u16,
    ) -> u32;
    fn ExpandEnvironmentStringsW(lpSrc: *const u16, lpDst: *mut u16, nSize: u32) -> u32;
    fn GetEnvironmentVariableW(lpName: *const u16, lpBuffer: *mut u16, nSize: u32) -> u32;
    fn CreateFileW(
        lpFileName: *const u16,
        dwDesiredAccess: u32,
        dwShareMode: u32,
        lpSecurityAttributes: *const u8,
        dwCreationDisposition: u32,
        dwFlagsAndAttributes: u32,
        hTemplateFile: isize,
    ) -> isize;
    fn ReadFile(
        hFile: isize,
        lpBuffer: *mut u8,
        nNumberOfBytesToRead: u32,
        lpNumberOfBytesRead: *mut u32,
        lpOverlapped: *const u8,
    ) -> i32;
    fn CloseHandle(hObject: isize) -> i32;
    fn SetEnvironmentVariableW(lpName: *const u16, lpValue: *const u16) -> i32;
    fn CreateProcessW(
        lpApplicationName: *const u16,
        lpCommandLine: *mut u16,
        lpProcessAttributes: *const u8,
        lpThreadAttributes: *const u8,
        bInheritHandles: i32,
        dwCreationFlags: u32,
        lpEnvironment: *const u8,
        lpCurrentDirectory: *const u16,
        lpStartupInfo: *mut u8,
        lpProcessInformation: *mut u8,
    ) -> i32;
    fn WaitForSingleObject(hHandle: isize, dwMilliseconds: u32) -> u32;
    fn GetExitCodeProcess(hProcess: isize, lpExitCode: *mut u32) -> i32;
    fn CreateJobObjectW(lpJobAttributes: *const u8, lpName: *const u16) -> isize;
    fn SetInformationJobObject(
        hJob: isize,
        JobObjectInfoClass: i32,
        lpJobObjectInfo: *const u8,
        cbJobObjectInfoLength: u32,
    ) -> i32;
    fn AssignProcessToJobObject(hJob: isize, hProcess: isize) -> i32;
    fn FreeConsole() -> i32;
    fn AttachConsole(dwProcessId: u32) -> i32;
    fn SetConsoleCtrlHandler(HandlerRoutine: isize, Add: i32) -> i32;
    fn GetStdHandle(nStdHandle: u32) -> isize;
    fn GetFileType(hFile: isize) -> u32;
    fn WriteFile(
        hFile: isize,
        lpBuffer: *const u8,
        nNumberOfBytesToWrite: u32,
        lpNumberOfBytesWritten: *mut u32,
        lpOverlapped: *const u8,
    ) -> i32;
    fn WriteConsoleW(
        hConsoleOutput: isize,
        lpBuffer: *const u16,
        nNumberOfCharsToWrite: u32,
        lpNumberOfCharsWritten: *mut u32,
        lpReserved: *const u8,
    ) -> i32;
    fn WideCharToMultiByte(
        CodePage: u32,
        dwFlags: u32,
        lpWideCharStr: *const u16,
        cchWideChar: i32,
        lpMultiByteStr: *mut u8,
        cbMultiByte: i32,
        lpDefaultChar: *const u8,
        lpUsedDefaultChar: *mut i32,
    ) -> i32;
    fn FormatMessageW(
        dwFlags: u32,
        lpSource: *const u8,
        dwMessageId: u32,
        dwLanguageId: u32,
        lpBuffer: *mut u16,
        nSize: u32,
        Arguments: *const u8,
    ) -> u32;
    fn ResumeThread(hThread: isize) -> u32;
    fn TerminateProcess(hProcess: isize, uExitCode: u32) -> i32;
    fn GetLastError() -> u32;
    fn GetProcessHeap() -> isize;
    fn HeapAlloc(hHeap: isize, dwFlags: u32, dwBytes: usize) -> *mut u8;
    fn HeapReAlloc(hHeap: isize, dwFlags: u32, lpMem: *mut u8, dwBytes: usize) -> *mut u8;
    fn HeapFree(hHeap: isize, dwFlags: u32, lpMem: *mut u8) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteExW(lpExecInfo: *mut u8) -> i32;
}

// ── Constants ──────────────────────────────────────────────────────────

/// Longest command line Windows accepts, in UTF-16 units including the
/// terminating NUL (`CreateProcessW`'s documented `lpCommandLine` limit).
const CMDLINE_MAX_U16: usize = 32767;
/// Command lines shorter than this are assembled in an inline stack buffer;
/// longer ones get a heap buffer sized to the data.
const CMDLINE_STACK_U16: usize = 1024;
/// Upper bound on `env:` lines in one `.shim` file. Each entry carries its own
/// heap strings; overflow is reported on stderr instead of being dropped
/// silently. (Scoop has no documented cap; real files carry a handful.)
const EVARS_MAX: usize = 64;
const GENERIC_READ: u32 = 0x8000_0000;
const FILE_SHARE_READ: u32 = 1;
const OPEN_EXISTING: u32 = 3;
const INVALID_HANDLE: isize = -1;
const NULL_HANDLE: isize = 0;
const ERROR_ELEVATION_REQUIRED: u32 = 740;
const ERROR_INVALID_FUNCTION: u32 = 1;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_FILENAME_EXCED_RANGE: u32 = 206;
const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
const FILE_TYPE_CHAR: u32 = 2;
const CP_UTF8: u32 = 65001;
const FORMAT_MESSAGE_FROM_SYSTEM: u32 = 0x0000_1000;
const FORMAT_MESSAGE_IGNORE_INSERTS: u32 = 0x0000_0200;
const FORMAT_MESSAGE_MAX_WIDTH_MASK: u32 = 0x0000_00FF;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
const CREATE_SUSPENDED: u32 = 4;
const INFINITE: u32 = 0xFFFF_FFFF;
const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;

static EMPTY_U16: [u16; 1] = [0];

/// Abort the shim after reporting an allocation failure. Field strings are
/// sized to the data; an OOM here means the process is already unusable.
fn oom() -> ! {
    unsafe { write_stderr(b"shim: out of memory\n") };
    #[cfg(not(test))]
    {
        exit_process(1)
    }
    #[cfg(test)]
    {
        panic!("shim: out of memory")
    }
}

/// Heap-owned, NUL-terminated UTF-16 string, sized to the data.
///
/// Replaces the old `[u16; 512]` fields: Scoop's develop shim has no 511-unit
/// cap on any `.shim` field, so neither does this one. Growth is amortized
/// (double, at least the required size) from the process heap.
struct WStr {
    ptr: *mut u16,
    len: usize,
    cap: usize,
}

impl WStr {
    fn new() -> Self {
        WStr {
            ptr: core::ptr::null_mut(),
            len: 0,
            cap: 0,
        }
    }

    fn with_capacity(cap: usize) -> Self {
        let cap = cap.max(1);
        let ptr = unsafe { HeapAlloc(GetProcessHeap(), 0, cap * 2) } as *mut u16;
        if ptr.is_null() {
            oom();
        }
        unsafe { *ptr = 0 };
        WStr { ptr, len: 0, cap }
    }

    fn from_slice(s: &[u16]) -> Self {
        let mut out = Self::with_capacity(s.len());
        out.push_slice(s);
        out
    }

    fn as_slice(&self) -> &[u16] {
        if self.ptr.is_null() {
            return &[];
        }
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }

    fn as_ptr(&self) -> *const u16 {
        if self.ptr.is_null() {
            EMPTY_U16.as_ptr()
        } else {
            self.ptr
        }
    }

    /// Writable pointer for Win32 calls; the buffer is NUL-terminated at
    /// `len`. Only valid after [`WStr::with_capacity`].
    fn mut_ptr(&mut self) -> *mut u16 {
        self.ptr
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn clear(&mut self) {
        self.len = 0;
        if !self.ptr.is_null() {
            unsafe { *self.ptr = 0 };
        }
    }

    /// Set the length of a buffer filled by a Win32 call, keeping a NUL after
    /// the last unit.
    fn set_len(&mut self, len: usize) {
        debug_assert!(len < self.cap);
        self.len = len;
        unsafe { *self.ptr.add(len) = 0 };
    }

    fn reserve(&mut self, extra: usize) {
        let needed = self.len + extra + 1;
        if needed <= self.cap {
            return;
        }
        let new_cap = core::cmp::max(self.cap.saturating_mul(2), needed);
        let bytes = new_cap * core::mem::size_of::<u16>();
        // `HeapReAlloc` rejects a NULL pointer (unlike CRT `realloc`), so an
        // empty `WStr` starts with `HeapAlloc`.
        let ptr = if self.ptr.is_null() {
            (unsafe { HeapAlloc(GetProcessHeap(), 0, bytes) }) as *mut u16
        } else {
            (unsafe { HeapReAlloc(GetProcessHeap(), 0, self.ptr as *mut u8, bytes) }) as *mut u16
        };
        if ptr.is_null() {
            oom();
        }
        self.ptr = ptr;
        self.cap = new_cap;
    }

    fn push_u16(&mut self, c: u16) {
        self.reserve(1);
        unsafe { *self.ptr.add(self.len) = c };
        self.len += 1;
        unsafe { *self.ptr.add(self.len) = 0 };
    }

    fn push_slice(&mut self, s: &[u16]) {
        if s.is_empty() {
            return;
        }
        self.reserve(s.len());
        unsafe {
            core::ptr::copy_nonoverlapping(s.as_ptr(), self.ptr.add(self.len), s.len());
            *self.ptr.add(self.len + s.len()) = 0;
        }
        self.len += s.len();
    }

    fn push_utf8(&mut self, s: &[u8]) {
        let Ok(text) = core::str::from_utf8(s) else {
            return;
        };
        self.reserve(text.len());
        for c in text.encode_utf16() {
            unsafe { *self.ptr.add(self.len) = c };
            self.len += 1;
        }
        unsafe { *self.ptr.add(self.len) = 0 };
    }

    fn set_from_utf8(&mut self, s: &[u8]) {
        self.clear();
        self.push_utf8(s);
    }

    fn dupe(&self) -> Self {
        Self::from_slice(self.as_slice())
    }
}

impl Drop for WStr {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                HeapFree(GetProcessHeap(), 0, self.ptr as *mut u8);
            }
            self.ptr = core::ptr::null_mut();
        }
    }
}

/// Heap-owned byte buffer holding the whole `.shim` file (no 4 KiB cap).
struct Bytes {
    ptr: *mut u8,
    len: usize,
}

impl Bytes {
    fn as_slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Bytes {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                HeapFree(GetProcessHeap(), 0, self.ptr);
            }
            self.ptr = core::ptr::null_mut();
        }
    }
}

// ── Low-level helpers ─────────────────────────────────────────────────

/// Write to stderr. Used by the bin targets' panic handlers.
///
/// # Safety
///
/// `msg` must point to `msg.len()` readable bytes.
pub unsafe fn write_stderr(msg: &[u8]) {
    unsafe {
        let h = GetStdHandle(STD_ERROR_HANDLE);
        if h != NULL_HANDLE && h != INVALID_HANDLE {
            let mut written: u32 = 0;
            WriteFile(
                h,
                msg.as_ptr(),
                msg.len() as u32,
                &mut written,
                core::ptr::null(),
            );
        }
    }
}

/// Write a UTF-16 message to stderr.
///
/// A console receives `WriteConsoleW`, so the text does not depend on the
/// console code page; a redirected handle receives UTF-8, like Scoop's develop
/// shim. Conversion is segmented and never splits a surrogate pair, so the
/// diagnostic is not truncated.
unsafe fn write_stderr_wide(msg: &[u16]) {
    unsafe {
        let h = GetStdHandle(STD_ERROR_HANDLE);
        if h == NULL_HANDLE || h == INVALID_HANDLE {
            return;
        }
        if GetFileType(h) == FILE_TYPE_CHAR {
            let mut written: u32 = 0;
            WriteConsoleW(
                h,
                msg.as_ptr(),
                msg.len() as u32,
                &mut written,
                core::ptr::null(),
            );
            return;
        }

        let mut utf8 = [0u8; 1024];
        let chunk = utf8.len() / 4;
        let mut off = 0usize;
        while off < msg.len() {
            let mut count = core::cmp::min(msg.len() - off, chunk);
            // Never split a surrogate pair across segments: half of one
            // converts to `?`.
            if off + count < msg.len() && (0xD800..=0xDBFF).contains(&msg[off + count - 1]) {
                count -= 1;
            }
            let cb = WideCharToMultiByte(
                CP_UTF8,
                0,
                msg.as_ptr().add(off),
                count as i32,
                utf8.as_mut_ptr(),
                utf8.len() as i32,
                core::ptr::null(),
                core::ptr::null_mut(),
            );
            if cb <= 0 {
                return;
            }
            let mut written: u32 = 0;
            WriteFile(h, utf8.as_ptr(), cb as u32, &mut written, core::ptr::null());
            off += count;
        }
    }
}

/// Whitespace as the Scoop shim spec defines it (Unicode White_Space).
fn is_ws(c: u16) -> bool {
    c == b' ' as u16
        || c == b'\t' as u16
        || c == b'\n' as u16
        || c == b'\r' as u16
        || c == 0x0B
        || c == 0x0C
        || c == 0x0085
        || c == 0x00A0
        || c == 0x1680
        || (0x2000..=0x200A).contains(&c)
        || c == 0x2028
        || c == 0x2029
        || c == 0x202F
        || c == 0x205F
        || c == 0x3000
}

fn push_dec(out: &mut WStr, mut value: u32) {
    let mut buf = [0u16; 10];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' as u16 + (value % 10) as u16;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    out.push_slice(&buf[i..]);
}

/// Append ` (error N: <system text>).\n` exactly like Scoop's develop shim.
unsafe fn append_sys_error(out: &mut WStr, err: u32) {
    unsafe {
        out.push_utf8(b" (error ");
        push_dec(out, err);
        out.push_utf8(b": ");
        let mut buf = [0u16; 256];
        let n = FormatMessageW(
            FORMAT_MESSAGE_FROM_SYSTEM
                | FORMAT_MESSAGE_IGNORE_INSERTS
                | FORMAT_MESSAGE_MAX_WIDTH_MASK,
            core::ptr::null(),
            err,
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            core::ptr::null(),
        ) as usize;
        if n != 0 {
            let mut n = n.min(buf.len());
            while n > 0 && is_ws(buf[n - 1]) {
                n -= 1;
            }
            out.push_slice(&buf[..n]);
        }
        out.push_utf8(b").\n");
    }
}

unsafe fn report_sys(prefix: &[u8], err: u32) {
    unsafe {
        let mut out = WStr::new();
        out.push_utf8(prefix);
        append_sys_error(&mut out, err);
        write_stderr_wide(out.as_slice());
    }
}

unsafe fn report_file_error(action: &[u8], file: &WStr, err: u32) {
    unsafe {
        let mut out = WStr::new();
        out.push_utf8(b"Shim: ");
        out.push_utf8(action);
        out.push_utf8(b": '");
        out.push_slice(file.as_slice());
        out.push_utf8(b"'");
        append_sys_error(&mut out, err);
        write_stderr_wide(out.as_slice());
    }
}

unsafe fn report_malformed(line: &[u8], file: &WStr) {
    unsafe {
        let mut out = WStr::new();
        out.push_utf8(b"Shim: malformed line '");
        out.push_utf8(line);
        out.push_utf8(b"' in shim file '");
        out.push_slice(file.as_slice());
        out.push_utf8(b"': expected 'key = value'.\n");
        write_stderr_wide(out.as_slice());
    }
}

unsafe fn report_missing_path(file: &WStr) {
    unsafe {
        let mut out = WStr::new();
        out.push_utf8(b"Shim: 'path' not found in shim file '");
        out.push_slice(file.as_slice());
        out.push_utf8(b"'.\n");
        write_stderr_wide(out.as_slice());
    }
}

unsafe fn report_separator_path(file: &WStr) {
    unsafe {
        let mut out = WStr::new();
        out.push_utf8(b"Shim: 'path' must not begin with a separator in shim file '");
        out.push_slice(file.as_slice());
        out.push_utf8(b"'.\n");
        write_stderr_wide(out.as_slice());
    }
}

unsafe fn report_create_failure(cmdline: &CmdLine, err: u32) {
    unsafe {
        let mut out = WStr::new();
        out.push_utf8(b"Shim: Could not create process with command '");
        out.push_slice(cmdline.as_slice());
        out.push_utf8(b"'");
        append_sys_error(&mut out, err);
        write_stderr_wide(out.as_slice());
    }
}

unsafe fn u16_strlen(p: *const u16, max: usize) -> usize {
    unsafe {
        let mut i = 0;
        while i < max && *p.add(i) != 0 {
            i += 1;
        }
        i
    }
}

/// Skip argv[0] in a command line and return the remaining arguments.
///
/// argv[0] can be quoted or unquoted. The returned slice borrows the input
/// (the process command line), so the argument tail keeps its real length —
/// there is no copy and no fixed cap that could cut an argument in half.
fn skip_argv0(cmd: &[u16]) -> &[u16] {
    let quote = b'"' as u16;
    let space = b' ' as u16;
    let mut p = 0usize;
    if cmd.first() == Some(&quote) {
        p += 1;
        while p < cmd.len() && cmd[p] != quote {
            p += 1;
        }
        if p < cmd.len() {
            p += 1; // closing quote
        }
    } else {
        while p < cmd.len() && cmd[p] != space {
            p += 1;
        }
    }
    while p < cmd.len() && cmd[p] == space {
        p += 1;
    }
    &cmd[p..]
}

/// Case-insensitive comparison of two ASCII byte slices.
pub(crate) fn u16_ieq(a: &[u8], b: &[u8]) -> bool {
    // Compare ASCII/UTF-8 byte slices case-insensitively.
    // Only used for field names which are ASCII.
    if a.len() != b.len() {
        return false;
    }
    for i in 0..a.len() {
        let ca = if a[i] >= b'A' && a[i] <= b'Z' {
            a[i] + 32
        } else {
            a[i]
        };
        let cb = if b[i] >= b'A' && b[i] <= b'Z' {
            b[i] + 32
        } else {
            b[i]
        };
        if ca != cb {
            return false;
        }
    }
    true
}

/// Check if a byte slice matches any in a list of known field name patterns.
#[cfg(test)]
pub(crate) fn is_known_field(key: &[u8]) -> bool {
    u16_ieq(key, b"path")
        || u16_ieq(key, b"args")
        || u16_ieq(key, b"cwd")
        || u16_ieq(key, b"workdir")
        || u16_ieq(key, b"elevate")
        || u16_ieq(key, b"runas")
}

// ── .shim file I/O ────────────────────────────────────────────────────

/// Why the `.shim` file could not be read.
struct FileError {
    err: u32,
    /// `CreateFileW` failed (report "Cannot open"); otherwise `ReadFile` failed
    /// (report "Cannot read").
    opening: bool,
}

/// Read the whole `.shim` file into a heap buffer, growing as needed.
unsafe fn read_file(path: &WStr) -> Result<Bytes, FileError> {
    unsafe {
        let h = CreateFileW(
            path.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            core::ptr::null(),
            OPEN_EXISTING,
            0,
            NULL_HANDLE,
        );
        if h == INVALID_HANDLE || h == NULL_HANDLE {
            return Err(FileError {
                err: GetLastError(),
                opening: true,
            });
        }

        let mut cap = 4096usize;
        let mut ptr = HeapAlloc(GetProcessHeap(), 0, cap);
        if ptr.is_null() {
            CloseHandle(h);
            oom();
        }
        let mut len = 0usize;
        loop {
            if len == cap {
                let new_cap = cap.saturating_mul(2);
                let new_ptr = HeapReAlloc(GetProcessHeap(), 0, ptr, new_cap);
                if new_ptr.is_null() {
                    HeapFree(GetProcessHeap(), 0, ptr);
                    CloseHandle(h);
                    oom();
                }
                ptr = new_ptr;
                cap = new_cap;
            }
            let want = (cap - len).min(u32::MAX as usize) as u32;
            let mut read: u32 = 0;
            let ok = ReadFile(h, ptr.add(len), want, &mut read, core::ptr::null());
            if ok == 0 {
                let err = GetLastError();
                HeapFree(GetProcessHeap(), 0, ptr);
                CloseHandle(h);
                return Err(FileError {
                    err,
                    opening: false,
                });
            }
            if read == 0 {
                break;
            }
            len += read as usize;
        }
        CloseHandle(h);

        // An empty file is a successful read: it then fails as "no path",
        // not as "cannot read".
        Ok(Bytes { ptr, len })
    }
}

// ── UTF-8 parser for .shim content ──────────────────────────────────

pub(crate) fn next_line(content: &[u8], start: usize) -> Option<(&[u8], usize)> {
    if start >= content.len() {
        return None;
    }
    for i in start..content.len() {
        if content[i] == b'\n' {
            return Some((&content[start..i], i + 1));
        }
    }
    Some((&content[start..], content.len()))
}

pub(crate) fn trim_spaces(s: &[u8]) -> &[u8] {
    let mut a = 0;
    while a < s.len() && (s[a] == b' ' || s[a] == b'\t') {
        a += 1;
    }
    let mut b = s.len();
    while b > a && (s[b - 1] == b' ' || s[b - 1] == b'\t' || s[b - 1] == b'\r') {
        b -= 1;
    }
    &s[a..b]
}

fn trim_start(s: &[u8]) -> &[u8] {
    let mut a = 0;
    while a < s.len() && (s[a] == b' ' || s[a] == b'\t') {
        a += 1;
    }
    &s[a..]
}

fn trim_trailing(s: &[u8]) -> &[u8] {
    let mut b = s.len();
    while b > 0 && (s[b - 1] == b' ' || s[b - 1] == b'\t' || s[b - 1] == b'\r') {
        b -= 1;
    }
    &s[..b]
}

/// Classification of one `.shim` line, mirroring Scoop's develop shim.
pub(crate) enum Line<'a> {
    /// Blank, or a `#` / `;` / `//` comment.
    Blank,
    /// A `key = value` field with a non-empty key.
    Field(&'a [u8], &'a [u8]),
    /// No `=`, or an empty key (`= value`): fatal.
    Malformed,
}

/// Classify one line into blank/comment, field, or malformed.
///
/// The value keeps everything after the first `=` (only leading whitespace is
/// trimmed), so `path=C:\x` — no spaces around `=` — is accepted like Scoop's
/// develop shim does, and quotes stay part of the value for the caller to
/// interpret.
pub(crate) fn classify_line(line: &[u8]) -> Line<'_> {
    let trimmed = trim_spaces(line);
    if trimmed.is_empty() {
        return Line::Blank;
    }
    // Comments: # ; //
    if trimmed[0] == b'#' || trimmed[0] == b';' {
        return Line::Blank;
    }
    if trimmed.len() >= 2 && trimmed[0] == b'/' && trimmed[1] == b'/' {
        return Line::Blank;
    }

    let Some(eq_pos) = trimmed.iter().position(|&c| c == b'=') else {
        return Line::Malformed;
    };
    let key = trim_spaces(&trimmed[..eq_pos]);
    if key.is_empty() {
        return Line::Malformed;
    }
    let value = trim_start(&trimmed[eq_pos + 1..]);
    Line::Field(key, value)
}

/// Drop one pair of surrounding double quotes, like Scoop's develop shim does
/// for `path` / `cwd` / environment values (`args` keeps them: there they are
/// command-line syntax).
fn unquote(value: &[u8]) -> &[u8] {
    if value.len() >= 2 && value[0] == b'"' && value[value.len() - 1] == b'"' {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// Split an environment key into `(name, force)`.
///
/// `env:NAME` and `env?:NAME` only set the variable when it is absent;
/// `env!:NAME` always overrides; a bare `NAME` behaves like `env:NAME`.
fn split_env_key(key: &[u8]) -> (&[u8], bool) {
    if key.len() >= 5 && u16_ieq(&key[..5], b"env!:") {
        (&key[5..], true)
    } else if key.len() >= 5 && u16_ieq(&key[..5], b"env?:") {
        (&key[5..], false)
    } else if key.len() >= 4 && u16_ieq(&key[..4], b"env:") {
        (&key[4..], false)
    } else {
        (key, false)
    }
}

// ── Parsed .shim ─────────────────────────────────────────────────────

struct EnvVar {
    name: WStr,
    value: WStr,
    force: bool,
}

impl EnvVar {
    fn new() -> Self {
        EnvVar {
            name: WStr::new(),
            value: WStr::new(),
            force: false,
        }
    }
}

struct Spec {
    path: WStr,
    args: WStr,
    cwd: WStr,
    elevate: bool,
    has_path: bool,
    env: [EnvVar; EVARS_MAX],
    env_count: usize,
    env_overflow: bool,
}

impl Spec {
    fn new() -> Self {
        Spec {
            path: WStr::new(),
            args: WStr::new(),
            cwd: WStr::new(),
            elevate: false,
            has_path: false,
            env: core::array::from_fn(|_| EnvVar::new()),
            env_count: 0,
            env_overflow: false,
        }
    }
}

fn strip_bom(content: &[u8]) -> &[u8] {
    if content.len() >= 3 && content[0] == 0xEF && content[1] == 0xBB && content[2] == 0xBF {
        &content[3..]
    } else {
        content
    }
}

/// The first malformed line in a `.shim` file: fatal, like Scoop's develop shim.
#[derive(Debug)]
pub(crate) struct MalformedLine<'a> {
    pub(crate) line: &'a [u8],
}

/// Parse `.shim` content the way Scoop's develop shim does.
///
/// - `args` lines accumulate in order, separated by one space; the value is
///   command-line text (quotes are kept);
/// - `path` / `cwd` / env values drop one surrounding quote pair;
/// - `cwd`/`workdir` and `elevate`/`runas` are aliases;
/// - any other key is an environment override (with the `env:` prefixes);
/// - malformed lines are fatal; invalid UTF-8 and empty env names are reported
///   and skipped (non-fatal), matching the official shim.
fn parse_shim(content: &[u8]) -> Result<Spec, MalformedLine<'_>> {
    let mut spec = Spec::new();
    let content = strip_bom(content);
    let mut offset = 0usize;
    while let Some((line, next)) = next_line(content, offset) {
        offset = next;
        if core::str::from_utf8(line).is_err() {
            unsafe { write_stderr(b"Shim: invalid UTF-8 line in shim file\n") };
            continue;
        }
        let (key, value) = match classify_line(line) {
            Line::Blank => continue,
            Line::Malformed => {
                return Err(MalformedLine {
                    line: trim_trailing(line),
                });
            }
            Line::Field(key, value) => (key, value),
        };
        if u16_ieq(key, b"path") {
            spec.path.set_from_utf8(unquote(value));
            spec.has_path = true;
        } else if u16_ieq(key, b"args") {
            if !spec.args.is_empty() {
                spec.args.push_u16(b' ' as u16);
            }
            spec.args.push_utf8(value);
        } else if u16_ieq(key, b"cwd") || u16_ieq(key, b"workdir") {
            spec.cwd.set_from_utf8(unquote(value));
        } else if u16_ieq(key, b"elevate") || u16_ieq(key, b"runas") {
            // Only true/1/yes means elevate
            spec.elevate = value == b"1" || u16_ieq(value, b"true") || u16_ieq(value, b"yes");
        } else {
            let (name, force) = split_env_key(key);
            if name.is_empty() {
                unsafe {
                    if force {
                        write_stderr(b"Shim: empty variable name after 'env!:' in shim file\n");
                    } else {
                        write_stderr(
                            b"Shim: empty variable name after 'env:' or 'env?:' in shim file\n",
                        );
                    }
                }
                continue;
            }
            if spec.env_count < EVARS_MAX {
                let slot = &mut spec.env[spec.env_count];
                slot.name.set_from_utf8(name);
                slot.value.set_from_utf8(unquote(value));
                slot.force = force;
                spec.env_count += 1;
            } else {
                spec.env_overflow = true;
            }
        }
    }
    Ok(spec)
}

// ── Env var expansion ────────────────────────────────────────────────

/// Expand `%ENV%` using `ExpandEnvironmentStringsW`, sized to the result.
/// Unknown variables are preserved as-is (Windows behaviour).
unsafe fn expand_env(src: &WStr) -> WStr {
    unsafe {
        if src.is_empty() {
            return WStr::new();
        }
        let required = ExpandEnvironmentStringsW(src.as_ptr(), core::ptr::null_mut(), 0);
        if required == 0 {
            return src.dupe();
        }
        let mut out = WStr::with_capacity(required as usize);
        let actual = ExpandEnvironmentStringsW(src.as_ptr(), out.mut_ptr(), required);
        if actual == 0 || actual > required {
            return src.dupe();
        }
        // `actual` includes the terminating NUL.
        out.set_len(actual as usize - 1);
        out
    }
}

/// Replace all `%~dp0` with `dir` (a directory with trailing backslash).
pub(crate) fn expand_dp0(val: &mut WStr, dir: &[u16]) {
    let dp0: &[u16] = &[
        b'%' as u16,
        b'~' as u16,
        b'd' as u16,
        b'p' as u16,
        b'0' as u16,
    ];
    // Bounded: a pathological `dir` containing the token must not loop.
    for _ in 0..64 {
        let slice = val.as_slice();
        if slice.len() < 5 {
            return;
        }
        let mut found = None;
        for i in 0..=slice.len() - 5 {
            if slice[i..i + 5] == *dp0 {
                found = Some(i);
                break;
            }
        }
        let Some(pos) = found else { return };
        let mut out = WStr::with_capacity(slice.len() + dir.len());
        out.push_slice(&slice[..pos]);
        out.push_slice(dir);
        out.push_slice(&slice[pos + 5..]);
        *val = out;
    }
}

// ── Path resolution ───────────────────────────────────────────────────

/// The shim's own module path, sized by asking again when the buffer is too
/// small (no 511-unit cap on the shim location itself).
unsafe fn module_path() -> Result<WStr, u32> {
    unsafe {
        let mut cap = 512usize;
        loop {
            let mut buf = WStr::with_capacity(cap);
            let len = GetModuleFileNameW(NULL_HANDLE, buf.mut_ptr(), cap as u32);
            if len == 0 {
                return Err(GetLastError());
            }
            if (len as usize) < cap {
                buf.set_len(len as usize);
                return Ok(buf);
            }
            cap = cap.saturating_mul(2);
            // Windows caps a module path at 32767 units; stop well past it
            // rather than growing without bound on a broken API reply.
            if cap > 65_536 {
                return Err(ERROR_FILENAME_EXCED_RANGE);
            }
        }
    }
}

fn shim_dir_of(module: &WStr) -> WStr {
    let slice = module.as_slice();
    let mut last_sep = None;
    for (i, &c) in slice.iter().enumerate() {
        if c == b'\\' as u16 || c == b'/' as u16 {
            last_sep = Some(i);
        }
    }
    match last_sep {
        Some(i) => WStr::from_slice(&slice[..i]),
        None => WStr::new(),
    }
}

fn exe_stem_of(module: &WStr) -> WStr {
    let slice = module.as_slice();
    let mut file_start = 0usize;
    for (i, &c) in slice.iter().enumerate() {
        if c == b'\\' as u16 || c == b'/' as u16 {
            file_start = i + 1;
        }
    }
    let mut ext_end = slice.len();
    for i in (file_start..slice.len()).rev() {
        if slice[i] == b'.' as u16 {
            ext_end = i;
            break;
        }
    }
    if ext_end < file_start {
        return WStr::new();
    }
    WStr::from_slice(&slice[file_start..ext_end])
}

fn join_shim_path(dir: &WStr, stem: &WStr) -> WStr {
    let mut out = WStr::with_capacity(dir.as_slice().len() + stem.as_slice().len() + 6);
    out.push_slice(dir.as_slice());
    out.push_u16(b'\\' as u16);
    out.push_slice(stem.as_slice());
    out.push_slice(&[
        b'.' as u16,
        b's' as u16,
        b'h' as u16,
        b'i' as u16,
        b'm' as u16,
    ]);
    out
}

/// Get the directory portion of a resolved target path (for `%~dp0` expansion).
pub(crate) fn target_dir_of(resolved: &WStr) -> WStr {
    let slice = resolved.as_slice();
    let mut last_sep = 0usize;
    for (i, &c) in slice.iter().enumerate() {
        if c == b'\\' as u16 || c == b'/' as u16 {
            last_sep = i + 1;
        }
    }
    WStr::from_slice(&slice[..last_sep])
}

unsafe fn resolve_target(raw: &WStr, shim_dir: &WStr) -> WStr {
    unsafe {
        let raw_slice = raw.as_slice();
        let prefix: &[u16] = &[
            b'~' as u16,
            b'\\' as u16,
            b'.' as u16,
            b'.' as u16,
            b'\\' as u16,
        ];
        if raw_slice.len() >= 5 && raw_slice[..5] == *prefix {
            let mut out = WStr::with_capacity(shim_dir.as_slice().len() + 4 + raw_slice.len());
            out.push_slice(shim_dir.as_slice());
            out.push_slice(&[b'\\' as u16, b'.' as u16, b'.' as u16, b'\\' as u16]);
            out.push_slice(&raw_slice[5..]);
            return out;
        }

        // Ask for the required size, then resolve into an exact buffer.
        let needed = GetFullPathNameW(
            raw.as_ptr(),
            0,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        );
        if needed > 0 {
            let mut out = WStr::with_capacity(needed as usize);
            let mut file_part: *mut u16 = core::ptr::null_mut();
            let len = GetFullPathNameW(raw.as_ptr(), needed, out.mut_ptr(), &mut file_part);
            if len > 0 && len < needed {
                out.set_len(len as usize);
                return out;
            }
        }
        raw.dupe()
    }
}

// ── GUI detection via PE header (no shell32 dependency) ────────────

/// Check if the target executable has GUI subsystem by reading its PE header.
/// Reads the IMAGE_OPTIONAL_HEADER->Subsystem field: 2 = GUI, 3 = Console.
unsafe fn is_gui_app(path: &WStr) -> bool {
    unsafe {
        let h = CreateFileW(
            path.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            core::ptr::null(),
            OPEN_EXISTING,
            0,
            NULL_HANDLE,
        );
        if h == INVALID_HANDLE || h == NULL_HANDLE {
            return false;
        }

        let mut buf = [0u8; 512];
        let mut read: u32 = 0;
        ReadFile(h, buf.as_mut_ptr(), 512, &mut read, core::ptr::null());
        CloseHandle(h);

        if read < 64 {
            return false;
        }
        // Check MZ signature
        if buf[0] != b'M' || buf[1] != b'Z' {
            return false;
        }
        // PE offset at 0x3C; guard against an offset that would overrun the
        // bytes actually read (no subtraction that could underflow)
        let pe_off = *(buf.as_ptr().add(0x3C) as *const u32) as usize;
        if pe_off as u32 + 0x5E > read {
            return false;
        }
        // Check PE signature
        if buf[pe_off] != b'P' || buf[pe_off + 1] != b'E' {
            return false;
        }
        // Subsystem is at PE offset + 0x5C
        // Structure: PE sig(4) + COFF hdr(20) + OptionalHdr(0x44 to subsystem field)
        // = 4 + 20 + 0x44 = 0x5C from PE start
        let subsystem = core::ptr::read_unaligned(buf.as_ptr().add(pe_off + 0x5C) as *const u16);
        subsystem == 2 // IMAGE_SUBSYSTEM_WINDOWS_GUI
    }
}

// ── Job object ────────────────────────────────────────────────────────

unsafe fn create_job() -> isize {
    unsafe {
        let job = CreateJobObjectW(core::ptr::null(), core::ptr::null());
        if job == NULL_HANDLE || job == INVALID_HANDLE {
            return NULL_HANDLE;
        }
        // JOBOBJECT_EXTENDED_LIMIT_INFORMATION on x64 = 0x60 bytes
        // BasicLimitInformation.LimitFlags offset: 0x10 (x64) / 0x0C (x86)
        #[cfg(target_pointer_width = "64")]
        const LF_OFF: usize = 0x10;
        #[cfg(target_pointer_width = "32")]
        const LF_OFF: usize = 0x0C;
        let mut info = [0u8; 0x60];
        *(info.as_mut_ptr().add(LF_OFF) as *mut u32) = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let r = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            info.as_ptr(),
            info.len() as u32,
        );
        if r == 0 { NULL_HANDLE } else { job }
    }
}

// ── Command line building ─────────────────────────────────────────────

/// Trim a UTF-16 slice at its first NUL, if any.
fn trim_nul(s: &[u16]) -> &[u16] {
    match s.iter().position(|&c| c == 0) {
        Some(n) => &s[..n],
        None => s,
    }
}

/// Append one unit, leaving room for the terminating NUL.
fn push_u16(buf: &mut [u16], pos: &mut usize, c: u16) {
    if *pos < buf.len() - 1 {
        buf[*pos] = c;
        *pos += 1;
    }
}

/// Length of the quoted `path` part, in UTF-16 units.
fn quoted_path_len(path: &[u16]) -> usize {
    let mut n = path.len();
    // Embedded quotes are escaped with a backslash.
    n += path.iter().filter(|&&c| c == b'"' as u16).count();
    if path.contains(&(b' ' as u16)) {
        n += 2; // surrounding quotes
    }
    n
}

/// Length of `{quoted_path} {shim_args} {user_tail}`, in UTF-16 units and
/// excluding the terminating NUL.
fn cmdline_len(path: &[u16], shim_args: &[u16], user_tail: &[u16]) -> usize {
    let mut n = quoted_path_len(path);
    if !shim_args.is_empty() {
        n += 1 + shim_args.len();
    }
    if !user_tail.is_empty() {
        n += 1 + user_tail.len();
    }
    n
}

/// Write `{quoted_path} {shim_args} {user_tail}` into `buf`, terminating it
/// with a NUL. Returns the number of units written (excluding the NUL); compare
/// against [`cmdline_len`] to detect a buffer that was too small.
fn write_cmdline(buf: &mut [u16], path: &[u16], shim_args: &[u16], user_tail: &[u16]) -> usize {
    let mut pos = 0usize;
    let needs_q = path.contains(&(b' ' as u16));
    if needs_q {
        push_u16(buf, &mut pos, b'"' as u16);
    }
    for &c in path {
        if c == b'"' as u16 {
            push_u16(buf, &mut pos, b'\\' as u16);
        }
        push_u16(buf, &mut pos, c);
    }
    if needs_q {
        push_u16(buf, &mut pos, b'"' as u16);
    }
    if !shim_args.is_empty() {
        push_u16(buf, &mut pos, b' ' as u16);
        for &c in shim_args {
            push_u16(buf, &mut pos, c);
        }
    }
    if !user_tail.is_empty() {
        push_u16(buf, &mut pos, b' ' as u16);
        for &c in user_tail {
            push_u16(buf, &mut pos, c);
        }
    }
    pos
}

/// A writable, NUL-terminated command line for `CreateProcessW` /
/// `ShellExecuteExW`.
///
/// Windows requires a mutable buffer (the APIs may rewrite it in place), so the
/// line is assembled into memory the shim owns. Its size is driven by the
/// arguments — a fixed cap would silently cut a long argument in half — using
/// an inline buffer for common short lines and a heap buffer sized to the data
/// beyond that. `CMDLINE_MAX_U16` is the real Windows limit; a longer line is
/// truncated with a stderr warning instead of being dropped silently.
struct CmdLine {
    stack: [u16; CMDLINE_STACK_U16],
    heap: *mut u16,
    len: usize,
}

impl CmdLine {
    /// Build `{quoted_path} {shim_args} {user_tail}`.
    ///
    /// `user_tail` is argv[1..] borrowed from the process command line (see
    /// [`skip_argv0`]) and is forwarded verbatim.
    ///
    /// # Safety
    ///
    /// Allocates from the process heap; the allocation is owned by the returned
    /// value and released when it is dropped.
    unsafe fn build(path: &WStr, shim_args: &WStr, user_tail: &[u16]) -> Self {
        let path = trim_nul(path.as_slice());
        let shim_args = trim_nul(shim_args.as_slice());
        let user_tail = trim_nul(user_tail);
        let required = cmdline_len(path, shim_args, user_tail);

        let mut line = CmdLine {
            stack: [0; CMDLINE_STACK_U16],
            heap: core::ptr::null_mut(),
            len: 0,
        };
        let mut warning: &[u8] = b"";

        // Capacity for the content, excluding the terminating NUL.
        let cap;
        if required < CMDLINE_STACK_U16 {
            cap = CMDLINE_STACK_U16 - 1;
        } else {
            let units = required.min(CMDLINE_MAX_U16 - 1) + 1;
            // SAFETY: plain process-heap allocation of `units` UTF-16 units.
            let heap =
                unsafe { HeapAlloc(GetProcessHeap(), 0, units * core::mem::size_of::<u16>()) }
                    as *mut u16;
            if heap.is_null() {
                cap = CMDLINE_STACK_U16 - 1;
                warning = b"shim: out of memory; command line truncated\n";
            } else {
                line.heap = heap;
                cap = units - 1;
            }
        }

        let buf: &mut [u16] = if line.heap.is_null() {
            &mut line.stack[..]
        } else {
            // SAFETY: `line.heap` was just allocated with `cap + 1` units.
            unsafe { core::slice::from_raw_parts_mut(line.heap, cap + 1) }
        };
        let written = write_cmdline(buf, path, shim_args, user_tail);
        let mut len = written;
        if written < required {
            // Truncated at the Windows limit. Never split a surrogate pair —
            // a lone high surrogate would be an invalid argument unit.
            if len > 0 && (0xD800..=0xDBFF).contains(&buf[len - 1]) {
                len -= 1;
            }
            if warning.is_empty() {
                warning = b"shim: command line exceeds 32766 UTF-16 units; arguments truncated\n";
            }
        }
        buf[len] = 0;
        line.len = len;
        if !warning.is_empty() {
            // SAFETY: `warning` is a static byte string.
            unsafe { write_stderr(warning) };
        }
        line
    }

    fn ptr(&self) -> *const u16 {
        if self.heap.is_null() {
            self.stack.as_ptr()
        } else {
            self.heap
        }
    }

    /// The assembled command line, without the terminating NUL, for diagnostics.
    fn as_slice(&self) -> &[u16] {
        // SAFETY: `ptr()` points at `len` initialized UTF-16 units.
        unsafe { core::slice::from_raw_parts(self.ptr(), self.len) }
    }

    fn mut_ptr(&mut self) -> *mut u16 {
        if self.heap.is_null() {
            self.stack.as_mut_ptr()
        } else {
            self.heap
        }
    }
}

impl Drop for CmdLine {
    fn drop(&mut self) {
        if !self.heap.is_null() {
            // SAFETY: allocated by `CmdLine::build` from the process heap and
            // freed exactly once, here.
            unsafe {
                HeapFree(GetProcessHeap(), 0, self.heap as *mut u8);
            }
        }
    }
}

// ── Process creation ──────────────────────────────────────────────────

/// Outcome of the first launch attempt.
enum Spawned {
    /// The child is running (and resumed).
    Process(isize),
    /// The target requires elevation; retry through `ShellExecuteExW`.
    Elevate,
    /// Creation or resume failed; the diagnostic was already written.
    Failed,
}

unsafe fn spawn(
    path: &WStr,
    args: &WStr,
    user_tail: &[u16],
    cwd: &WStr,
    elevate_req: bool,
) -> Spawned {
    unsafe {
        if elevate_req {
            return Spawned::Elevate;
        }

        let mut cmdline = CmdLine::build(path, args, user_tail);

        let mut si: [u8; 104] = [0u8; 104];
        *(si.as_mut_ptr() as *mut u32) = 104;
        let mut pi: [u8; 24] = [0u8; 24];

        let cwd_ptr = if cwd.is_empty() {
            core::ptr::null()
        } else {
            cwd.as_ptr()
        };

        let r = CreateProcessW(
            core::ptr::null(),
            cmdline.mut_ptr(),
            core::ptr::null(),
            core::ptr::null(),
            1,
            CREATE_SUSPENDED,
            core::ptr::null(),
            cwd_ptr,
            si.as_mut_ptr(),
            pi.as_mut_ptr(),
        );

        if r != 0 {
            let proc_h = *(pi.as_ptr() as *const isize);
            let thread_h = *(pi.as_ptr() as *const isize).add(1);
            // A failed resume leaves the child suspended while the shim waits
            // on it forever, so report it and terminate the child.
            if ResumeThread(thread_h) == u32::MAX {
                let err = GetLastError();
                report_sys(b"Shim: Could not resume suspended process", err);
                TerminateProcess(proc_h, 1);
                CloseHandle(thread_h);
                CloseHandle(proc_h);
                return Spawned::Failed;
            }
            CloseHandle(thread_h);
            return Spawned::Process(proc_h);
        }

        let err = GetLastError();
        if err == ERROR_ELEVATION_REQUIRED {
            return Spawned::Elevate;
        }

        report_create_failure(&cmdline, err);
        Spawned::Failed
    }
}

/// Launch with elevation via ShellExecuteExW and wait for exit.
/// Returns the child's exit code.
unsafe fn do_elevate(path: &WStr, args: &WStr, user_tail: &[u16], cwd: &WStr) -> u32 {
    unsafe {
        let verb: &[u16] = &[
            b'r' as u16,
            b'u' as u16,
            b'n' as u16,
            b'a' as u16,
            b's' as u16,
            0,
        ];
        let verb_buf = WStr::from_slice(verb);
        // `lpParameters` is read by ShellExecuteExW during the call; the buffer
        // stays alive until this function returns.
        let cmdline = CmdLine::build(path, args, user_tail);
        let cwd_ptr = if cwd.is_empty() {
            core::ptr::null()
        } else {
            cwd.as_ptr()
        };

        // SHELLEXECUTEINFOW (104 bytes on x64)
        #[repr(C)]
        #[allow(non_snake_case)]
        #[allow(clippy::upper_case_acronyms)]
        struct SEI {
            cbSize: u32,
            fMask: u32,
            hwnd: isize,
            lpVerb: *const u16,
            lpFile: *const u16,
            lpParameters: *const u16,
            lpDirectory: *const u16,
            nShow: i32,
            hInstApp: isize,
            lpIDList: isize,
            lpClass: *const u16,
            hkeyClass: isize,
            dwHotKey: u32,
            hMonitor: isize,
            hProcess: isize,
        }

        let mut sei = SEI {
            cbSize: core::mem::size_of::<SEI>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: 0,
            lpVerb: verb_buf.as_ptr(),
            lpFile: path.as_ptr(),
            lpParameters: cmdline.ptr(),
            lpDirectory: cwd_ptr,
            nShow: 1,
            hInstApp: 0,
            lpIDList: 0,
            lpClass: core::ptr::null(),
            hkeyClass: 0,
            dwHotKey: 0,
            hMonitor: 0,
            hProcess: 0,
        };

        if ShellExecuteExW(&mut sei as *mut _ as *mut u8) == 0 {
            // On failure `hInstApp` holds an SE_ERR_* value (<= 32); otherwise
            // use GetLastError, and 0 means the call could not say why.
            let mut err = sei.hInstApp as u32;
            if err > 32 {
                err = GetLastError();
            }
            if err == 0 {
                err = ERROR_INVALID_FUNCTION;
            }
            report_sys(b"Shim: Unable to create elevated process", err);
            return 1;
        }

        let proc_h = sei.hProcess;
        if proc_h == NULL_HANDLE || proc_h == INVALID_HANDLE {
            report_sys(
                b"Shim: Unable to create elevated process",
                ERROR_INVALID_HANDLE,
            );
            return 1;
        }

        WaitForSingleObject(proc_h, INFINITE);
        let mut exit_code: u32 = 1;
        GetExitCodeProcess(proc_h, &mut exit_code);
        CloseHandle(proc_h);
        exit_code
    }
}

// ── Entry ─────────────────────────────────────────────────────────────

/// Ignore Ctrl+C/Ctrl+Break so the child process receives the signal.
/// A real handler (not NULL) is required — NULL tells Windows to REMOVE
/// all handlers, which can cause process termination on Ctrl+C.
unsafe extern "system" fn ignore_ctrl_c(_: u32) -> i32 {
    1
}

/// Run the shim: parse `.shim`, launch the target, forward its exit code.
///
/// # Safety
///
/// Relies on the Windows process environment; called once from the entry
/// points in the bin targets.
pub unsafe fn entry() -> i32 {
    unsafe {
        // Swallow Ctrl+C — the child inherits the console and handles it
        SetConsoleCtrlHandler(ignore_ctrl_c as *const () as isize, 1);

        // ── Locate, read and parse the .shim file ──────────────────────
        let module = match module_path() {
            Ok(module) => module,
            Err(err) => {
                report_sys(
                    b"Shim: The filename of the program could not be determined",
                    err,
                );
                return 1;
            }
        };
        let shim_dir = shim_dir_of(&module);
        let exe_stem = exe_stem_of(&module);
        let shim_path = join_shim_path(&shim_dir, &exe_stem);

        let content = match read_file(&shim_path) {
            Ok(content) => content,
            Err(err) => {
                let action: &[u8] = if err.opening {
                    b"Cannot open shim file for read"
                } else {
                    b"Cannot read shim file"
                };
                report_file_error(action, &shim_path, err.err);
                return 1;
            }
        };
        let spec = match parse_shim(content.as_slice()) {
            Ok(spec) => spec,
            Err(bad) => {
                report_malformed(bad.line, &shim_path);
                return 1;
            }
        };
        drop(content);

        if spec.env_overflow {
            write_stderr(b"shim: too many environment overrides; only the first 64 are applied\n");
        }
        // An empty `path` is equivalent to a missing one (official semantics).
        if !spec.has_path || spec.path.is_empty() {
            report_missing_path(&shim_path);
            return 1;
        }

        // `path` expands `%ENV%` and `%~dp0` (the shim's own directory), then
        // is resolved to an absolute path.
        let mut path_exp = expand_env(&spec.path);
        expand_dp0(&mut path_exp, shim_dir.as_slice());
        let first = path_exp.as_slice().first().copied();
        if first == Some(b'\\' as u16) || first == Some(b'/' as u16) {
            report_separator_path(&shim_path);
            return 1;
        }
        let resolved = resolve_target(&path_exp, &shim_dir);
        let target_dir = target_dir_of(&resolved);

        // `args` is command-line text: `%~dp0` expands, `%ENV%` does not
        // (Scoop's develop shim keeps it raw so the target's own variable
        // references survive).
        let mut args_exp = spec.args.dupe();
        expand_dp0(&mut args_exp, target_dir.as_slice());

        // `cwd` expands both.
        let mut cwd_exp = WStr::new();
        if !spec.cwd.is_empty() {
            cwd_exp = expand_env(&spec.cwd);
            expand_dp0(&mut cwd_exp, target_dir.as_slice());
        }

        // ── Set environment variable overrides ──────────────────────
        for i in 0..spec.env_count {
            let var = &spec.env[i];
            let mut value = expand_env(&var.value);
            expand_dp0(&mut value, target_dir.as_slice());
            // `env:` / `env?:` / bare keys are defaults: only set the variable
            // when the parent environment does not already define it.
            let present = GetEnvironmentVariableW(var.name.as_ptr(), core::ptr::null_mut(), 0) != 0;
            if var.force || !present {
                SetEnvironmentVariableW(var.name.as_ptr(), value.as_ptr());
            }
        }

        // ── Get user command-line arguments ──────────────────────────
        // Skip argv[0] (the shim's own path) and forward everything else as-is.
        // The tail borrows the process command line, so its length is whatever
        // the user typed — no copy, no fixed cap.
        //
        // SAFETY: `GetCommandLineW` returns a NUL-terminated string that stays
        // valid for the lifetime of the process; the scan is bounded by the
        // Windows command-line limit.
        let cmd_ptr = GetCommandLineW();
        let cmd_len = u16_strlen(cmd_ptr, CMDLINE_MAX_U16);
        let process_cmdline = core::slice::from_raw_parts(cmd_ptr, cmd_len);
        let user_tail = skip_argv0(process_cmdline);
        let has_user_args = !user_tail.is_empty();

        // ── GUI detection + console handling ──────────────────────────
        if is_gui_app(&resolved) {
            // GUI app: hide console unless there are args (user wants terminal output)
            if has_user_args || !args_exp.is_empty() {
                AttachConsole(ATTACH_PARENT_PROCESS);
            } else {
                FreeConsole();
            }
        } else {
            // Console app: attach to parent console so child inherits it.
            // Without this, since the GUI shim is a GUI binary, Windows
            // allocates a new console for the child (costly ~400ms).
            AttachConsole(ATTACH_PARENT_PROCESS);
        }

        // ── Job object ─────────────────────────────────────────────
        let job = create_job();

        // ── Launch ─────────────────────────────────────────────────
        let proc_h = match spawn(&resolved, &args_exp, user_tail, &cwd_exp, spec.elevate) {
            Spawned::Process(proc_h) => proc_h,
            Spawned::Elevate => {
                return do_elevate(&resolved, &args_exp, user_tail, &cwd_exp) as i32;
            }
            Spawned::Failed => return 1,
        };

        if job != NULL_HANDLE {
            AssignProcessToJobObject(job, proc_h);
        }

        WaitForSingleObject(proc_h, INFINITE);
        let mut exit_code: u32 = 1;
        GetExitCodeProcess(proc_h, &mut exit_code);
        CloseHandle(proc_h);
        if job != NULL_HANDLE {
            CloseHandle(job);
        }
        exit_code as i32
    }
}

/// Terminate the shim process with the given exit code.
#[cfg(not(test))]
pub fn exit_process(code: i32) -> ! {
    unsafe {
        unsafe extern "system" {
            fn ExitProcess(uExitCode: u32);
        }
        ExitProcess(code as u32);
        // If ExitProcess somehow returns, spin to avoid undefined behaviour.
        loop {
            core::hint::spin_loop();
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    // `use std::*` alone does not bring prelude items (String, Vec) into a
    // `#![no_std]` crate's test module — the crate's prelude is core's.
    use std::prelude::v1::*;

    #[test]
    fn test_ieq_equal() {
        assert!(u16_ieq(b"hello", b"hello"));
    }
    #[test]
    fn test_ieq_case() {
        assert!(u16_ieq(b"PATH", b"path"));
    }
    #[test]
    fn test_ieq_mixed_case() {
        assert!(u16_ieq(b"RunAs", b"runas"));
    }
    #[test]
    fn test_ieq_diff_len() {
        assert!(!u16_ieq(b"path", b"paths"));
    }
    #[test]
    fn test_ieq_different() {
        assert!(!u16_ieq(b"path", b"args"));
    }

    #[test]
    fn test_known_path() {
        assert!(is_known_field(b"path"));
    }
    #[test]
    fn test_known_args() {
        assert!(is_known_field(b"args"));
    }
    #[test]
    fn test_known_cwd() {
        assert!(is_known_field(b"cwd"));
    }
    #[test]
    fn test_known_workdir() {
        assert!(is_known_field(b"workdir"));
    }
    #[test]
    fn test_known_elevate() {
        assert!(is_known_field(b"elevate"));
    }
    #[test]
    fn test_known_runas() {
        assert!(is_known_field(b"runas"));
    }
    #[test]
    fn test_known_case() {
        assert!(is_known_field(b"PATH"));
    }
    #[test]
    fn test_known_unknown() {
        assert!(!is_known_field(b"custom"));
    }

    #[test]
    fn test_trim_none() {
        assert_eq!(trim_spaces(b"hello"), b"hello");
    }
    #[test]
    fn test_trim_leading() {
        assert_eq!(trim_spaces(b"  hello"), b"hello");
    }
    #[test]
    fn test_trim_trailing() {
        assert_eq!(trim_spaces(b"hello  "), b"hello");
    }
    #[test]
    fn test_trim_tab() {
        assert_eq!(trim_spaces(b"\thello\t"), b"hello");
    }
    #[test]
    fn test_trim_cr() {
        assert_eq!(trim_spaces(b"hello\r"), b"hello");
    }
    #[test]
    fn test_trim_empty() {
        assert_eq!(trim_spaces(b""), b"");
    }
    #[test]
    fn test_trim_spaces_only() {
        assert_eq!(trim_spaces(b"   "), b"");
    }

    #[test]
    fn test_next_line_simple() {
        let content = b"line1\nline2\n";
        let (l, n) = next_line(content, 0).unwrap();
        assert_eq!(l, b"line1");
        assert_eq!(n, 6);
        let (l, n) = next_line(content, n).unwrap();
        assert_eq!(l, b"line2");
        assert_eq!(n, 12);
        assert!(next_line(content, n).is_none());
    }
    #[test]
    fn test_next_line_no_trailing_nl() {
        let content = b"line1\nline2";
        let (l, _) = next_line(content, 0).unwrap();
        assert_eq!(l, b"line1");
        let (l, _) = next_line(content, 6).unwrap();
        assert_eq!(l, b"line2");
    }
    #[test]
    fn test_next_line_empty() {
        assert!(next_line(b"", 0).is_none());
    }

    fn field(line: &[u8]) -> Option<(&[u8], &[u8])> {
        match classify_line(line) {
            Line::Field(key, value) => Some((key, value)),
            _ => None,
        }
    }

    #[test]
    fn test_split_path() {
        let (k, v) = field(b"path = C:\\test.exe").unwrap();
        assert_eq!(k, b"path");
        assert_eq!(v, b"C:\\test.exe");
    }
    #[test]
    fn test_split_no_spaces() {
        // Scoop's develop shim accepts `path=...` without the spaces too.
        let (k, v) = field(b"path=C:\\test.exe").unwrap();
        assert_eq!(k, b"path");
        assert_eq!(v, b"C:\\test.exe");
    }
    #[test]
    fn test_split_quoted_value_is_kept() {
        // `args` needs the quotes (command-line syntax); unquoting is the
        // caller's job for the fields that take a plain value.
        let (k, v) = field(b"path = \"C:\\Program Files\\app.exe\"").unwrap();
        assert_eq!(k, b"path");
        assert_eq!(v, b"\"C:\\Program Files\\app.exe\"");
    }
    #[test]
    fn test_unquote() {
        assert_eq!(unquote(b"\"a b\""), b"a b");
        assert_eq!(unquote(b"\"unterminated"), b"\"unterminated");
        assert_eq!(unquote(b"plain"), b"plain");
        assert_eq!(unquote(b"\"\""), b"");
    }
    #[test]
    fn test_split_args_value_keeps_quotes() {
        let (k, v) = field(b"args = \"--flag value\"").unwrap();
        assert_eq!(k, b"args");
        assert_eq!(v, b"\"--flag value\"");
    }
    #[test]
    fn test_split_comment_hash() {
        assert!(matches!(classify_line(b"# this is a comment"), Line::Blank));
    }
    #[test]
    fn test_split_comment_semicolon() {
        assert!(matches!(classify_line(b"; comment"), Line::Blank));
    }
    #[test]
    fn test_split_comment_slash() {
        assert!(matches!(classify_line(b"// comment"), Line::Blank));
    }
    #[test]
    fn test_split_empty() {
        assert!(matches!(classify_line(b"  "), Line::Blank));
    }
    #[test]
    fn test_split_no_equals() {
        assert!(matches!(classify_line(b"invalid"), Line::Malformed));
    }
    #[test]
    fn test_split_empty_key() {
        assert!(matches!(classify_line(b" = value"), Line::Malformed));
    }
    #[test]
    fn test_split_extra_spaces() {
        let (k, v) = field(b"  path  =  \"value\"  ").unwrap();
        assert_eq!(k, b"path");
        assert_eq!(v, b"\"value\"");
    }

    #[test]
    fn test_env_key_prefixes() {
        assert_eq!(split_env_key(b"env:NAME"), (&b"NAME"[..], false));
        assert_eq!(split_env_key(b"ENV?:NAME"), (&b"NAME"[..], false));
        assert_eq!(split_env_key(b"env!:NAME"), (&b"NAME"[..], true));
        assert_eq!(split_env_key(b"ENV!:NAME"), (&b"NAME"[..], true));
        assert_eq!(split_env_key(b"NAME"), (&b"NAME"[..], false));
        assert_eq!(split_env_key(b"env"), (&b"env"[..], false));
    }

    #[test]
    fn test_parse_path_and_args() {
        let spec = parse_shim(b"path = C:\\x.exe\r\nargs = --verbose --all\r\n").unwrap();
        assert!(spec.has_path);
        assert_eq!(u16_to_string(&spec.path), "C:\\x.exe");
        assert_eq!(u16_to_string(&spec.args), "--verbose --all");
    }

    #[test]
    fn test_parse_path_without_spaces() {
        let spec = parse_shim(b"path=C:\\x.exe\n").unwrap();
        assert!(spec.has_path);
        assert_eq!(u16_to_string(&spec.path), "C:\\x.exe");
    }

    #[test]
    fn test_parse_args_lines_accumulate() {
        let spec = parse_shim(b"path = C:\\x.exe\nargs = one\nargs = two\n").unwrap();
        assert_eq!(u16_to_string(&spec.args), "one two");
    }

    #[test]
    fn test_parse_args_quotes_are_syntax() {
        let spec = parse_shim(b"path = C:\\x.exe\nargs = \"a b\" c\n").unwrap();
        assert_eq!(u16_to_string(&spec.args), "\"a b\" c");
    }

    #[test]
    fn test_parse_args_empty_quoted() {
        let spec = parse_shim(b"path = C:\\x.exe\nargs = \"\"\n").unwrap();
        assert_eq!(u16_to_string(&spec.args), "\"\"");
    }

    #[test]
    fn test_parse_backslash_continues_args_verbatim() {
        let spec = parse_shim(b"path = C:\\x.exe\nargs = a b\nargs = c d\n").unwrap();
        assert_eq!(u16_to_string(&spec.args), "a b c d");
    }

    #[test]
    fn test_parse_cwd_and_elevate() {
        let spec = parse_shim(b"path = C:\\x.exe\ncwd = \"C:\\Windows\"\nelevate = yes\n").unwrap();
        assert_eq!(u16_to_string(&spec.cwd), "C:\\Windows");
        assert!(spec.elevate);
    }

    #[test]
    fn test_parse_env_prefixes_and_forcing() {
        let spec =
            parse_shim(b"path = C:\\x.exe\nA = one\nenv:B = two\nenv?:C = three\nenv!:D = four\n")
                .unwrap();
        assert_eq!(spec.env_count, 4);
        assert!(!spec.env[0].force);
        assert!(!spec.env[1].force);
        assert!(!spec.env[2].force);
        assert!(spec.env[3].force);
        assert_eq!(u16_to_string(&spec.env[0].name), "A");
        assert_eq!(u16_to_string(&spec.env[1].name), "B");
        assert_eq!(u16_to_string(&spec.env[2].name), "C");
        assert_eq!(u16_to_string(&spec.env[3].name), "D");
        assert_eq!(u16_to_string(&spec.env[3].value), "four");
    }

    #[test]
    fn test_parse_env_value_unquoted() {
        let spec = parse_shim(b"path = C:\\x.exe\nenv:A = \"a b\"\n").unwrap();
        assert_eq!(u16_to_string(&spec.env[0].value), "a b");
    }

    #[test]
    fn test_parse_utf8_bom_and_crlf() {
        let spec = parse_shim(b"\xEF\xBB\xBFpath = C:\\x.exe\r\nargs = q\r\n").unwrap();
        assert!(spec.has_path);
        assert_eq!(u16_to_string(&spec.path), "C:\\x.exe");
    }

    #[test]
    fn test_parse_comments_and_blank_lines() {
        let spec =
            parse_shim(b"# comment\n\n; other\n// third\npath = C:\\x.exe\n  \t \nargs = a\n")
                .unwrap();
        assert_eq!(u16_to_string(&spec.args), "a");
    }

    #[test]
    fn test_parse_no_path() {
        let spec = parse_shim(b"args = a\n").unwrap();
        assert!(!spec.has_path);
    }

    #[test]
    fn test_parse_malformed_line_is_fatal() {
        let bad = parse_shim(b"path = C:\\x.exe\nthis line is broken\nargs = never\n")
            .err()
            .expect("a malformed line must be reported");
        assert_eq!(bad.line, b"this line is broken");
    }

    #[test]
    fn test_parse_empty_key_is_malformed() {
        let bad = parse_shim(b"path = C:\\x.exe\n= value\n")
            .err()
            .expect("an empty key must be reported");
        assert_eq!(bad.line, b"= value");
    }

    #[test]
    fn test_parse_invalid_utf8_line_is_skipped() {
        let spec = parse_shim(b"path = C:\\x.exe\n\xFF\nargs = a\n").unwrap();
        assert_eq!(u16_to_string(&spec.args), "a");
    }

    #[test]
    fn test_parse_empty_env_name_is_skipped() {
        let spec = parse_shim(b"path = C:\\x.exe\nenv: = x\nenv!: = y\n").unwrap();
        assert_eq!(spec.env_count, 0);
    }

    #[test]
    fn test_parse_env_overflow_is_reported() {
        let mut body = String::from("path = C:\\x.exe\n");
        for i in 0..=EVARS_MAX {
            body.push_str(&format!("V{}=x\n", i));
        }
        let spec = parse_shim(body.as_bytes()).unwrap();
        assert_eq!(spec.env_count, EVARS_MAX);
        assert!(spec.env_overflow);
    }

    #[test]
    fn test_target_dir_simple() {
        let p = wstr("C:\\apps\\7zip\\current\\7z.exe");
        let d = target_dir_of(&p);
        assert_eq!(u16_to_string(&d), "C:\\apps\\7zip\\current\\");
    }
    #[test]
    fn test_target_dir_root() {
        let p = wstr("C:\\test.exe");
        let d = target_dir_of(&p);
        assert_eq!(u16_to_string(&d), "C:\\");
    }

    #[test]
    fn test_expand_dp0_in_args() {
        let mut val = wstr(r#""%~dp0sub\file""#);
        expand_dp0(&mut val, &utf16(r"C:\apps\7zip\current\"));
        assert_eq!(u16_to_string(&val), r#""C:\apps\7zip\current\sub\file""#);
    }
    #[test]
    fn test_expand_dp0_no_match() {
        let mut val = wstr("--flag value");
        expand_dp0(&mut val, &utf16(r"C:\dir\"));
        assert_eq!(u16_to_string(&val), "--flag value");
    }
    #[test]
    fn test_expand_dp0_multiple_occurrences() {
        let mut val = wstr("%~dp0a;%~dp0b");
        expand_dp0(&mut val, &utf16(r"C:\d\"));
        assert_eq!(u16_to_string(&val), r"C:\d\a;C:\d\b");
    }

    #[test]
    fn test_wstr_grows_and_keeps_surrogates() {
        let mut s = WStr::new();
        for _ in 0..10_000 {
            s.push_u16(b'a' as u16);
        }
        s.push_u16(0xD83D);
        s.push_u16(0xDE00);
        assert_eq!(s.as_slice().len(), 10_002);
        assert_eq!(s.as_slice()[10_000], 0xD83D);
        assert_eq!(s.as_slice()[10_001], 0xDE00);
    }

    #[test]
    fn test_skip_argv0_unquoted() {
        let cmd = utf16(r"C:\Scoop\shims\gh.exe api -f query=x");
        assert_eq!(u16_slice_to_string(skip_argv0(&cmd)), "api -f query=x");
    }
    #[test]
    fn test_skip_argv0_quoted() {
        let cmd = utf16(r#""C:\Program Files\app.exe" --flag"#);
        assert_eq!(u16_slice_to_string(skip_argv0(&cmd)), "--flag");
    }
    #[test]
    fn test_skip_argv0_no_args() {
        assert!(skip_argv0(&utf16(r"C:\Scoop\shims\gh.exe")).is_empty());
    }
    #[test]
    fn test_skip_argv0_keeps_long_tail() {
        // The old fixed 512-unit buffer cut this at 511.
        let mut cmd = utf16("shim.exe ");
        cmd.extend(repeat_u16(b'x', 4000));
        assert_eq!(skip_argv0(&cmd).len(), 4000);
    }

    #[test]
    fn test_cmdline_short_fits_stack() {
        let path = wstr(r"C:\apps\7z.exe");
        let args = wstr("--yes");
        let tail = utf16("--output file.txt");
        let line = unsafe { CmdLine::build(&path, &args, &tail) };
        assert!(line.heap.is_null());
        assert_eq!(
            cmdline_string(&line),
            r"C:\apps\7z.exe --yes --output file.txt"
        );
    }
    #[test]
    fn test_cmdline_quotes_path_with_space() {
        let path = wstr(r"C:\Program Files\app.exe");
        let args = WStr::new();
        let tail = utf16("--flag");
        let line = unsafe { CmdLine::build(&path, &args, &tail) };
        assert_eq!(
            cmdline_string(&line),
            r#""C:\Program Files\app.exe" --flag"#
        );
    }
    #[test]
    fn test_cmdline_long_tail_uses_heap_and_keeps_everything() {
        let path = wstr(r"C:\Scoop\shims\gh.exe");
        let args = WStr::new();
        let mut tail = utf16("api graphql -f query=");
        tail.extend(repeat_u16(b'a', 5000));
        let line = unsafe { CmdLine::build(&path, &args, &tail) };
        assert!(!line.heap.is_null(), "long line should come from the heap");
        let mut expected = String::from(r"C:\Scoop\shims\gh.exe ");
        expected.push_str(&u16_slice_to_string(&tail));
        assert_eq!(line.len, expected.encode_utf16().count());
        assert_eq!(cmdline_string(&line), expected);
    }
    #[test]
    fn test_cmdline_boundary_lengths_are_not_cut() {
        // The two former cliffs: 511 (argument copy) and 2044 (output buffer).
        for n in [511usize, 512, 2043, 2044, 2045, 4096] {
            let path = wstr(r"C:\x.exe");
            let args = WStr::new();
            let tail = repeat_u16(b'a', n);
            let line = unsafe { CmdLine::build(&path, &args, &tail) };
            assert_eq!(line.len, 8 + 1 + n, "tail of {n} units was cut");
            assert!(cmdline_string(&line).ends_with(&u16_slice_to_string(&tail)));
        }
    }
    #[test]
    fn test_cmdline_keeps_long_shim_args() {
        // `.shim` args used to be cut at 511 UTF-16 units.
        let path = wstr(r"C:\x.exe");
        let args = wstr(&"A".repeat(4000));
        let line = unsafe { CmdLine::build(&path, &args, &[]) };
        assert!(cmdline_string(&line).ends_with(&"A".repeat(4000)));
    }
    #[test]
    fn test_cmdline_truncates_at_windows_limit() {
        let path = wstr(r"C:\x.exe");
        let args = WStr::new();
        let tail = repeat_u16(b'a', 40000);
        let line = unsafe { CmdLine::build(&path, &args, &tail) };
        assert_eq!(line.len, CMDLINE_MAX_U16 - 1);
        assert!(cmdline_string(&line).ends_with('a'));
    }
    #[test]
    fn test_cmdline_truncation_keeps_surrogate_pair_whole() {
        let path = wstr(r"C:\x.exe");
        let args = WStr::new();
        // path (8) + one space = 9 units, so the 32757th tail unit lands on
        // the last free slot; make it the high half of a surrogate pair.
        let mut tail = repeat_u16(b'a', 32756);
        tail.push(0xD83D);
        tail.push(0xDE00);
        tail.extend(repeat_u16(b'b', 10));
        let line = unsafe { CmdLine::build(&path, &args, &tail) };
        assert_eq!(line.len, CMDLINE_MAX_U16 - 2);
        assert_eq!(cmdline_string(&line).chars().next_back(), Some('a'));
    }

    fn wstr(s: &str) -> WStr {
        WStr::from_slice(&utf16(s))
    }
    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }
    fn u16_slice_to_string(s: &[u16]) -> String {
        String::from_utf16_lossy(s)
    }
    /// The command line a `CmdLine` built, as a `String` (test inputs are
    /// all ASCII or well-formed UTF-16).
    fn cmdline_string(line: &CmdLine) -> String {
        unsafe { u16_slice_to_string(core::slice::from_raw_parts(line.ptr(), line.len)) }
    }
    fn repeat_u16(c: u8, n: usize) -> Vec<u16> {
        core::iter::repeat_n(c as u16, n).collect()
    }

    fn u16_to_string(s: &WStr) -> String {
        u16_slice_to_string(s.as_slice())
    }
}
