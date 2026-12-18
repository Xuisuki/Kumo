use anyhow::{Context, anyhow};
use std::path::{Path, PathBuf};
use tokio::process::Command;

pub const LAUNCH_AGENT_LABEL: &str = "com.kumo.daemon";

pub fn plist_path() -> anyhow::Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Could not determine home directory"))?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist")))
}

pub fn log_dir() -> anyhow::Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Could not determine home directory"))?;
    Ok(home.join("Library").join("Logs").join("Kumo"))
}

pub fn render_launch_agent_plist(binary_path: &Path, mount_point: &Path, log_dir: &Path) -> String {
    let bin = xml_escape(&binary_path.to_string_lossy());
    let mp = xml_escape(&mount_point.to_string_lossy());
    let stdout_log = xml_escape(&log_dir.join("daemon.out.log").to_string_lossy());
    let stderr_log = xml_escape(&log_dir.join("daemon.err.log").to_string_lossy());

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>daemon</string>
        <string>run</string>
        <string>--mountpoint</string>
        <string>{mp}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
    <key>ProcessType</key>
    <string>Background</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub async fn install_launch_agent(mount_point: &Path) -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("failed to locate current kumo binary")?;
    let plist = plist_path()?;
    let logs = log_dir()?;
    if let Some(parent) = plist.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::create_dir_all(&logs).await?;

    let content = render_launch_agent_plist(&exe, mount_point, &logs);
    tokio::fs::write(&plist, content).await?;

    // Unload any prior instance, then load
    let _ = Command::new("/bin/launchctl")
        .arg("unload")
        .arg("-w")
        .arg(&plist)
        .output()
        .await;

    let out = Command::new("/bin/launchctl")
        .arg("load")
        .arg("-w")
        .arg(&plist)
        .output()
        .await
        .context("failed to invoke launchctl load")?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("launchctl load failed: {}", stderr.trim()));
    }
    Ok(plist)
}

pub async fn uninstall_launch_agent() -> anyhow::Result<()> {
    let plist = plist_path()?;
    if plist.exists() {
        let _ = Command::new("/bin/launchctl")
            .arg("unload")
            .arg("-w")
            .arg(&plist)
            .output()
            .await;
        tokio::fs::remove_file(&plist).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_contains_expected_keys() {
        let xml = render_launch_agent_plist(
            Path::new("/usr/local/bin/kumo"),
            Path::new("/Users/test/Kumo"),
            Path::new("/Users/test/Library/Logs/Kumo"),
        );
        assert!(xml.contains(LAUNCH_AGENT_LABEL));
        assert!(xml.contains("<string>daemon</string>"));
        assert!(xml.contains("<string>run</string>"));
        assert!(xml.contains("<key>RunAtLoad</key>"));
    }
}
