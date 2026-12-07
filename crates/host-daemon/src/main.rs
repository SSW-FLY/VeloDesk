use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tokio::sync::watch;
use tracing::info;
use velodesk_host::{
    generate_temp_password, install_system_service, run_host_supervisor, uninstall_system_service,
    HostConfig, LiveHostSettings,
};

#[derive(Parser)]
#[command(name = "velodesk-host", about = "VeloDesk Unattended Host Daemon & Service Installer")]
struct Cli {
    /// Custom path to host.json config file.
    #[arg(long)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Runs the persistent host supervisor (connects to signaling & streams desktop).
    RunSupervisor {
        #[arg(long)]
        signaling_url: Option<String>,
        #[arg(long)]
        synthetic_fallback: bool,
    },
    /// Runs desktop capture worker process (launched by macOS LoginWindow/Aqua LaunchAgent).
    RunWorker,
    /// Installs OS-level lock-screen service (macOS LaunchDaemon / Windows LocalSystem Service).
    InstallService,
    /// Removes OS-level lock-screen service cleanly.
    UninstallService,
    /// Sets or updates the local unattended permanent security password.
    SetPassword { password: String },
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    let cfg_path = cli.config.unwrap_or_else(HostConfig::default_config_path);

    match cli.command {
        Commands::InstallService => {
            let exe = std::env::current_exe()?;
            install_system_service(&exe)?;
            info!(exe = %exe.display(), "VeloDesk lock-screen system service installed");
        }
        Commands::UninstallService => {
            uninstall_system_service()?;
            info!("VeloDesk system service uninstalled");
        }
        Commands::SetPassword { password } => {
            let mut cfg = HostConfig::load_or_init(&cfg_path)?;
            cfg.set_permanent_password(&password);
            cfg.save(&cfg_path)?;
            info!("Permanent unattended password updated (stored salted & hashed locally)");
        }
        Commands::RunWorker => {
            info!("VeloDesk session worker initialized for active display session");
            let cfg = HostConfig::load_or_init(&cfg_path)?;
            let temp_pw = generate_temp_password();
            let (_tx, rx) = watch::channel(LiveHostSettings {
                cfg,
                temp_password: temp_pw,
            });
            run_host_supervisor(rx, cfg_path, None, false).await;
        }
        Commands::RunSupervisor {
            signaling_url,
            synthetic_fallback,
        } => {
            let mut cfg = HostConfig::load_or_init(&cfg_path)?;
            if let Some(url) = signaling_url {
                cfg.signaling_url = url;
            }
            let temp_pw = generate_temp_password();
            info!(temp_password = %temp_pw, signaling = %cfg.signaling_url, "Starting VeloDesk Host Supervisor");
            let (_tx, rx) = watch::channel(LiveHostSettings {
                cfg,
                temp_password: temp_pw,
            });
            run_host_supervisor(rx, cfg_path, None, synthetic_fallback).await;
        }
    }

    Ok(())
}
