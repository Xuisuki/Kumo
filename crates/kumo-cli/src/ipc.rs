use kumo_core::index::IndexStats;
use kumo_tg::keychain::SavedChannel;
use kumo_tg::storage::UserSummary;
use kumo_vfs::fs::ActiveTransfer;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{RwLock, watch};
use tracing::{debug, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
}

impl JsonRpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EncryptionStatus {
    pub enabled: bool,
    pub vault_exists: bool,
    pub unlocked: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QrState {
    pub active: bool,
    /// "idle" | "connecting" | "qr" | "phone_code" | "password" | "done" | "error"
    #[serde(default)]
    pub stage: String,
    pub url: Option<String>,
    pub expires_ms: Option<i64>,
    pub needs_password: bool,
    #[serde(default)]
    pub password_hint: Option<String>,
    pub error: Option<String>,
}

/// Live status snapshot exposed over Unix domain socket JSON-RPC to the SwiftUI Menu Bar app and CLI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DaemonStatus {
    /// High-level lifecycle phase: "starting", "connecting", "reconnecting", "unauthenticated", "connected", "mounted".
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub api_configured: bool,
    pub connected: bool,
    pub mounted: bool,
    pub mount_point: Option<String>,
    pub nfs_port: Option<u16>,
    pub user: Option<UserSummary>,
    pub channel: Option<SavedChannel>,
    pub stats: IndexStats,
    pub encryption: EncryptionStatus,
    pub transfers: Vec<ActiveTransfer>,
    pub syncing: bool,
    pub last_sync_ms: Option<i64>,
    pub qr: QrState,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub retry_in_secs: Option<u64>,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub cache_bytes: u64,
}

#[async_trait::async_trait]
pub trait RpcHandler: Send + Sync {
    async fn handle(&self, method: &str, params: Value) -> Result<Value, (i32, String)>;
}

/// Starts a newline-delimited JSON-RPC 2.0 server over a Unix Domain Socket.
pub async fn run_ipc_server(
    socket_path: PathBuf,
    handler: Arc<dyn RpcHandler>,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if socket_path.exists() {
        let _ = tokio::fs::remove_file(&socket_path).await;
    }

    let listener = UnixListener::bind(&socket_path)?;
    // Restrict socket permissions to current user (0600)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    }

    debug!("IPC JSON-RPC server listening at {}", socket_path.display());

    loop {
        tokio::select! {
            accept = listener.accept() => {
                match accept {
                    Ok((stream, _)) => {
                        let h = Arc::clone(&handler);
                        tokio::spawn(async move {
                            if let Err(e) = handle_client(stream, h).await {
                                debug!("IPC client closed: {e}");
                            }
                        });
                    }
                    Err(e) => warn!("IPC accept error: {e}"),
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
        }
    }

    let _ = tokio::fs::remove_file(&socket_path).await;
    Ok(())
}

async fn handle_client(stream: UnixStream, handler: Arc<dyn RpcHandler>) -> anyhow::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(req) => match handler.handle(&req.method, req.params).await {
                Ok(val) => JsonRpcResponse::ok(req.id, val),
                Err((code, msg)) => JsonRpcResponse::err(req.id, code, msg),
            },
            Err(e) => JsonRpcResponse::err(Value::Null, -32700, format!("Parse error: {e}")),
        };
        let mut out = serde_json::to_vec(&resp)?;
        out.push(b'\n');
        writer.write_all(&out).await?;
        writer.flush().await?;
    }
    Ok(())
}

/// Lightweight client helper to call a running `kumo` daemon over its Unix domain socket.
pub async fn call_daemon(socket_path: &Path, method: &str, params: Value) -> anyhow::Result<Value> {
    let stream = UnixStream::connect(socket_path).await?;
    let (reader, mut writer) = stream.into_split();
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    };
    let mut payload = serde_json::to_vec(&req)?;
    payload.push(b'\n');
    writer.write_all(&payload).await?;
    writer.flush().await?;

    let mut line = String::new();
    let mut br = BufReader::new(reader);
    br.read_line(&mut line).await?;
    let resp: JsonRpcResponse = serde_json::from_str(line.trim())?;
    if let Some(err) = resp.error {
        anyhow::bail!("Daemon error ({}): {}", err.code, err.message);
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

/// Shared runtime state container updated by the daemon and read by IPC calls.
pub type SharedDaemonStatus = Arc<RwLock<DaemonStatus>>;

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoRpc;

    #[async_trait::async_trait]
    impl RpcHandler for EchoRpc {
        async fn handle(&self, method: &str, params: Value) -> Result<Value, (i32, String)> {
            match method {
                "ping" => Ok(json!({ "pong": params })),
                _ => Err((-32601, "Method not found".to_string())),
            }
        }
    }

    #[tokio::test]
    async fn unix_socket_json_rpc_roundtrip() {
        let (server_stream, client_stream) = UnixStream::pair().unwrap();
        let srv = tokio::spawn(async move {
            let _ = handle_client(server_stream, Arc::new(EchoRpc)).await;
        });

        let (reader, mut writer) = client_stream.into_split();
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(1),
            method: "ping".to_string(),
            params: json!({"hello": "swift"}),
        };
        let mut payload = serde_json::to_vec(&req).unwrap();
        payload.push(b'\n');
        writer.write_all(&payload).await.unwrap();
        writer.flush().await.unwrap();

        let mut line = String::new();
        let mut br = BufReader::new(reader);
        br.read_line(&mut line).await.unwrap();
        let resp: JsonRpcResponse = serde_json::from_str(line.trim()).unwrap();
        assert!(resp.error.is_none());
        assert_eq!(resp.result.unwrap()["pong"]["hello"], "swift");

        drop(writer);
        let _ = srv.await;
    }
}
