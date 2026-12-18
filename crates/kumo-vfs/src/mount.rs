use crate::fs::KumoFs;
use anyhow::{Context, anyhow};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// Active local NFSv3 server + Bonjour `.local` hostname + macOS mount handle.
pub struct MountHandle {
    pub port: u16,
    pub mount_point: PathBuf,
    pub host_name: String,
    fs: Arc<KumoFs>,
    shutdown_tx: watch::Sender<bool>,
    server_task: Option<JoinHandle<()>>,
    flusher_task: Option<JoinHandle<()>>,
    dnssd_child: Option<Child>,
    mounted: bool,
}

/// Sanitize a display name into a valid mDNS hostname label (ASCII alnum + hyphen).
pub fn sanitize_mdns_label(label: &str) -> String {
    let clean: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(40)
        .collect();
    let trimmed = clean.trim_matches('-');
    if trimmed.is_empty() {
        "Kumo".to_string()
    } else {
        trimmed.to_string()
    }
}

impl MountHandle {
    /// Start the local NFSv3 server on `127.0.0.1:0`, publish `<host_label>.local` -> `127.0.0.1`
    /// via native macOS Bonjour (`dns-sd -P`, no sudo, no `/etc/hosts`), and mount cleanly with
    /// `nobrowse` so Finder never displays a raw `127.0.0.1` network server or nested share folder.
    pub async fn start_and_mount(
        fs: Arc<KumoFs>,
        mount_point: PathBuf,
        host_label: &str,
    ) -> anyhow::Result<Self> {
        let listener = NFSTcpListener::bind("127.0.0.1:0", ArcFsAdapter(Arc::clone(&fs)))
            .await
            .context("failed to bind local NFSv3 listener on 127.0.0.1")?;
        let port = listener.get_listen_port();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let flusher_task = fs.spawn_flusher(shutdown_rx);

        let server_task = tokio::spawn(async move {
            if let Err(e) = listener.handle_forever().await {
                warn!("NFSv3 server stopped: {e}");
            }
        });

        tokio::fs::create_dir_all(&mount_point)
            .await
            .with_context(|| format!("failed to create mount point {}", mount_point.display()))?;

        // Register friendly `.local` hostname via macOS mDNSResponder (no sudo)
        let label = sanitize_mdns_label(host_label);
        let (host_name, mut dnssd_child) = start_bonjour_hostname(&label, port).await;

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        if let Err(e) = mount_nfs_macos(&host_name, port, &mount_point).await {
            let _ = shutdown_tx.send(true);
            server_task.abort();
            if let Some(ref mut child) = dnssd_child {
                let _ = child.kill().await;
            }
            let _ = flusher_task.await;
            return Err(e);
        }

        info!(
            "Mounted Kumo via NFSv3 ({host_name}:{port}) at {}",
            mount_point.display()
        );

        Ok(Self {
            port,
            mount_point,
            host_name,
            fs,
            shutdown_tx,
            server_task: Some(server_task),
            flusher_task: Some(flusher_task),
            dnssd_child,
            mounted: true,
        })
    }

    /// Start only the NFSv3 TCP server without invoking `mount_nfs` (useful for testing/headless).
    pub async fn start_server_only(fs: Arc<KumoFs>) -> anyhow::Result<Self> {
        let listener = NFSTcpListener::bind("127.0.0.1:0", ArcFsAdapter(Arc::clone(&fs)))
            .await
            .context("failed to bind local NFSv3 listener on 127.0.0.1")?;
        let port = listener.get_listen_port();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let flusher_task = fs.spawn_flusher(shutdown_rx);
        let server_task = tokio::spawn(async move {
            if let Err(e) = listener.handle_forever().await {
                warn!("NFSv3 server stopped: {e}");
            }
        });
        Ok(Self {
            port,
            mount_point: PathBuf::new(),
            host_name: "127.0.0.1".to_string(),
            fs,
            shutdown_tx,
            server_task: Some(server_task),
            flusher_task: Some(flusher_task),
            dnssd_child: None,
            mounted: false,
        })
    }

