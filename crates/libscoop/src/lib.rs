//! This crate aims to provide a full-featured, practical, and efficient Rust
//! reimplementation of [Scoop], the Windows command-line installer. It is a
//! library crate providing the core functionality of interacting with Scoop,
//! and is not intended to be used directly by end users. Developers who wish
//! to implement a Scoop frontend or make use of Scoop's functionality in their
//! own applications may use this crate. For end users, they may take a glance
//! at [Hok], a reference implementation built on top of this crate, which
//! provides a command-line interface similar to Scoop.
//!
//! # Overview
//!
//! The primary type in this crate is a [`Session`], which is an entry point to
//! this crate. A session instance is basically a handle to the global state of
//! libscoop. Most of the functions exposed by this crate take a session as
//! their first argument.
//!
//! # Output architecture
//!
//! Library code never writes to stdout/stderr directly — all user-facing
//! output is routed to the frontend through one of two channels owned by the
//! [`Session`]:
//!
//! - **Structured output sink** (synchronous): operations emit [`Output`][1]
//!   requests via [`Session::output`]; a frontend injects a sink with
//!   [`Session::set_output`] and renders each request in its own UI layer.
//!   Without a sink, output is silently dropped. Used for progress messages,
//!   warnings and errors emitted directly by operations (e.g. `auto_pr`,
//!   cache/cleanup failure reports).
//! - **Event bus** (asynchronous): operations send [`Event`] variants
//!   through the event bus; a frontend runs an event loop (see
//!   `hok::eventloop`) to render progress bars, prompts, and sub-step status.
//!   Used for long-running flows such as install/update/uninstall.
//!
//! The hok CLI bridges both channels: it injects a sink mapping
//! [`Output`][1] to its renderer (`src/output.rs`) and runs the event loop
//! for sync operations.
//!
//! [1]: crate::output::Output
//!
//! ## Examples
//!
//! Initialize a Scoop session, get the configuration associated with the
//! session, and print the root path of Scoop to stdout:
//!
//! ```rust
//! use libscoop::Session;
//! let session = Session::new();
//! let config = session.config();
//! println!("{}", config.root_path().display());
//! ```
//!
//! [Scoop]: https://scoop.sh/
//! [Hok]: https://github.com/chawyehsu/hok
#[macro_use]
extern crate serde;

pub mod alias;
pub mod bucket;
pub mod cache;
pub mod config;
mod constant;
mod env;
mod error;
mod event;
mod handler;
mod internal;
pub mod network;
pub mod output;
pub mod package;
mod permission;
mod persist;
mod psmodule;
mod session;
mod shim;
mod shortcut;
#[cfg(test)]
mod test_utils;

// The side effects a `config set` has beyond the file write (upstream
// `Complete-ConfigChange`: the isolated-PATH migration and `Set-ScoopDB`).
pub use env::complete_config_change;
pub use error::Error;
pub use event::Event;
pub use event::PackageStepKind;
pub use handler::EventHandler;
pub use internal::arch::Arch;
pub use internal::compare_versions;
pub use package::manifest::{Checkver, Manifest, parse_file};
pub use package::{QueryOption, SyncOption};
pub use session::Session;
pub use shim::{
    AlterOutcome, BodyInfo, ShimDetails, ShimFile, ShimInfo, UpdateReport, add_custom, alter_shim,
    list_shim_info, read_shim_file, refresh_all_shims, remove_by_name, shim_details, shim_file,
    shim_info, update_shims,
};

/// Public filesystem helpers (thin facade over [`internal::fs`]).
pub mod fs {
    pub use crate::internal::fs::{read_to_string, write, write_json};
}

/// Public OS / process helpers (thin facade over [`internal::os`]).
pub mod os {
    pub use crate::internal::os::{is_program_available, open_file, open_url, run_program};
    pub use crate::internal::string::encode_wide;
}

/// Public string helpers (thin facade over [`internal::string`]).
pub mod string {
    pub use crate::internal::string::{glob_to_regex, matches_any_glob};
}

/// Public URL helpers (thin facade over [`internal::url`]).
///
/// Pure string functions for extracting filenames, decoding percent-encoding,
/// and detecting GitHub / SourceForge URLs.
pub mod url {
    pub use crate::internal::url::{
        basename, decoded, github_owner_repo, remote_filename, strip_url_query, url_filename,
        url_remote_filename,
    };
}

/// Public hash helpers (thin facade over [`internal::hash`]).
///
/// MD5 / SHA1 / SHA256 / SHA512 computation via [`ChecksumBuilder`] / [`Checksum`].
pub mod hash {
    pub use crate::internal::hash::{Checksum, ChecksumBuilder, format_hash_value};
}
