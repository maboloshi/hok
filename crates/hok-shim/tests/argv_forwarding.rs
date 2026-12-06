//! End-to-end argument forwarding for both shim variants.
//!
//! Each case installs a real `hok-shim{,-gui}.exe` copy as `probe.exe` next to
//! a `probe.shim` that points at the `argv-echo` probe, runs it with a long
//! argument list, and compares the arguments the target received with the ones
//! the test passed in. Regression guard for the old fixed 512-unit buffer that
//! silently cut every argument list at 511 UTF-16 units.

#![cfg(windows)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const ECHO_BIN: &str = env!("CARGO_BIN_EXE_argv-echo");

fn shim_variants() -> [(&'static str, &'static str); 2] {
    [
        ("console", env!("CARGO_BIN_EXE_hok-shim")),
        ("gui", env!("CARGO_BIN_EXE_hok-shim-gui")),
    ]
}

fn probe_dir(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("hok-shim-argv-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create probe dir");
    dir
}

/// Copy one shim variant to `probe.exe` and write the matching `.shim` file.
fn install_probe(dir: &Path, shim_exe: &str, shim_body: &str) {
    fs::copy(shim_exe, dir.join("probe.exe")).expect("copy shim");
    fs::write(dir.join("probe.shim"), shim_body).expect("write .shim");
}

fn probe_shim(shim_args: &str) -> String {
    let mut body = format!("path = {ECHO_BIN}\n");
    if !shim_args.is_empty() {
        body.push_str(&format!("args = {shim_args}\n"));
    }
    body
}

/// Run `probe.exe` with `args` and return the argv the target received.
fn run_probe(dir: &Path, args: &[String]) -> Vec<String> {
    let out_file = dir.join("argv.txt");
    let _ = fs::remove_file(&out_file);
    let status = Command::new(dir.join("probe.exe"))
        .args(args)
        .env("HOK_ARGV_ECHO_OUT", &out_file)
        .status()
        .expect("run probe");
    assert!(status.success(), "shim exited with {status}");
    let text = fs::read_to_string(&out_file).expect("target wrote no output");
    text.lines().map(str::to_owned).collect()
}

/// Deterministic filler mixing spaces, quotes and backslashes — the characters
/// that Windows command-line quoting rules are most sensitive to.
fn mixed(len: usize) -> String {
    const PATTERN: &[u8] = b"a b \"c\" \\d\\ e/f%g=~";
    PATTERN
        .iter()
        .cycle()
        .take(len)
        .map(|&b| b as char)
        .collect()
}

fn assert_forwarded(variant: &str, exe: &str, name: &str, shim_args: &str, args: &[String]) {
    let dir = probe_dir(&format!("{variant}-{name}"));
    install_probe(&dir, exe, &probe_shim(shim_args));
    let got = run_probe(&dir, args);
    let mut expected: Vec<String> = Vec::new();
    if !shim_args.is_empty() {
        // The `.shim` `args` value is inserted verbatim into the command line,
        // so the target parses it as its own arguments.
        expected.extend(shim_args.split_whitespace().map(str::to_owned));
    }
    expected.extend(args.iter().cloned());
    assert_eq!(got, expected, "variant {variant}, case {name}");
}

#[test]
fn forwards_arguments_across_former_cliffs() {
    for (variant, exe) in shim_variants() {
        // 511 was the old argument-copy limit; 2044 the old output-buffer limit.
        for len in [511usize, 512, 2043, 2044, 2045, 4096] {
            let args = vec![mixed(len)];
            assert_forwarded(variant, exe, &format!("len-{len}"), "", &args);
        }
    }
}

#[test]
fn forwards_multiple_long_arguments() {
    for (variant, exe) in shim_variants() {
        let args = vec![
            "api".to_owned(),
            "graphql".to_owned(),
            "--hostname".to_owned(),
            "github.com".to_owned(),
            "-f".to_owned(),
            format!("query={}", mixed(700)),
            "-F".to_owned(),
            "first=50".to_owned(),
            mixed(3000),
        ];
        assert_forwarded(variant, exe, "gh-graphql", "", &args);
    }
}

#[test]
fn forwards_arguments_near_the_windows_limit() {
    for (variant, exe) in shim_variants() {
        let args = vec![mixed(16000), "-f".to_owned(), mixed(4000)];
        assert_forwarded(variant, exe, "long", "", &args);
    }
}

#[test]
fn forwards_shim_args_before_user_arguments() {
    for (variant, exe) in shim_variants() {
        let args = vec![mixed(600)];
        assert_forwarded(variant, exe, "with-shim-args", "--verbose --all", &args);
    }
}
