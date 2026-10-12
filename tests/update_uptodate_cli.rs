//! The "everything is already current" report of `hok update` / `hok upgrade`.
//!
//! Two shapes, one per kind of query — the split upstream makes in
//! `libexec/scoop-update.ps1:454-457`: a query that names apps prints one
//! `app: version (latest version)` line per app and then the hint, while a
//! wildcard query (`*`, `--all`, or a bare `upgrade`) prints the hint alone.
//! Naming every app in the wildcard case would print the whole installation
//! above a line that says there is nothing to do.

mod common;

use std::path::PathBuf;

use common::{hok, isolate, text};

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let base = common::base("update_uptodate", name);
        let fixture = Fixture {
            root: base.join("scoop"),
            home: base.join("home"),
            base,
        };
        for dir in [&fixture.root, &fixture.home] {
            std::fs::create_dir_all(dir).expect("create fixture dir");
        }
        fixture
    }

    /// A bucket manifest plus a matching installed version: the app is current,
    /// so the run reports "up to date" instead of upgrading.
    fn install_current(&self, name: &str, version: &str) {
        let manifest = format!(
            r#"{{"version":"{version}","homepage":"https://example.com","license":"MIT"}}"#
        );

        let bucket = self.root.join("buckets").join("main").join("bucket");
        std::fs::create_dir_all(&bucket).expect("create bucket dir");
        std::fs::write(bucket.join(format!("{name}.json")), &manifest)
            .expect("write bucket manifest");

        let current = self.root.join("apps").join(name).join("current");
        std::fs::create_dir_all(&current).expect("create current dir");
        std::fs::write(current.join("scoop-manifest.json"), &manifest)
            .expect("write installed manifest");
        std::fs::write(
            current.join("scoop-install.json"),
            r#"{"architecture":"64bit","bucket":"main","hold":false}"#,
        )
        .expect("write install info");
    }

    fn run(&self, args: &[&str]) -> (i32, String) {
        let mut cmd = hok();
        cmd.args(args)
            .args(["--lang", "en", "--no-color"])
            .current_dir(&self.base)
            .env("SCOOP", &self.root)
            .env("SCOOP_GLOBAL", self.root.join("global"))
            .env("SCOOP_CACHE", self.root.join("cache"));
        isolate(&mut cmd, &self.home);
        text(cmd.output().expect("run hok"))
    }
}

/// A named query names the app it found current, then closes with the hint.
#[test]
fn a_named_query_names_the_current_app() {
    let fixture = Fixture::new("named");
    fixture.install_current("myapp", "1.0.0");

    let (code, out) = fixture.run(&["update", "myapp", "-y"]);
    assert_eq!(code, 0, "update myapp should succeed:\n{out}");
    assert!(
        out.contains("myapp: 1.0.0 (latest version)"),
        "a named query must name the current app:\n{out}"
    );
    assert!(
        out.contains("Latest versions for all apps are installed"),
        "the summary must be printed:\n{out}"
    );
}

/// Every wildcard spelling skips the roll-call: `hok upgrade`, `--all` and an
/// explicit `*` all mean the whole installation.
#[test]
fn a_wildcard_query_skips_the_roll_call() {
    let fixture = Fixture::new("wildcard");
    fixture.install_current("myapp", "1.0.0");
    fixture.install_current("otherapp", "2.0.0");

    for args in [
        vec!["upgrade", "-y"],
        vec!["upgrade", "--all", "-y"],
        vec!["update", "*", "-y"],
    ] {
        let (code, out) = fixture.run(&args);
        assert_eq!(code, 0, "`{}` should succeed:\n{out}", args.join(" "));
        assert!(
            out.contains("Latest versions for all apps are installed"),
            "`{}` must print the summary:\n{out}",
            args.join(" ")
        );
        assert!(
            !out.contains("(latest version)"),
            "`{}` must not roll-call the apps:\n{out}",
            args.join(" ")
        );
    }
}
