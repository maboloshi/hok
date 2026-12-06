//! End-to-end coverage for shim diagnostics aligned with Scoop's develop shim
//! (0.6.1): startup failures report the command and the Win32 error, and a
//! malformed `.shim` line is fatal.
//!
//! The probes copy the real shim binary next to a generated `.shim` file; the
//! target is the `argv-echo` probe, which also proves that a rejected file
//! never starts the target.

#![cfg(windows)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ECHO_BIN: &str = env!("CARGO_BIN_EXE_argv-echo");
const SHIM: &str = env!("CARGO_BIN_EXE_hok-shim");

fn probe_dir(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("hok-shim-diag-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create probe dir");
    dir
}

fn install(dir: &Path, body: &str) {
    fs::copy(SHIM, dir.join("probe.exe")).expect("copy shim");
    fs::write(dir.join("probe.shim"), body).expect("write .shim");
}

fn install_bytes(dir: &Path, body: &[u8]) {
    fs::copy(SHIM, dir.join("probe.exe")).expect("copy shim");
    fs::write(dir.join("probe.shim"), body).expect("write .shim");
}

fn run(dir: &Path, argv_out: Option<&Path>) -> Output {
    let mut cmd = Command::new(dir.join("probe.exe"));
    if let Some(out) = argv_out {
        cmd.env("HOK_ARGV_ECHO_OUT", out);
    }
    cmd.output().expect("run probe")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn shim_path(dir: &Path) -> String {
    dir.join("probe.shim").display().to_string()
}

#[test]
fn missing_shim_file_is_reported_with_the_win32_error() {
    let dir = probe_dir("missing-shim");
    install(&dir, "path = unused\n");
    // Remove the file after installing the probe executable.
    fs::remove_file(dir.join("probe.shim")).unwrap();

    let out = run(&dir, None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.starts_with("Shim: Cannot open shim file for read: '"),
        "{err}"
    );
    assert!(err.contains(&shim_path(&dir)), "{err}");
    assert!(err.contains("(error 2:"), "{err}");
}

#[test]
fn missing_path_is_reported() {
    let dir = probe_dir("missing-path");
    install(&dir, "args = x\n");

    let out = run(&dir, None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.starts_with("Shim: 'path' not found in shim file '"),
        "{err}"
    );
    assert!(err.contains(&shim_path(&dir)), "{err}");
}

#[test]
fn empty_path_is_treated_as_missing() {
    let dir = probe_dir("empty-path");
    install(&dir, "path =\nargs = x\n");

    let out = run(&dir, None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("'path' not found in shim file"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn leading_separator_path_is_reported() {
    let dir = probe_dir("separator-path");
    install(&dir, "path = \\Windows\\System32\\cmd.exe\n");

    let out = run(&dir, None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("'path' must not begin with a separator in shim file"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn create_process_failure_prints_the_command_and_the_win32_error() {
    let dir = probe_dir("create-failure");
    let missing = dir.join("no-such-target.exe");
    install(
        &dir,
        &format!("path = {}\nargs = --flag\n", missing.display()),
    );

    let out = run(&dir, None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.starts_with("Shim: Could not create process with command '"),
        "{err}"
    );
    assert!(err.contains(&missing.display().to_string()), "{err}");
    assert!(err.contains("--flag"), "{err}");
    assert!(err.contains("(error 2:"), "{err}");
}

#[test]
fn malformed_line_is_fatal_and_starts_no_target() {
    let dir = probe_dir("malformed");
    let argv_out = dir.join("argv.txt");
    install(
        &dir,
        &format!("path = {ECHO_BIN}\nthis line is broken\nargs = never\n"),
    );

    let out = run(&dir, Some(&argv_out));
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("Shim: malformed line 'this line is broken' in shim file '"),
        "{err}"
    );
    assert!(err.contains(&shim_path(&dir)), "{err}");
    assert!(err.contains("expected 'key = value'."), "{err}");
    assert!(
        !argv_out.exists(),
        "a malformed .shim must not start the target"
    );
}

#[test]
fn empty_key_is_malformed() {
    let dir = probe_dir("empty-key");
    install(&dir, &format!("path = {ECHO_BIN}\n= value\n"));

    let out = run(&dir, None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("malformed line '= value'"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn invalid_utf8_line_warns_and_still_runs() {
    let dir = probe_dir("invalid-utf8");
    let argv_out = dir.join("argv.txt");
    let mut body = format!("path = {ECHO_BIN}\n").into_bytes();
    body.extend_from_slice(&[0xFF, b'\n']);
    body.extend_from_slice(b"args = END\n");
    install_bytes(&dir, &body);

    let out = run(&dir, Some(&argv_out));
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("Shim: invalid UTF-8 line in shim file"),
        "{}",
        stderr(&out)
    );
    assert_eq!(fs::read_to_string(&argv_out).unwrap(), "END\n");
}

#[test]
fn empty_env_name_warns_and_still_runs() {
    let dir = probe_dir("empty-env-name");
    let argv_out = dir.join("argv.txt");
    install(&dir, &format!("path = {ECHO_BIN}\nenv: = x\nargs = END\n"));

    let out = run(&dir, Some(&argv_out));
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("Shim: empty variable name after 'env:' or 'env?:' in shim file"),
        "{}",
        stderr(&out)
    );
    assert_eq!(fs::read_to_string(&argv_out).unwrap(), "END\n");
}
