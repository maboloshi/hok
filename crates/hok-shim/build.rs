//! Build script for the shim binaries.
//!
//! Two jobs:
//!
//! 1. Redirect the compiler's CRT memory intrinsics to the shim's own
//!    implementations (named differently to avoid a duplicate-symbol clash).
//! 2. Embed a `VERSIONINFO` resource into the binary. The body version and the
//!    `Features:` list live there because that is where Scoop's `shim info -v`
//!    reads them from (`lib/shim.ps1` → `Get-ShimFeatures`): the capability
//!    list must describe what the body in hand actually implements, so a
//!    manually replaced shim cannot claim capabilities it lacks.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

/// Capabilities this shim body implements, in Scoop's vocabulary
/// (`supporting/shims/<arch>/version`, second line):
///
/// - `cwd` — the `cwd`/`workdir` field
/// - `env` — `env:`/`env?:` defaults
/// - `env-force` — `env!:` overrides
/// - `expand` — `%ENV%` expansion
/// - `dp0` — `%~dp0` expansion
/// - `elevate` — `elevate`/`runas`
///
/// Keep this list honest: adding a flag the body cannot honour makes
/// `shim info -v` lie and would also make Scoop's own reader resolve values
/// the shim does not.
const FEATURES: &str = "cwd env env-force expand dp0 elevate";

/// The shipped body and the resource `InternalName` it declares.
///
/// There is only one: GUI-subsystem shims are this image with the PE subsystem
/// flipped when written (upstream's `Set-PESubsystem`), so a second build would
/// only add a resource to keep in sync.
const VARIANT: &str = "hok-shim";

fn main() {
    // Our memcpy/memset/memcmp implementations (named differently to avoid
    // duplicate symbol conflict with CRT). /ALTERNATENAME redirects the
    // standard names to our implementations at link time.
    println!("cargo:rustc-link-arg=/ALTERNATENAME:memcpy=shim_memcpy");
    println!("cargo:rustc-link-arg=/ALTERNATENAME:memset=shim_memset");
    println!("cargo:rustc-link-arg=/ALTERNATENAME:memcmp=shim_memcmp");

    embed_version_info();
}

/// Compile the `VERSIONINFO` resource and hand the resulting `.res` file to the
/// linker for the binary only.
///
/// The resource compiler is discovered rather than assumed: `RC` wins when set,
/// then `rc.exe`, then `llvm-rc.exe`. Both accept the same `/fo <out> <in>`
/// command line, so either works. An MSVC toolchain — which any Windows build
/// of hok has — ships `rc.exe`, so this normally needs no configuration.
fn embed_version_info() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let template_path = manifest_dir.join("shim.rc.in");
    let template = fs::read_to_string(&template_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", template_path.display()));

    let compiler = find_resource_compiler().unwrap_or_else(|| {
        panic!(
            "no resource compiler found for the shim VERSIONINFO.\n\
             \n\
             hok-shim's `Features:` declaration lives in a PE VERSIONINFO resource, which\n\
             needs `rc.exe` (MSVC) or `llvm-rc.exe` on PATH when building. Install the\n\
             Windows SDK build tools, or point `RC` at a resource compiler:\n\
             \n    $env:RC = '<path>\\rc.exe'\n    cargo build -p hok-shim\n"
        )
    });

    let rc_text = template
        .replace("@VERSION@", &version)
        .replace("@VERSION_COMMA@", &version_commas(&version))
        .replace("@FEATURES@", FEATURES)
        .replace("@INTERNAL_NAME@", VARIANT)
        .replace("@ORIGINAL_FILENAME@", &format!("{VARIANT}.exe"));
    let rc_path = out_dir.join(format!("{VARIANT}.rc"));
    let res_path = out_dir.join(format!("{VARIANT}.res"));
    fs::write(&rc_path, rc_text).expect("write generated .rc");

    let output = Command::new(&compiler)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", compiler.display()));
    if !output.status.success() {
        panic!(
            "{} failed with {} while compiling {}\n{}",
            compiler.display(),
            output.status,
            rc_path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    println!("cargo:rustc-link-arg-bin={VARIANT}={}", res_path.display());

    println!("cargo:rerun-if-changed={}", template_path.display());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RC");
}

/// `0.3.0` → `0,3,0,0`: the `.rc` grammar wants four comma-separated integers.
fn version_commas(version: &str) -> String {
    let mut parts = version
        .split('.')
        .map(|part| {
            part.parse::<u32>()
                .unwrap_or_else(|_| panic!("CARGO_PKG_VERSION '{version}' is not numeric"))
        })
        .collect::<Vec<_>>();
    parts.truncate(4);
    while parts.len() < 4 {
        parts.push(0);
    }
    parts
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Locate a resource compiler: `RC`, then `rc.exe`, then `llvm-rc.exe`.
fn find_resource_compiler() -> Option<PathBuf> {
    if let Some(rc) = env::var_os("RC") {
        let path = PathBuf::from(rc);
        if path.is_file() {
            return Some(path);
        }
    }
    for name in ["rc.exe", "llvm-rc.exe"] {
        if let Some(found) = find_in_path(name) {
            return Some(found);
        }
    }
    None
}

/// Look up an executable by name in `PATH`, without spawning a shell.
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    let mut dirs: Vec<PathBuf> = env::split_paths(&path).collect();
    dirs.dedup();
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .map(|found| {
            // Keep the absolute form so a later CWD change cannot break it.
            fs::canonicalize(&found).unwrap_or(found)
        })
}
