//! `wv update` and the TUI's `/update` on an install this build did not
//! publish itself. Weave ships through Nix: there is no portable update
//! channel to fetch from, so the surfaces print the owner's instruction and
//! change nothing. A release install keeps the staged flow in `self_update`.

use pa_core::update::install::{self, install_root_of};
use pa_core::update::version::UpdateChannel;

/// The package manager owns this update; nothing was attempted.
const SELF_UPDATE_NOT_ATTEMPTED_EXIT_CODE: i32 = 75;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateOptions {
    /// `--check`: report without installing.
    pub check: bool,
    /// `--nightly` / `--stable`: the requested channel.
    pub channel: Option<UpdateChannel>,
}

/// The instruction for a binary no package manager claims: there is no
/// portable release channel to update from.
pub const NOT_PUBLISHED_MESSAGE: &str = "This build was not published by a package manager, and Weave has no portable update channel. Install Weave through Nix: on this fleet, run `cd /config && just update-weave`, then rebuild. Self-update and rollback are disabled.";

/// Report the owner's instruction, or the running install for `--check`.
/// Returns the process exit code.
pub fn run(options: &UpdateOptions) -> i32 {
    if let Some(message) = pa_core::update::managed::self_update_refusal() {
        println!("{message}");
        return SELF_UPDATE_NOT_ATTEMPTED_EXIT_CODE;
    }
    if !options.check {
        println!("{NOT_PUBLISHED_MESSAGE}");
        return SELF_UPDATE_NOT_ATTEMPTED_EXIT_CODE;
    }
    // `--check` stays read-only and offline: report the install this build
    // belongs to, never a remote manifest.
    let Ok(executable) = std::env::current_exe() else {
        eprintln!("Error: could not resolve the running executable.");
        return 1;
    };
    let Some(root) = install_root_of(&executable) else {
        println!("{NOT_PUBLISHED_MESSAGE}");
        return SELF_UPDATE_NOT_ATTEMPTED_EXIT_CODE;
    };
    let installed = match install::read_installation(&root, install::CURRENT_LAUNCHER) {
        Ok(installed) => installed,
        Err(error) => {
            eprintln!("Error: {error:#}");
            return 1;
        }
    };
    println!("Running:  {}", installed.version());
    println!("Channel:  {}", installed_channel(&root));
    println!("Source:   {}", installed.base_url);
    println!("Run `wv update` to follow that source.");
    0
}

/// The local operations (`--rollback`, `--archive`) against a prefix this
/// build did not publish: the same refusal, because the tree belongs to a
/// package manager now.
pub fn run_local(_prefix: &std::path::Path, _archive: Option<&std::path::Path>) -> i32 {
    println!("{NOT_PUBLISHED_MESSAGE}");
    SELF_UPDATE_NOT_ATTEMPTED_EXIT_CODE
}

fn installed_channel(root: &std::path::Path) -> &'static str {
    match pa_core::update::installer::installed_channel(root) {
        Some(channel) => channel,
        None => "stable",
    }
}
