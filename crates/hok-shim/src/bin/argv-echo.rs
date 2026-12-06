//! Test probe: write the process arguments, one per line, to the file named
//! by `HOK_ARGV_ECHO_OUT`.
//!
//! The end-to-end tests point a `.shim` at this binary and compare the file
//! with the arguments they passed to the shim, character for character.
//! Arguments must not contain newlines (the format is deliberately line-based
//! so the test needs no JSON encoder/decoder).

use std::path::Path;
use std::{env, fs, process};

fn main() {
    let Some(out) = env::var_os("HOK_ARGV_ECHO_OUT") else {
        eprintln!("argv-echo: HOK_ARGV_ECHO_OUT is not set");
        process::exit(2);
    };
    let mut text = String::new();
    for arg in env::args_os().skip(1) {
        text.push_str(&arg.to_string_lossy());
        text.push('\n');
    }
    if let Err(err) = fs::write(&out, text) {
        eprintln!(
            "argv-echo: cannot write {}: {err}",
            Path::new(&out).display()
        );
        process::exit(3);
    }
}
