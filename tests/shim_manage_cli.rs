//! `hok shim update` refreshes the native stubs from the embedded body, and
//! `hok shim alter` swaps the active provider among a shim's alternatives.
//!
//! The fixture writes the shim files directly: `hok shim add` would persist the
//! shims directory to the user's `PATH`, which a throwaway test must not touch.

mod common;

use std::path::{Path, PathBuf};
use std::process::Stdio;

use common::{hok, isolate, text};

fn command(home: &Path, scoop: &Path, args: &[&str]) -> std::process::Command {
    let mut cmd = hok();
    cmd.args(args)
        .args(["--lang", "en", "--no-color"])
        .env("SCOOP", scoop)
        .env("SCOOP_GLOBAL", scoop.join("global"))
        .env("SCOOP_CACHE", scoop.join("cache"));
    isolate(&mut cmd, home);
    cmd
}

fn run(home: &Path, scoop: &Path, args: &[&str]) -> (i32, String) {
    text(command(home, scoop, args).output().expect("run hok"))
}

struct Fixture {
    home: PathBuf,
    scoop: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let base = common::base("shim_manage", name);
        let home = base.join("home");
        let scoop = base.join("scoop");
        for dir in [&home, &scoop.join("shims")] {
            std::fs::create_dir_all(dir).expect("create fixture dir");
        }
        Fixture { home, scoop }
    }

    fn shims(&self) -> PathBuf {
        self.scoop.join("shims")
    }
}

/// `update` replaces a stale stub with the embedded body.
#[test]
fn update_refreshes_a_stale_stub() {
    let fixture = Fixture::new("update");
    let shims = fixture.shims();
    std::fs::write(
        shims.join("demo.shim"),
        "path = \"C:\\\\stale\\\\demo.exe\"\r\n",
    )
    .expect("write .shim");
    std::fs::write(shims.join("demo.exe"), b"stale stub").expect("write stub");

    let (code, out) = run(&fixture.home, &fixture.scoop, &["shim", "update"]);
    assert_eq!(code, 0, "shim update should succeed:\n{out}");
    assert!(out.contains("Done."), "{out}");
    let refreshed = std::fs::metadata(shims.join("demo.exe")).expect("stub exists");
    assert!(
        refreshed.len() > 4096,
        "the stub should be the embedded shim, not the stale bytes"
    );
}

/// A missing shim name is simply not refreshed (upstream filters the list).
#[test]
fn update_with_unknown_name_is_a_no_op() {
    let fixture = Fixture::new("update_unknown");
    let shims = fixture.shims();
    std::fs::write(
        shims.join("demo.shim"),
        "path = \"C:\\\\missing\\\\demo.exe\"\r\n",
    )
    .expect("write .shim");
    std::fs::write(shims.join("demo.exe"), b"stale stub").expect("write stub");

    let (code, out) = run(&fixture.home, &fixture.scoop, &["shim", "update", "other"]);
    assert_eq!(code, 0, "shim update should succeed:\n{out}");
    assert_eq!(
        std::fs::read(shims.join("demo.exe")).unwrap(),
        b"stale stub"
    );
}

/// `alter` swaps `demo.shim` with the `demo.shim.otherapp` backup once a choice
/// is made; the previous provider is kept as `demo.shim.appa`.
#[test]
fn alter_switches_the_active_provider() {
    let fixture = Fixture::new("alter");
    let shims = fixture.shims();
    std::fs::write(
        shims.join("demo.shim"),
        "path = \"C:\\apps\\appa\\current\\demo.exe\"\r\n",
    )
    .expect("write .shim");
    std::fs::write(
        shims.join("demo.shim.otherapp"),
        "path = \"C:\\apps\\otherapp\\current\\demo.exe\"\r\n",
    )
    .expect("write alternative");
    std::fs::write(shims.join("demo.exe"), b"stub").expect("write stub");

    // `1` selects the second listed alternative (`otherapp`).
    let stdin_file = fixture.home.join("choice.txt");
    std::fs::write(&stdin_file, "1\n").expect("write choice");
    let stdin = std::fs::File::open(&stdin_file).expect("open choice");
    let (code, out) = text(
        command(&fixture.home, &fixture.scoop, &["shim", "alter", "demo"])
            .stdin(Stdio::from(stdin))
            .output()
            .expect("run hok"),
    );
    assert_eq!(code, 0, "shim alter should succeed:\n{out}");
    assert!(out.contains("Done."), "{out}");

    let active = std::fs::read_to_string(shims.join("demo.shim")).expect("read active");
    assert!(active.contains("otherapp"), "{active}");
    let previous = std::fs::read_to_string(shims.join("demo.shim.appa")).expect("read previous");
    assert!(previous.contains("appa"), "{previous}");
}