    /// Flush all pending staged uploads, unmount cleanly from Finder, and stop NFS + Bonjour.
    pub async fn unmount_and_stop(mut self) -> anyhow::Result<()> {
        info!("Flushing staged writes before unmount...");
        self.fs.flush_all().await;

        if self.mounted {
            unmount_macos(&self.mount_point).await?;
            self.mounted = false;
        }

        if let Some(mut child) = self.dnssd_child.take() {
            let _ = child.kill().await;
        }

        let _ = self.shutdown_tx.send(true);
        if let Some(t) = self.flusher_task.take() {
            let _ = t.await;
        }
        if let Some(t) = self.server_task.take() {
            t.abort();
        }
        Ok(())
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        if let Some(mut child) = self.dnssd_child.take() {
            let _ = child.start_kill();
        }
        if let Some(t) = self.server_task.take() {
            t.abort();
        }
        if let Some(t) = self.flusher_task.take() {
            t.abort();
        }
    }
}

/// Registers `<label>.local -> 127.0.0.1` via `/usr/bin/dns-sd -P` so `mount` and Finder Get Info
/// show `nfs://Kumo.local/` instead of `127.0.0.1`. Falls back to `localhost` if unavailable.
async fn start_bonjour_hostname(label: &str, port: u16) -> (String, Option<Child>) {
    let fqdn = format!("{label}.local");
    let child = Command::new("/usr/bin/dns-sd")
        .args([
            "-P",
            label,
            "_kumo._tcp",
            "local",
            &port.to_string(),
            &fqdn,
            "127.0.0.1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();

    let Ok(mut child) = child else {
        return ("localhost".to_string(), None);
    };

    // Wait up to 2.5s for mDNSResponder to register `<label>.local`
    for _ in 0..25 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if tokio::net::lookup_host((fqdn.as_str(), port)).await.is_ok() {
            return (fqdn, Some(child));
        }
    }

    warn!("Bonjour registration for {fqdn} timed out, falling back to localhost");
    let _ = child.kill().await;
    ("localhost".to_string(), None)
}

/// Mount local NFSv3 server on macOS using `mount_nfs` (no kext, no SIP change, no `sudo`).
/// Uses `nobrowse` so macOS Finder does not list a redundant `127.0.0.1` server under Locations.
pub async fn mount_nfs_macos(host: &str, port: u16, mount_point: &Path) -> anyhow::Result<()> {
    let opts = format!(
        "nobrowse,nolocks,vers=3,tcp,rsize=1048576,wsize=1048576,port={port},mountport={port},nfc,soft,timeo=30,retrans=3"
    );
    let source = format!("{host}:/");
    let output = Command::new("/sbin/mount_nfs")
        .arg("-o")
        .arg(&opts)
        .arg(&source)
        .arg(mount_point)
        .output()
        .await
        .context("failed to invoke /sbin/mount_nfs")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("mount_nfs failed: {}", stderr.trim()));
    }
    Ok(())
}

/// Cleanly unmount a Kumo mount point on macOS (`diskutil unmount` with `umount` fallback).
pub async fn unmount_macos(mount_point: &Path) -> anyhow::Result<()> {
    if mount_point.as_os_str().is_empty() {
        return Ok(());
    }
    let out = Command::new("/usr/sbin/diskutil")
        .arg("unmount")
        .arg(mount_point)
        .output()
        .await;
    if let Ok(o) = out
        && o.status.success()
    {
        return Ok(());
    }

    let out2 = Command::new("/sbin/umount").arg(mount_point).output().await;
    if let Ok(o) = out2
        && o.status.success()
    {
        return Ok(());
    }

    let out3 = Command::new("/usr/sbin/diskutil")
        .arg("unmount")
        .arg("force")
        .arg(mount_point)
        .output()
        .await
        .context("failed to run diskutil unmount force")?;
    if !out3.status.success() {
        let stderr = String::from_utf8_lossy(&out3.stderr);
        return Err(anyhow!(
            "Failed to unmount {}: {}",
            mount_point.display(),
            stderr.trim()
        ));
    }
    Ok(())
}

/// Thin adapter forwarding `NFSFileSystem` calls to `Arc<KumoFs>`.
struct ArcFsAdapter(Arc<KumoFs>);

