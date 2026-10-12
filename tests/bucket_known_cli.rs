//! `hok bucket known` and `hok bucket list -k` are two spellings of one query.
//!
//! They are separate entry points only because upstream spells the query
//! `scoop bucket known` while hok's `list` grew a `-k` flag; the rendering is
//! shared (`render_known`), so the two commands must print the same known-bucket
//! table — name and repository, with the header and the dashed rule. This pins
//! that, because the two sides drifted once already (bare names vs. table).

mod common;

use std::path::{Path, PathBuf};

use common::{hok, isolate, text};

/// An isolated, empty installation: known buckets come from the built-in asset,
/// so nothing has to be cloned for either listing.
fn run(args: &[&str], home: &Path, scoop: &Path) -> String {
    let mut cmd = hok();
    cmd.args(args)
        .args(["--lang", "en", "--no-color"])
        .env("SCOOP", scoop)
        .env("SCOOP_GLOBAL", scoop.join("global"))
        .env("SCOOP_CACHE", scoop.join("cache"));
    isolate(&mut cmd, home);
    let (code, out) = text(cmd.output().expect("run hok"));
    assert_eq!(code, 0, "`{}` should succeed:\n{out}", args.join(" "));
    out
}

struct Fixture {
    home: PathBuf,
    scoop: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let base = common::base("bucket_known", name);
        let fixture = Fixture {
            home: base.join("home"),
            scoop: base.join("scoop"),
        };
        for dir in [&fixture.home, &fixture.scoop] {
            std::fs::create_dir_all(dir).expect("create fixture dir");
        }
        fixture
    }
}

/// The two known-bucket listings are byte-identical, table included.
#[test]
fn known_and_list_known_render_the_same_table() {
    let fixture = Fixture::new("same_table");

    let known = run(&["bucket", "known"], &fixture.home, &fixture.scoop);
    let listed = run(&["bucket", "list", "-k"], &fixture.home, &fixture.scoop);

    assert_eq!(
        known, listed,
        "`bucket known` and `bucket list -k` must render identically"
    );
    assert!(known.contains("Known buckets"), "header missing:\n{known}");
    assert!(
        known.contains("Repository"),
        "repo column missing:\n{known}"
    );
    assert!(
        known.contains("https://github.com/ScoopInstaller/Main"),
        "the repository URL is missing:\n{known}"
    );
}
