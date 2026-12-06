//! `hok shim info` renders upstream `Get-ShimInfo`'s property list, and `-v`
//! (the global verbosity flag, upstream's `scoop shim info <name> -v`) adds the
//! body block: the `VERSIONINFO` version/origin plus the capability flags the
//! body declares.
//!
//! The fixture writes the shim files directly instead of running `hok shim
//! add`: adding a shim persists the shims directory to the user's `PATH`, which
//! a throwaway test must not touch.

mod common;

use std::path::{Path, PathBuf};

use common::{hok, isolate, text};

fn run(args: &[&str], home: &Path, scoop: &Path) -> (i32, String) {
    let mut cmd = hok();
    cmd.args(args)
        .args(["--lang", "en", "--no-color"])
        .env("SCOOP", scoop)
        .env("SCOOP_GLOBAL", scoop.join("global"))
        .env("SCOOP_CACHE", scoop.join("cache"));
    isolate(&mut cmd, home);
    text(cmd.output().expect("run hok"))
}

/// A throwaway installation: `<scoop>/apps/demo/current/bin/demo.exe` is the
/// shim target, `<scoop>/shims` holds the shim being inspected.
struct Fixture {
    home: PathBuf,
    scoop: PathBuf,
    target: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let base = common::base("shim_info", name);
        let home = base.join("home");
        let scoop = base.join("scoop");
        let current = scoop.join("apps").join("demo").join("current");
        let bin = current.join("bin");
        for dir in [&home, &bin, &scoop.join("shims")] {
            std::fs::create_dir_all(dir).expect("create fixture dir");
        }
        let target = bin.join("demo.exe");
        std::fs::write(&target, b"MZ").expect("write target");
        Fixture {
            home,
            scoop,
            target,
        }
    }

    fn shims(&self) -> PathBuf {
        self.scoop.join("shims")
    }

    /// Write `<name>.shim` with `text` and `<name>.exe` with `exe`.
    fn shim(&self, name: &str, text: &str, exe: &[u8]) {
        std::fs::write(self.shims().join(format!("{name}.shim")), text).expect("write .shim");
        std::fs::write(self.shims().join(format!("{name}.exe")), exe).expect("write .exe");
    }
}

/// Every upstream field is present, in upstream's order, with the target
/// unquoted and the environment lines keeping their `env:` prefixes.
#[test]
fn info_renders_upstream_property_list() {
    let fixture = Fixture::new("fields");
    fixture.shim(
        "demo",
        &format!(
            "path = \"{}\"\r\nargs = --flag\r\ncwd = sub\r\nelevate = false\r\n\
             env?:DEMO = yes\r\nenv!:FORCED = always\r\n",
            fixture.target.display()
        ),
        b"not a PE image",
    );

    let (code, out) = run(&["shim", "info", "demo"], &fixture.home, &fixture.scoop);
    assert_eq!(code, 0, "shim info should succeed:\n{out}");

    let line = |label: &str| {
        out.lines()
            .find(|l| l.starts_with(label) && l.contains(" : "))
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("no '{label}' line in:\n{out}"))
    };
    assert!(line("Name").ends_with("demo"), "{out}");
    assert!(line("Path").contains("demo.exe"), "{out}");
    assert!(line("Source").contains("demo"), "{out}");
    assert!(line("Type").contains("Application"), "{out}");
    assert!(line("Target").contains("demo.exe"), "{out}");
    assert!(line("Args").contains("--flag"), "{out}");
    assert!(line("Cwd").contains("sub"), "{out}");
    assert!(line("Elevate").contains("False"), "{out}");
    assert!(line("Env").contains("env?:DEMO = yes"), "{out}");
    assert!(line("IsGlobal").contains("False"), "{out}");
    assert!(line("IsHidden").contains("True"), "{out}");

    // These are the fields `-v` adds, so a plain `info` must not show them.
    assert!(!out.contains("Body"), "{out}");
    assert!(!out.contains("Features"), "{out}");
}

/// `-v` adds `Body`/`Features` between `Diagnostics` and `Alternatives`. A body
/// that declares no capabilities keeps `%~dp0`/`%ENV%` raw — the resolution
/// rule keys off the declaration, exactly as upstream's `Resolve-ShimValue`
/// does.
#[test]
fn info_verbose_adds_body_and_keeps_raw_values_without_features() {
    let fixture = Fixture::new("verbose");
    fixture.shim(
        "demo",
        &format!(
            "path = \"{}\"\r\nargs = --dir \"%~dp0\"\r\nenv:UNKNOWN = %HOK_TEST_NOT_SET%\r\n",
            fixture.target.display()
        ),
        b"not a PE image",
    );

    let (code, out) = run(
        &["shim", "info", "demo", "-v"],
        &fixture.home,
        &fixture.scoop,
    );
    assert_eq!(code, 0, "shim info -v should succeed:\n{out}");
    let body = out
        .lines()
        .find(|l| l.starts_with("Body"))
        .unwrap_or_else(|| panic!("no Body line:\n{out}"));
    assert!(body.contains("unknown (custom)"), "{out}");
    let features = out
        .lines()
        .find(|l| l.starts_with("Features"))
        .unwrap_or_else(|| panic!("no Features line:\n{out}"));
    assert!(features.contains("unknown"), "{out}");

    // The custom body declares no `dp0`/`expand`, so the values stay as
    // written — upstream's resolution block only runs for a declaring body.
    let args = out
        .lines()
        .find(|l| l.starts_with("Args"))
        .unwrap_or_else(|| panic!("no Args line:\n{out}"));
    assert!(args.contains("--dir \"%~dp0\""), "{out}");
    assert!(out.contains("env:UNKNOWN = %HOK_TEST_NOT_SET%"), "{out}");
}

/// Malformed `.shim` lines are diagnostics, not failures: the info still
/// renders and the offending line is named.
#[test]
fn info_reports_malformed_lines_as_diagnostics() {
    let fixture = Fixture::new("diagnostics");
    fixture.shim(
        "demo",
        &format!(
            "path = \"{}\"\r\nno equals here\r\n",
            fixture.target.display()
        ),
        b"not a PE image",
    );

    let (code, out) = run(&["shim", "info", "demo"], &fixture.home, &fixture.scoop);
    assert_eq!(code, 0, "shim info should still succeed:\n{out}");
    let diagnostics = out
        .lines()
        .find(|l| l.starts_with("Diagnostics"))
        .unwrap_or_else(|| panic!("no Diagnostics line:\n{out}"));
    assert!(diagnostics.contains("line 2: line has no key"), "{out}");
}
