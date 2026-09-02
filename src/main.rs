use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Install qemu-tui, its trusted helper, and the Omarchy launcher
    Install,
    /// Remove application files while preserving VM data
    Uninstall,
    /// Print dependency and virtualization diagnostics
    Doctor,
    /// Download and verify pinned Windows integration media
    DownloadDrivers,
    #[command(hide = true, name = "__helper-session")]
    HelperSession,
}

fn main() -> Result<()> {
    let command = Cli::parse().command;
    if unsafe { libc::geteuid() } == 0 && !matches!(&command, Some(Commands::HelperSession)) {
        anyhow::bail!("the root-owned helper only accepts authenticated helper sessions");
    }
    match command {
        Some(Commands::Install) => qemu_tui::install::install(),
        Some(Commands::Uninstall) => qemu_tui::install::uninstall(),
        Some(Commands::Doctor) => qemu_tui::install::doctor(),
        Some(Commands::DownloadDrivers) => {
            let store = qemu_tui::store::Store::discover()?;
            qemu_tui::ops::download_virtio_iso(&store)?;
            let winfsp = qemu_tui::ops::download_winfsp_msi(&store)?;
            println!("Verified and saved {}", winfsp.display());
            Ok(())
        }
        Some(Commands::HelperSession) => qemu_tui::helper::serve(),
        None => qemu_tui::ui::run(),
    }
}
