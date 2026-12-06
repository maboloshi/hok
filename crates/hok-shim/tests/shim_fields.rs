//! End-to-end coverage for the `.shim` fields that Scoop's develop shim
//! (0.6.1) defines: unbounded field values and file size, accumulating `args`
//! lines, `cwd`, and the `env:` / `env!:` override semantics.
//!
//! The probes are the real shim binaries copied next to a generated `.shim`
//! file; targets are the `argv-echo` probe (argument observation) and
//! `cmd.exe` (cwd / environment observation).

#![cfg(windows)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const ECHO_BIN: &str = env!("CARGO_BIN_EXE_argv-echo");
const SHIM: &str = env!("CARGO_BIN_EXE_hok-shim");
const CMD: &str = r"C:\Windows\System32\cmd.exe";

fn probe_dir(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("hok-shim-fields-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create probe dir");
    dir
}

fn install(dir: &Path, body: &str) {
    fs::copy(SHIM, dir.join("probe.exe")).expect("copy shim");
    fs::write(dir.join("probe.shim"), body).expect("write .shim");
}

/// Run the probe with an optional parent environment override, returning the
/// argv the target received (the target writes one argument per line).
fn argv_of(dir: &Path) -> Vec<String> {
    let out = dir.join("argv.txt");
    let _ = fs::remove_file(&out);
    let status = Command::new(dir.join("probe.exe"))
        .env("HOK_ARGV_ECHO_OUT", &out)
        .status()
        .expect("run probe");
    assert!(status.success(), "shim exited with {status}");
    fs::read_to_string(&out)
        .expect("target wrote no output")
        .lines()
        .map(str::to_owned)
        .collect()
}

fn run_cmd(dir: &Path, parent: Option<(&str, &str)>) -> String {
    let mut cmd = Command::new(dir.join("probe.exe"));
    if let Some((key, value)) = parent {
        cmd.env(key, value);
    }
    let out = cmd.output().expect("run probe");
    assert!(out.status.success(), "shim exited with {}", out.status);
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn shim_args_field_has_no_511_unit_cap() {
    for n in [600usize, 5_000, 20_000] {
        let dir = probe_dir(&format!("long-args-{n}"));
        install(
            &dir,
            &format!("path = {ECHO_BIN}\r\nargs = {}\r\n", "A".repeat(n)),
        );
        let got = argv_of(&dir);
        assert_eq!(got.len(), 1, "one args value is one target argument");
        assert_eq!(got[0].len(), n, "shim args of {n} units was cut");
    }
}

#[test]
fn shim_file_beyond_4096_bytes_is_read_whole() {
    // The old reader stopped at 4096 bytes, losing every line after it.
    let dir = probe_dir("large-file");
    install(
        &dir,
        &format!(
            "path = {ECHO_BIN}\r\n# {}\r\nargs = ENDMARK\r\n",
            "C".repeat(6_000)
        ),
    );
    assert_eq!(argv_of(&dir), vec!["ENDMARK".to_owned()]);
}

#[test]
fn args_lines_accumulate_in_order() {
    let dir = probe_dir("multi-args");
    install(
        &dir,
        &format!("path = {ECHO_BIN}\r\nargs = one\r\nargs = two three\r\nargs = four\r\n"),
    );
    assert_eq!(
        argv_of(&dir),
        vec![
            "one".to_owned(),
            "two".to_owned(),
            "three".to_owned(),
            "four".to_owned()
        ]
    );
}

#[test]
fn args_quotes_are_command_line_syntax() {
    let dir = probe_dir("quoted-args");
    install(
        &dir,
        &format!("path = {ECHO_BIN}\r\nargs = \"a b\" c\r\nargs = \"\"\r\n"),
    );
    assert_eq!(
        argv_of(&dir),
        vec!["a b".to_owned(), "c".to_owned(), String::new()]
    );
}

#[test]
fn path_without_spaces_around_equals_is_accepted() {
    let dir = probe_dir("no-spaces");
    install(&dir, &format!("path={ECHO_BIN}\nargs=x\n"));
    assert_eq!(argv_of(&dir), vec!["x".to_owned()]);
}

#[test]
fn cwd_field_is_honoured() {
    let dir = probe_dir("cwd");
    install(
        &dir,
        &format!("path = \"{CMD}\"\r\nargs = /c cd\r\ncwd = C:\\Windows\r\n"),
    );
    assert_eq!(run_cmd(&dir, None), "C:\\Windows");
}

#[test]
fn env_prefixes_follow_scoop_semantics() {
    let key = "HOK_SHIM_E2E_ENV";
    let dir = probe_dir("env");
    install(
        &dir,
        &format!("path = \"{CMD}\"\r\nargs = /c echo [%{key}%]\r\nenv:{key} = shim\r\n"),
    );
    // Absent in the parent: the shim sets its value.
    assert_eq!(run_cmd(&dir, None), "[shim]");
    // Present in the parent: `env:` keeps the parent's value.
    assert_eq!(run_cmd(&dir, Some((key, "parent"))), "[parent]");

    let force_dir = probe_dir("env-force");
    install(
        &force_dir,
        &format!("path = \"{CMD}\"\r\nargs = /c echo [%{key}%]\r\nenv!:{key} = forced\r\n"),
    );
    assert_eq!(
        run_cmd(&force_dir, Some((key, "parent"))),
        "[forced]",
        "env!: must override the parent environment"
    );
}

#[test]
fn env_values_expand_but_args_do_not() {
    let key = "HOK_SHIM_E2E_EXPAND";
    let dir = probe_dir("expand");
    install(
        &dir,
        &format!("path = \"{CMD}\"\r\nargs = /c echo [%{key}%]\r\nenv!:{key} = %SystemRoot%\r\n"),
    );
    assert_eq!(
        run_cmd(&dir, None).to_lowercase(),
        format!(
            "[{}]",
            env::var("SystemRoot").unwrap_or_default().to_lowercase()
        )
    );

    // `args` is command-line text: the shim must not pre-expand `%VAR%`, or a
    // variable the shim itself overrides would reach the target with the
    // parent's old value.
    let arg_dir = probe_dir("args-raw");
    install(
        &arg_dir,
        &format!("path = \"{CMD}\"\r\nargs = /c echo %{key}%\r\nenv!:{key} = fromshim\r\n"),
    );
    assert_eq!(run_cmd(&arg_dir, Some((key, "fromparent"))), "fromshim");
}
