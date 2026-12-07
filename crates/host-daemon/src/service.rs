//! OS-level background service manifests & installers enabling lock-screen unattended login
//! on macOS (`LaunchDaemon` + `LoginWindow`/`Aqua` `LaunchAgent`) and Windows (`Windows Service`
//! running as `LocalSystem` with `Winlogon` desktop access).

use std::path::Path;

/// Generates the macOS system-wide LaunchDaemon plist (runs as root at boot, maintains network).
pub fn macos_launch_daemon_plist(binary_path: &Path) -> String {
    let bin = binary_path.display();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.velodesk.daemon</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>run-supervisor</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>/Library/Logs/VeloDesk/daemon.log</string>
    <key>StandardErrorPath</key>
    <string>/Library/Logs/VeloDesk/daemon.err.log</string>
</dict>
</plist>
"#
    )
}

/// Generates the macOS LoginWindow LaunchAgent plist (captures pre-login / lock screen).
pub fn macos_loginwindow_agent_plist(binary_path: &Path) -> String {
    let bin = binary_path.display();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.velodesk.agent.loginwindow</string>
    <key>LimitLoadToSessionType</key>
    <string>LoginWindow</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>run-worker</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
</dict>
</plist>
"#
    )
}

/// Generates the macOS Aqua LaunchAgent plist (captures active logged-in user desktop).
pub fn macos_aqua_agent_plist(binary_path: &Path) -> String {
    let bin = binary_path.display();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.velodesk.agent.aqua</string>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>run-worker</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
</dict>
</plist>
"#
    )
}

/// Installs the VeloDesk background lock-screen system service on the current OS (requires root/Admin).
pub fn install_system_service(binary_path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        std::fs::create_dir_all("/Library/Logs/VeloDesk")?;
        let daemon_plist = "/Library/LaunchDaemons/com.velodesk.daemon.plist";
        let login_plist = "/Library/LaunchAgents/com.velodesk.agent.loginwindow.plist";
        let aqua_plist = "/Library/LaunchAgents/com.velodesk.agent.aqua.plist";

        std::fs::write(daemon_plist, macos_launch_daemon_plist(binary_path))?;
        std::fs::write(login_plist, macos_loginwindow_agent_plist(binary_path))?;
        std::fs::write(aqua_plist, macos_aqua_agent_plist(binary_path))?;

        let _ = Command::new("launchctl")
            .args(["bootstrap", "system", daemon_plist])
            .status();
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        use std::process::Command;
        let bin_arg = format!("binPath= \"\"{}\" run-supervisor\"", binary_path.display());
        let status = Command::new("sc.exe")
            .args([
                "create",
                "VeloDeskService",
                &bin_arg,
                "start=",
                "auto",
                "obj=",
                "LocalSystem",
                "DisplayName=",
                "VeloDesk Remote Desktop Service",
            ])
            .status()?;
        if !status.success() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "sc.exe create failed (run installer as Administrator)",
            ));
        }
        let _ = Command::new("sc.exe")
            .args([
                "failure",
                "VeloDeskService",
                "reset=",
                "86400",
                "actions=",
                "restart/1000/restart/1000/restart/1000",
            ])
            .status();
        let _ = Command::new("sc.exe")
            .args(["start", "VeloDeskService"])
            .status();
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = binary_path;
        Ok(())
    }
}

/// Cleanly stops and removes the VeloDesk system service.
pub fn uninstall_system_service() -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        let _ = Command::new("launchctl")
            .args(["bootout", "system/com.velodesk.daemon"])
            .status();
        let _ = std::fs::remove_file("/Library/LaunchDaemons/com.velodesk.daemon.plist");
        let _ = std::fs::remove_file("/Library/LaunchAgents/com.velodesk.agent.loginwindow.plist");
        let _ = std::fs::remove_file("/Library/LaunchAgents/com.velodesk.agent.aqua.plist");
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        use std::process::Command;
        let _ = Command::new("sc.exe")
            .args(["stop", "VeloDeskService"])
            .status();
        let _ = Command::new("sc.exe")
            .args(["delete", "VeloDeskService"])
            .status();
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Ok(())
    }
}