#[async_trait::async_trait]
impl nfsserve::vfs::NFSFileSystem for ArcFsAdapter {
    fn capabilities(&self) -> nfsserve::vfs::VFSCapabilities {
        self.0.capabilities()
    }
    fn root_dir(&self) -> nfsserve::nfs::fileid3 {
        self.0.root_dir()
    }
    async fn lookup(
        &self,
        dirid: nfsserve::nfs::fileid3,
        filename: &nfsserve::nfs::filename3,
    ) -> Result<nfsserve::nfs::fileid3, nfsserve::nfs::nfsstat3> {
        self.0.lookup(dirid, filename).await
    }
    async fn getattr(
        &self,
        id: nfsserve::nfs::fileid3,
    ) -> Result<nfsserve::nfs::fattr3, nfsserve::nfs::nfsstat3> {
        self.0.getattr(id).await
    }
    async fn setattr(
        &self,
        id: nfsserve::nfs::fileid3,
        setattr: nfsserve::nfs::sattr3,
    ) -> Result<nfsserve::nfs::fattr3, nfsserve::nfs::nfsstat3> {
        self.0.setattr(id, setattr).await
    }
    async fn read(
        &self,
        id: nfsserve::nfs::fileid3,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsserve::nfs::nfsstat3> {
        self.0.read(id, offset, count).await
    }
    async fn write(
        &self,
        id: nfsserve::nfs::fileid3,
        offset: u64,
        data: &[u8],
    ) -> Result<nfsserve::nfs::fattr3, nfsserve::nfs::nfsstat3> {
        self.0.write(id, offset, data).await
    }
    async fn create(
        &self,
        dirid: nfsserve::nfs::fileid3,
        filename: &nfsserve::nfs::filename3,
        attr: nfsserve::nfs::sattr3,
    ) -> Result<(nfsserve::nfs::fileid3, nfsserve::nfs::fattr3), nfsserve::nfs::nfsstat3> {
        self.0.create(dirid, filename, attr).await
    }
    async fn create_exclusive(
        &self,
        dirid: nfsserve::nfs::fileid3,
        filename: &nfsserve::nfs::filename3,
    ) -> Result<nfsserve::nfs::fileid3, nfsserve::nfs::nfsstat3> {
        self.0.create_exclusive(dirid, filename).await
    }
    async fn mkdir(
        &self,
        dirid: nfsserve::nfs::fileid3,
        dirname: &nfsserve::nfs::filename3,
    ) -> Result<(nfsserve::nfs::fileid3, nfsserve::nfs::fattr3), nfsserve::nfs::nfsstat3> {
        self.0.mkdir(dirid, dirname).await
    }
    async fn remove(
        &self,
        dirid: nfsserve::nfs::fileid3,
        filename: &nfsserve::nfs::filename3,
    ) -> Result<(), nfsserve::nfs::nfsstat3> {
        self.0.remove(dirid, filename).await
    }
    async fn rename(
        &self,
        from_dirid: nfsserve::nfs::fileid3,
        from_filename: &nfsserve::nfs::filename3,
        to_dirid: nfsserve::nfs::fileid3,
        to_filename: &nfsserve::nfs::filename3,
    ) -> Result<(), nfsserve::nfs::nfsstat3> {
        self.0
            .rename(from_dirid, from_filename, to_dirid, to_filename)
            .await
    }
    async fn readdir(
        &self,
        dirid: nfsserve::nfs::fileid3,
        start_after: nfsserve::nfs::fileid3,
        max_entries: usize,
    ) -> Result<nfsserve::vfs::ReadDirResult, nfsserve::nfs::nfsstat3> {
        self.0.readdir(dirid, start_after, max_entries).await
    }
    async fn symlink(
        &self,
        dirid: nfsserve::nfs::fileid3,
        linkname: &nfsserve::nfs::filename3,
        symlink: &nfsserve::nfs::nfspath3,
        attr: &nfsserve::nfs::sattr3,
    ) -> Result<(nfsserve::nfs::fileid3, nfsserve::nfs::fattr3), nfsserve::nfs::nfsstat3> {
        self.0.symlink(dirid, linkname, symlink, attr).await
    }
    async fn readlink(
        &self,
        id: nfsserve::nfs::fileid3,
    ) -> Result<nfsserve::nfs::nfspath3, nfsserve::nfs::nfsstat3> {
        self.0.readlink(id).await
    }
    async fn fsinfo(
        &self,
        root_fileid: nfsserve::nfs::fileid3,
    ) -> Result<nfsserve::nfs::fsinfo3, nfsserve::nfs::nfsstat3> {
        self.0.fsinfo(root_fileid).await
    }
}
