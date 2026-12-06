//! hok-shim — Shim launcher for hok (no_std, no alloc).
//!
//! Fully conformant with the Scoop Shim File Format specification:
//! https://github.com/ScoopInstaller/Shim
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
        dst
    }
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
    fn WriteFile(
        hFile: isize,
        lpBuffer: *const u8,
        nNumberOfBytesToWrite: u32,
        lpNumberOfBytesWritten: *mut u32,
        lpOverlapped: *const u8,
    ) -> i32;
    fn ResumeThread(hThread: isize) -> u32;
    fn GetLastError() -> u32;
    fn GetProcessHeap() -> isize;
    fn HeapAlloc(hHeap: isize, dwFlags: u32, dwBytes: usize) -> *mut u8;
    fn HeapFree(hHeap: isize, dwFlags: u32, lpMem: *mut u8) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteExW(lpExecInfo: *mut u8) -> i32;
}

// ── Constants ──────────────────────────────────────────────────────────

const MAX_U16: usize = 512;
/// Longest command line Windows accepts, in UTF-16 units including the
/// terminating NUL (`CreateProcessW`'s documented `lpCommandLine` limit).
const CMDLINE_MAX_U16: usize = 32767;
/// Command lines shorter than this are assembled in an inline stack buffer;
/// longer ones get a heap buffer sized to the data.
const CMDLINE_STACK_U16: usize = 1024;
const EVARS_MAX: usize = 8;
const FILE_BUF: usize = 4096;
const GENERIC_READ: u32 = 0x8000_0000;
const FILE_SHARE_READ: u32 = 1;
const OPEN_EXISTING: u32 = 3;
const INVALID_HANDLE: isize = -1;
const NULL_HANDLE: isize = 0;
const ERROR_ELEVATION_REQUIRED: u32 = 740;
const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
const CREATE_SUSPENDED: u32 = 4;
const INFINITE: u32 = 0xFFFF_FFFF;
const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;

// ── U16Buf: fixed-size UTF-16 string buffer ──────────────────────────

#[derive(Copy, Clone)]
struct U16Buf {
    buf: [u16; MAX_U16],
    len: usize,
}

impl U16Buf {
    fn new() -> Self {
        U16Buf {
            buf: [0; MAX_U16],
            len: 0,
        }
    }
    fn ptr(&self) -> *const u16 {
        self.buf.as_ptr()
    }
    fn mut_ptr(&mut self) -> *mut u16 {
        self.buf.as_mut_ptr()
    }
    fn slice(&self) -> &[u16] {
        unsafe { core::slice::from_raw_parts(self.ptr(), self.len) }
    }

    fn from_slice(s: &[u16]) -> Self {
        let n = s.len().min(MAX_U16 - 1);
        let mut b = Self::new();
        unsafe {
            core::ptr::copy_nonoverlapping(s.as_ptr(), b.mut_ptr(), n);
        }
        b.buf[n] = 0;
        b.len = n;
        b
    }

