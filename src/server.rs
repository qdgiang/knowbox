use std::io::Write;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Start Explorer now and on subsequent boots.
    Enable,
    /// Stop Explorer now and disable automatic startup.
    Disable,
    /// Show whether Explorer is enabled, its running state and local address.
    Status,
}

pub(crate) fn run(action: Action, out: &mut impl Write) -> Result<()> {
    ensure!(
        cfg!(target_os = "linux"),
        "persistent Explorer requires Linux with a systemd user service; use 'knowbox serve' on this platform"
    );
    let args: &[&str] = match action {
        Action::Enable => &["enable", "--now"],
        Action::Disable => &["disable", "--now"],
        Action::Status => &[
            "show",
            "--property=LoadState,UnitFileState,ActiveState,SubState,StatusText",
        ],
    };
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .arg("knowbox-explorer.service")
        .status()
        .context("running systemctl for the Explorer user service")?;
    ensure!(
        status.success(),
        "systemctl returned {status} for knowbox-explorer.service; see the knowbox-server persistent service setup"
    );
    match action {
        Action::Enable => writeln!(
            out,
            "Explorer enabled. Run 'knowbox server status' for the address."
        )?,
        Action::Disable => writeln!(out, "Explorer disabled.")?,
        Action::Status => {}
    }
    Ok(())
}
