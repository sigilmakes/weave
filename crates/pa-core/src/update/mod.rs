//! The update flow's client-side support (spec §4 coordinator `Planning`
//! through `Staged`): release-manifest fetch, semver/channel policy, the
//! managed install-root layout, and candidate staging. The coordinator
//! driver lives in pa-cli; everything here is the mechanism it drives, kept
//! daemon-free so pa-core stays the shared client/service layer. The
//! `installer` module answers only where a portable install lives: the
//! payload path and its `share/weave/.weave-install` marker, so the update
//! surfaces can name the install's owner. The `homebrew` detector lets the
//! CLI and TUI refuse a package-manager install before any planning.

pub mod download;
pub mod homebrew;
pub mod install;
pub mod installer;
pub mod managed;
pub mod release;
pub mod version;