    fn set_utf8(&mut self, s: &[u8]) {
        let utf8 = core::str::from_utf8(s).unwrap_or("");
        let mut i = 0;
        for c in utf8.encode_utf16() {
            if i >= MAX_U16 - 1 {
                break;
            }
            self.buf[i] = c;
            i += 1;
        }
        self.buf[i] = 0;
        self.len = i;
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

unsafe fn u16_strlen(p: *const u16, max: usize) -> usize {
    unsafe {
        let mut i = 0;
        while i < max && *p.add(i) != 0 {
            i += 1;
        }
        i
    }
}

unsafe fn u16_to_buf(ptr: *const u16) -> U16Buf {
    unsafe {
        let len = u16_strlen(ptr, MAX_U16 - 1);
        let mut b = U16Buf::new();
        core::ptr::copy_nonoverlapping(ptr, b.mut_ptr(), len);
        b.buf[len] = 0;
        b.len = len;
        b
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
pub(crate) fn is_known_field(key: &[u8]) -> bool {
    u16_ieq(key, b"path")
        || u16_ieq(key, b"args")
        || u16_ieq(key, b"cwd")
        || u16_ieq(key, b"workdir")
        || u16_ieq(key, b"elevate")
        || u16_ieq(key, b"runas")
}

// ── .shim file I/O ────────────────────────────────────────────────────

unsafe fn read_shim_file(path: &U16Buf) -> ([u8; FILE_BUF], usize) {
    unsafe {
        let mut buf = [0u8; FILE_BUF];
        let h = CreateFileW(
            path.ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            core::ptr::null(),
            OPEN_EXISTING,
            0,
            NULL_HANDLE,
        );
        if h == INVALID_HANDLE || h == NULL_HANDLE {
            return (buf, 0);
        }
        let mut read: u32 = 0;
        ReadFile(
            h,
            buf.as_mut_ptr(),
            FILE_BUF as u32,
            &mut read,
            core::ptr::null(),
        );
        let n = read as usize;
        CloseHandle(h);
        (buf, n)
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

pub(crate) fn parse_key_value(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let trimmed = trim_spaces(line);
    if trimmed.is_empty() {
        return None;
    }
    // Comments: # ; //
    if trimmed[0] == b'#' || trimmed[0] == b';' {
        return None;
    }
    if trimmed.len() >= 2 && trimmed[0] == b'/' && trimmed[1] == b'/' {
        return None;
    }

    let eq_pos = trimmed.windows(3).position(|w| w == b" = ")?;
    let key = trim_spaces(&trimmed[..eq_pos]);
    let raw_val = trim_spaces(&trimmed[eq_pos + 3..]);

    let val = if raw_val.len() >= 2 && raw_val[0] == b'"' && raw_val[raw_val.len() - 1] == b'"' {
        &raw_val[1..raw_val.len() - 1]
    } else {
        raw_val
    };

    Some((key, val))
}

// ── Env var expansion ────────────────────────────────────────────────

/// Expand `%ENV%` using ExpandEnvironmentStringsW.
unsafe fn expand_env(src: &U16Buf) -> U16Buf {
    unsafe {
        let required = ExpandEnvironmentStringsW(src.ptr(), core::ptr::null_mut(), 0);
        if required == 0 || required as usize > MAX_U16 {
            return *src;
        }
        let mut buf = [0u16; MAX_U16];
        let actual = ExpandEnvironmentStringsW(src.ptr(), buf.as_mut_ptr(), required);
        if actual == 0 {
            return *src;
        }
        u16_to_buf(buf.as_ptr())
    }
}

/// Replace all `%~dp0` with target exe directory (trailing backslash).
pub(crate) fn expand_dp0(val: &mut U16Buf, target_dir: &U16Buf) {
    let dp0: &[u16] = &[
        b'%' as u16,
        b'~' as u16,
        b'd' as u16,
        b'p' as u16,
        b'0' as u16,
    ];
    let td = target_dir.slice();
    loop {
        let slice = val.slice();
        if slice.len() < 5 {
            break;
        }
        let mut found = None;
        for i in 0..=slice.len() - 5 {
            if &slice[i..i + 5] == dp0 {
                found = Some(i);
                break;
            }
        }
        let Some(pos) = found else { break };
        let mut buf = [0u16; MAX_U16];
        let mut out = 0usize;
        for &c in &slice[..pos] {
            if out >= MAX_U16 - 2 {
                break;
            }
            buf[out] = c;
            out += 1;
        }
        for &c in td.iter() {
            if out >= MAX_U16 - 2 {
                break;
            }
            buf[out] = c;
            out += 1;
        }
        for &c in &slice[pos + 5..] {
            if out >= MAX_U16 - 2 {
                break;
            }
            buf[out] = c;
            out += 1;
        }
        buf[out] = 0;
        val.buf = buf;
        val.len = out;
    }
}

// ── Path resolution ───────────────────────────────────────────────────

unsafe fn get_shim_dir() -> U16Buf {
    unsafe {
        let mut buf = [0u16; MAX_U16];
        let len = GetModuleFileNameW(NULL_HANDLE, buf.as_mut_ptr(), MAX_U16 as u32);
        if len == 0 || len as usize >= MAX_U16 {
            return U16Buf::new();
        }
        let mut last_sep = 0usize;
        for (i, &c) in buf.iter().enumerate().take(len as usize) {
            if c == b'\\' as u16 || c == b'/' as u16 {
                last_sep = i;
            }
        }
        U16Buf::from_slice(&buf[..last_sep])
    }
}

unsafe fn get_exe_stem() -> U16Buf {
    unsafe {
        let mut buf = [0u16; MAX_U16];
        let len = GetModuleFileNameW(NULL_HANDLE, buf.as_mut_ptr(), MAX_U16 as u32);
        if len == 0 || len as usize >= MAX_U16 {
            return U16Buf::new();
        }
        let mut file_start = 0usize;
        for (i, &c) in buf.iter().enumerate().take(len as usize) {
            if c == b'\\' as u16 || c == b'/' as u16 {
                file_start = i + 1;
            }
        }
        let mut ext_end = len as usize;
        for i in (file_start..len as usize).rev() {
            if buf[i] == b'.' as u16 {
                ext_end = i;
                break;
            }
        }
        U16Buf::from_slice(&buf[file_start..ext_end])
    }
}

unsafe fn get_shim_path(dir: &U16Buf, stem: &U16Buf) -> U16Buf {
    let mut buf = [0u16; MAX_U16];
    let mut pos = 0;
    for &c in dir.slice().iter() {
        if pos < MAX_U16 - 6 {
            buf[pos] = c;
            pos += 1;
        }
    }
    buf[pos] = b'\\' as u16;
    pos += 1;
    for &c in stem.slice().iter() {
        if pos < MAX_U16 - 6 {
            buf[pos] = c;
            pos += 1;
        }
    }
    let ext = [
        b'.' as u16,
        b's' as u16,
        b'h' as u16,
        b'i' as u16,
        b'm' as u16,
        0,
    ];
    for &c in ext.iter() {
        if pos < MAX_U16 {
            buf[pos] = c;
            pos += 1;
        }
    }
    buf[pos - 1] = 0;
    U16Buf::from_slice(&buf[..pos - 1])
}

/// Get the directory portion of a resolved target path (for `%~dp0` expansion).
pub(crate) fn target_dir_of(resolved: &U16Buf) -> U16Buf {
    let slice = resolved.slice();
    let mut last_sep = 0usize;
    for (i, &c) in slice.iter().enumerate() {
        if c == b'\\' as u16 || c == b'/' as u16 {
            last_sep = i + 1;
        }
    }
    U16Buf::from_slice(&slice[..last_sep])
}

unsafe fn resolve_target(raw: &U16Buf, shim_dir: &U16Buf) -> U16Buf {
    unsafe {
        let raw_slice = raw.slice();
        if raw_slice.len() < 5 {
            return *raw;
        }
        let prefix: &[u16] = &[
            b'~' as u16,
            b'\\' as u16,
            b'.' as u16,
            b'.' as u16,
            b'\\' as u16,
        ];
        if &raw_slice[..5] == prefix {
            let mut buf = [0u16; MAX_U16];
            let mut pos = 0;
            for &c in shim_dir.slice().iter() {
                if pos < MAX_U16 - 3 {
                    buf[pos] = c;
                    pos += 1;
                }
            }
            for &c in [b'\\' as u16, b'.' as u16, b'.' as u16, b'\\' as u16].iter() {
                buf[pos] = c;
                pos += 1;
            }
            for &c in raw_slice[5..].iter() {
                if pos < MAX_U16 - 2 {
                    buf[pos] = c;
                    pos += 1;
                }
            }
            buf[pos] = 0;
            return U16Buf::from_slice(&buf[..pos]);
        }
        let mut resolved = [0u16; MAX_U16];
        let mut file_part: *mut u16 = core::ptr::null_mut();
        let len = GetFullPathNameW(
            raw.ptr(),
            MAX_U16 as u32,
            resolved.as_mut_ptr(),
            &mut file_part,
        );
        if len > 0 && (len as usize) < MAX_U16 {
            return u16_to_buf(resolved.as_ptr());
        }
        *raw
    }
}

// ── GUI detection via PE header (no shell32 dependency) ────────────

/// Check if the target executable has GUI subsystem by reading its PE header.
/// Reads the IMAGE_OPTIONAL_HEADER->Subsystem field: 2 = GUI, 3 = Console.
unsafe fn is_gui_app(path: &U16Buf) -> bool {
    unsafe {
        let h = CreateFileW(
            path.ptr(),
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
    unsafe fn build(path: &U16Buf, shim_args: &U16Buf, user_tail: &[u16]) -> Self {
        let path = trim_nul(path.slice());
        let shim_args = trim_nul(shim_args.slice());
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

unsafe fn spawn(
    path: &U16Buf,
    args: &U16Buf,
    user_tail: &[u16],
    cwd: &U16Buf,
    elevate_req: bool,
) -> (isize, bool) {
    unsafe {
        if elevate_req {
            return (NULL_HANDLE, true);
        }

        let mut cmdline = CmdLine::build(path, args, user_tail);

        let mut si: [u8; 104] = [0u8; 104];
        *(si.as_mut_ptr() as *mut u32) = 104;
        let mut pi: [u8; 24] = [0u8; 24];

        let cwd_ptr = if cwd.len > 0 {
            cwd.ptr()
        } else {
            core::ptr::null()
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
            ResumeThread(thread_h);
            return (proc_h, false);
        }

        if GetLastError() == ERROR_ELEVATION_REQUIRED {
            return (NULL_HANDLE, true);
        }

        (NULL_HANDLE, false)
    }
}

/// Launch with elevation via ShellExecuteExW and wait for exit.
/// Returns the child's exit code.
unsafe fn do_elevate(path: &U16Buf, args: &U16Buf, user_tail: &[u16], cwd: &U16Buf) -> u32 {
    unsafe {
        let verb: &[u16] = &[
            b'r' as u16,
            b'u' as u16,
            b'n' as u16,
            b'a' as u16,
            b's' as u16,
            0,
        ];
        let verb_buf = U16Buf::from_slice(verb);
        // `lpParameters` is read by ShellExecuteExW during the call; the buffer
        // stays alive until this function returns.
        let cmdline = CmdLine::build(path, args, user_tail);
        let cwd_ptr = if cwd.len > 0 {
            cwd.ptr()
        } else {
            core::ptr::null()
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
            lpVerb: verb_buf.ptr(),
            lpFile: path.ptr(),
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
            return 1;
        }

        let proc_h = sei.hProcess;
        if proc_h == NULL_HANDLE || proc_h == INVALID_HANDLE {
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

        // ── Parse .shim file ───────────────────────────────────────────
        let shim_dir = get_shim_dir();
        let exe_stem = get_exe_stem();
        let shim_path = get_shim_path(&shim_dir, &exe_stem);

        let (content, content_len) = read_shim_file(&shim_path);
        if content_len == 0 {
            write_stderr(b"shim: cannot read .shim file\n");
            return 1;
        }

        let mut content_slice = &content[..content_len];

        // Strip UTF-8 BOM (\xEF\xBB\xBF) if present
        if content_slice.len() >= 3
            && content_slice[0] == 0xEF
            && content_slice[1] == 0xBB
            && content_slice[2] == 0xBF
        {
            content_slice = &content_slice[3..];
        }

        let mut target = U16Buf::new();
        let mut args_u16 = U16Buf::new();
        let mut cwd_u16 = U16Buf::new();
        let mut elevate = false;
        let mut env_names: [U16Buf; EVARS_MAX] = [U16Buf::new(); EVARS_MAX];
        let mut env_vals: [U16Buf; EVARS_MAX] = [U16Buf::new(); EVARS_MAX];
        let mut env_count = 0usize;
        let mut has_target = false;

        let mut offset = 0usize;
        while let Some((line, next)) = next_line(content_slice, offset) {
            if let Some((key, val)) = parse_key_value(line) {
                if u16_ieq(key, b"path") {
                    target.set_utf8(val);
                    has_target = true;
                } else if u16_ieq(key, b"args") {
                    args_u16.set_utf8(val);
                } else if u16_ieq(key, b"cwd") || u16_ieq(key, b"workdir") {
                    cwd_u16.set_utf8(val);
                } else if u16_ieq(key, b"elevate") || u16_ieq(key, b"runas") {
                    // Only true/1/yes means elevate
                    if (val.len() == 1 && val[0] == b'1')
                        || u16_ieq(val, b"true")
                        || u16_ieq(val, b"yes")
                    {
                        elevate = true;
                    }
                } else if env_count < EVARS_MAX && !is_known_field(key) {
                    // Environment variable override (case-insensitive key)
                    env_names[env_count].set_utf8(key);
                    env_vals[env_count].set_utf8(val);
                    env_count += 1;
                }
            }
            offset = next;
        }

        if !has_target {
            write_stderr(b"shim: no 'path' in .shim file\n");
            return 1;
        }

        let resolved = resolve_target(&target, &shim_dir);
        let target_dir = target_dir_of(&resolved);

        // Expand env vars in path, args, cwd
        let target_exp = expand_env(&resolved);
        let mut args_exp = expand_env(&args_u16);
        let mut cwd_exp = U16Buf::new();

        // Expand %~dp0 in args and cwd (NOT in path, per spec)
        expand_dp0(&mut args_exp, &target_dir);

        if cwd_u16.len > 0 {
            cwd_exp = expand_env(&cwd_u16);
            expand_dp0(&mut cwd_exp, &target_dir);
        }

        // Expand env vars in env override values
        let mut env_vals_exp: [U16Buf; EVARS_MAX] = [U16Buf::new(); EVARS_MAX];
        for i in 0..env_count {
            env_vals_exp[i] = expand_env(&env_vals[i]);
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

        // ── Set environment variable overrides ──────────────────────
        for i in 0..env_count {
            SetEnvironmentVariableW(env_names[i].ptr(), env_vals_exp[i].ptr());
        }

        // ── GUI detection + console handling ──────────────────────────
        if is_gui_app(&target_exp) {
            // GUI app: hide console unless there are args (user wants terminal output)
            if has_user_args || args_exp.len > 0 {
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
        let (proc_h, needs_elevate) = spawn(&target_exp, &args_exp, user_tail, &cwd_exp, elevate);
        if needs_elevate {
            return do_elevate(&target_exp, &args_exp, user_tail, &cwd_exp) as i32;
        }
        if proc_h == NULL_HANDLE {
            return 1;
        }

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

    #[test]
    fn test_parse_path() {
        let (k, v) = parse_key_value(b"path = C:\\test.exe").unwrap();
        assert_eq!(k, b"path");
        assert_eq!(v, b"C:\\test.exe");
    }
    #[test]
    fn test_parse_quoted() {
        let (k, v) = parse_key_value(b"path = \"C:\\Program Files\\app.exe\"").unwrap();
        assert_eq!(k, b"path");
        assert_eq!(v, b"C:\\Program Files\\app.exe");
    }
    #[test]
    fn test_parse_args() {
        let (k, v) = parse_key_value(b"args = --verbose --all").unwrap();
        assert_eq!(k, b"args");
        assert_eq!(v, b"--verbose --all");
    }
    #[test]
    fn test_parse_comment_hash() {
        assert!(parse_key_value(b"# this is a comment").is_none());
    }
    #[test]
    fn test_parse_comment_semicolon() {
        assert!(parse_key_value(b"; comment").is_none());
    }
    #[test]
    fn test_parse_comment_slash() {
        assert!(parse_key_value(b"// comment").is_none());
    }
    #[test]
    fn test_parse_empty() {
        assert!(parse_key_value(b"  ").is_none());
    }
    #[test]
    fn test_parse_no_equals() {
        assert!(parse_key_value(b"invalid").is_none());
    }
    #[test]
    fn test_parse_extra_spaces() {
        let (k, v) = parse_key_value(b"  path  =  \"value\"  ").unwrap();
        assert_eq!(k, b"path");
        assert_eq!(v, b"value");
    }

    #[test]
    fn test_target_dir_simple() {
        let p = U16Buf::from_slice(&utf16("C:\\apps\\7zip\\current\\7z.exe"));
        let d = target_dir_of(&p);
        assert_eq!(u16_to_string(&d), "C:\\apps\\7zip\\current\\");
    }
    #[test]
    fn test_target_dir_root() {
        let p = U16Buf::from_slice(&utf16("C:\\test.exe"));
        let d = target_dir_of(&p);
        assert_eq!(u16_to_string(&d), "C:\\");
    }

    #[test]
    fn test_expand_dp0_in_args() {
        let mut val = U16Buf::from_slice(&utf16(r#""%~dp0sub\file""#));
        let target_dir = U16Buf::from_slice(&utf16(r"C:\apps\7zip\current\"));
        expand_dp0(&mut val, &target_dir);
        let result = u16_to_string(&val);
        assert_eq!(result, r#""C:\apps\7zip\current\sub\file""#);
    }
    #[test]
    fn test_expand_dp0_no_match() {
        let mut val = U16Buf::from_slice(&utf16(r"--flag value"));
        let target_dir = U16Buf::from_slice(&utf16(r"C:\dir\"));
        expand_dp0(&mut val, &target_dir);
        assert_eq!(u16_to_string(&val), "--flag value");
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
        let path = U16Buf::from_slice(&utf16(r"C:\apps\7z.exe"));
        let args = U16Buf::from_slice(&utf16("--yes"));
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
        let path = U16Buf::from_slice(&utf16(r"C:\Program Files\app.exe"));
        let args = U16Buf::new();
        let tail = utf16("--flag");
        let line = unsafe { CmdLine::build(&path, &args, &tail) };
        assert_eq!(
            cmdline_string(&line),
            r#""C:\Program Files\app.exe" --flag"#
        );
    }
    #[test]
    fn test_cmdline_long_tail_uses_heap_and_keeps_everything() {
        let path = U16Buf::from_slice(&utf16(r"C:\Scoop\shims\gh.exe"));
        let args = U16Buf::new();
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
            let path = U16Buf::from_slice(&utf16(r"C:\x.exe"));
            let args = U16Buf::new();
            let tail = repeat_u16(b'a', n);
            let line = unsafe { CmdLine::build(&path, &args, &tail) };
            assert_eq!(line.len, 8 + 1 + n, "tail of {n} units was cut");
            assert!(cmdline_string(&line).ends_with(&u16_slice_to_string(&tail)));
        }
    }
    #[test]
    fn test_cmdline_truncates_at_windows_limit() {
        let path = U16Buf::from_slice(&utf16(r"C:\x.exe"));
        let args = U16Buf::new();
        let tail = repeat_u16(b'a', 40000);
        let line = unsafe { CmdLine::build(&path, &args, &tail) };
        assert_eq!(line.len, CMDLINE_MAX_U16 - 1);
        assert!(cmdline_string(&line).ends_with('a'));
    }
    #[test]
    fn test_cmdline_truncation_keeps_surrogate_pair_whole() {
        let path = U16Buf::from_slice(&utf16(r"C:\x.exe"));
        let args = U16Buf::new();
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

    fn u16_to_string(b: &U16Buf) -> String {
        let slice = b.slice();
        String::from_utf16_lossy(slice)
    }
}
