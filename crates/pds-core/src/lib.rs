//! Sync engine and helpers shared by the command line tool and the GUI.
//!
//! Nothing here talks to Proton directly: every Drive operation goes through
//! Proton's official `proton-drive` command line program, which also owns the
//! login session (kept in the system keyring). Which items changed on Drive
//! is read, if the settings say so, by a second program that only reads
//! (see [`events`]).

pub mod cli;
pub mod config;
pub mod desktop;
pub mod engine;
pub mod events;
pub mod file_status;
pub mod history;
pub mod known;
pub mod links;
pub mod notify;
pub mod paths;
pub mod recent;
pub mod shown;
pub mod storage;
pub mod systemd;
pub mod trash;
pub mod util;
pub mod verdict;
pub mod watch;

pub use pds_status as status;

pub const APP_ID: &str = "io.github.solosaftis.ProtonDriveSync";
pub const APP_NAME: &str = "Proton Drive Sync";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