/// Without a shim that has alternatives, `alter` exits 2 with upstream's
/// message rather than prompting.
#[test]
fn alter_without_alternatives_exits_2() {
    let fixture = Fixture::new("alter_none");
    let shims = fixture.shims();
    std::fs::write(
        shims.join("demo.shim"),
        "path = \"C:\\\\x\\\\demo.exe\"\r\n",
    )
    .expect("write .shim");
    std::fs::write(shims.join("demo.exe"), b"stub").expect("write stub");

    let (code, out) = run(&fixture.home, &fixture.scoop, &["shim", "alter", "demo"]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("No alternatives of demo found."), "{out}");
}

/// An unknown shim name exits 3, like upstream's "not found" path.
#[test]
fn alter_unknown_shim_exits_3() {
    let fixture = Fixture::new("alter_unknown");
    let (code, out) = run(&fixture.home, &fixture.scoop, &["shim", "alter", "ghost"]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("shim not found"), "{out}");
}

/// Non-interactive input (no answer) leaves the shim alone and fails loudly
/// instead of silently picking the current provider.
#[test]
fn alter_without_input_fails() {
    let fixture = Fixture::new("alter_eof");
    let shims = fixture.shims();
    std::fs::write(
        shims.join("demo.shim"),
        "path = \"C:\\apps\\appa\\current\\demo.exe\"\r\n",
    )
    .expect("write .shim");
    std::fs::write(shims.join("demo.shim.otherapp"), "path = \"x\"\r\n").expect("write alt");
    std::fs::write(shims.join("demo.exe"), b"stub").expect("write stub");

    let (code, out) = text(
        command(&fixture.home, &fixture.scoop, &["shim", "alter", "demo"])
            .stdin(Stdio::null())
            .output()
            .expect("run hok"),
    );
    assert_ne!(code, 0, "{out}");
    // The shim is untouched.
    assert!(
        std::fs::read_to_string(shims.join("demo.shim"))
            .unwrap()
            .contains("appa")
    );
}

// ─── shim template package (`config shim`) ─────────────────────────────────

/// Install a package directory that provides `shim.exe`, copying the hok binary
/// itself: any same-architecture PE is accepted as a template.
fn install_template_package(fixture: &Fixture, source: &str) -> PathBuf {
    let template = fixture
        .scoop
        .join("apps")
        .join(source)
        .join("current")
        .join("shim.exe");
    std::fs::create_dir_all(template.parent().expect("template parent"))
        .expect("create template dir");
    std::fs::copy(env!("CARGO_BIN_EXE_hok"), &template).expect("copy template");
    template
}

/// `config shim <pkg>` refreshes every shim immediately (upstream
/// `Complete-ConfigChange` → `Update-ShimInstance`).
#[test]
fn config_set_shim_refreshes_existing_shims() {
    let fixture = Fixture::new("config_shim");
    let shims = fixture.shims();
    std::fs::write(
        shims.join("demo.shim"),
        "path = \"C:\\\\x\\\\demo.exe\"\r\n",
    )
    .expect("write .shim");
    std::fs::write(shims.join("demo.exe"), b"stale stub").expect("write stub");
    let template = install_template_package(&fixture, "tpl");

    let (code, out) = run(&fixture.home, &fixture.scoop, &["config", "shim", "tpl"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("set to 'tpl'"),
        "the setting is acknowledged:\n{out}"
    );
    assert_eq!(
        std::fs::read(shims.join("demo.exe")).unwrap(),
        std::fs::read(&template).unwrap(),
        "the configured template body replaces the stub"
    );
}

/// `shim_auto_refresh = false` defers the refresh to `hok shim update`.
#[test]
fn config_set_shim_respects_auto_refresh_off() {
    let fixture = Fixture::new("config_shim_off");
    let shims = fixture.shims();
    std::fs::write(
        shims.join("demo.shim"),
        "path = \"C:\\\\x\\\\demo.exe\"\r\n",
    )
    .expect("write .shim");
    std::fs::write(shims.join("demo.exe"), b"stale stub").expect("write stub");
    install_template_package(&fixture, "tpl");

    let (code, out) = run(
        &fixture.home,
        &fixture.scoop,
        &["config", "shim_auto_refresh", "false"],
    );
    assert_eq!(code, 0, "{out}");
    let (code, out) = run(&fixture.home, &fixture.scoop, &["config", "shim", "tpl"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("Run 'hok shim update'"),
        "the user is told how to apply it:\n{out}"
    );
    assert_eq!(
        std::fs::read(shims.join("demo.exe")).unwrap(),
        b"stale stub",
        "no refresh when auto refresh is off"
    );
}

/// A configured package that is not installed falls back with upstream's
/// warning instead of failing the `config set`.
#[test]
fn config_set_unknown_shim_warns_and_falls_back() {
    let fixture = Fixture::new("config_shim_unknown");
    let (code, out) = run(&fixture.home, &fixture.scoop, &["config", "shim", "ghost"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("'ghost' is not installed"), "{out}");
}
