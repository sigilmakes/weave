//! The composition root's `/update` runner. A Nix-owned or Homebrew-managed
//! install reports its owner; a managed release install reuses the CLI's
//! activation transaction; anything else has no update channel to fetch from.
//! Nothing here reaches the network on its own.

use pa_core::update::homebrew;

#[derive(Clone, Default)]
pub struct ClientUpdate;

impl pa_tui::update_command::UpdateCommands for ClientUpdate {
    fn run_update(&self) -> pa_tui::update_command::UpdateRunFuture {
        Box::pin(async {
            if let Some(message) = pa_core::update::managed::self_update_refusal() {
                return Err(message.to_string());
            }
            if let Some(kind) = std::env::current_exe()
                .ok()
                .as_deref()
                .and_then(homebrew::managed_kind)
            {
                return Err(homebrew::upgrade_instruction(kind));
            }
            let executable = std::env::current_exe().map_err(|error| error.to_string())?;
            if let Some(root) = pa_core::update::install::install_root_of(&executable) {
                // Reuse the CLI's managed activation/restart transaction.
                // Capturing the child keeps its progress off the live frame.
                let output = tokio::process::Command::new(executable)
                    .arg("update")
                    .env(
                        crate::public_command::SELF_UPDATE_INTERACTIVE_CHILD_ENV,
                        "1",
                    )
                    .stdin(std::process::Stdio::null())
                    .output()
                    .await
                    .map_err(|error| format!("could not start the update: {error}"))?;
                if !output.status.success() && output.status.code() != Some(75) {
                    return Err(format!(
                        "{}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
                return pa_core::update::install::read_installation(
                    &root,
                    pa_core::update::install::CURRENT_LAUNCHER,
                )
                .map(|installed| installed.version().to_string())
                .map_err(|error| error.to_string());
            }
            Err(crate::installer_update::NOT_PUBLISHED_MESSAGE.to_string())
        })
    }
}
