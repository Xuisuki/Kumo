use kumo_core::index::IndexStore;
use kumo_tg::storage::{InMemoryStorage, StorageBackend};
use kumo_vfs::fs::{KumoFs, VfsConfig};
use kumo_vfs::mount::MountHandle;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::RwLock;

/// Sends a real ONC-RPC / RFC 1813 `NFSPROC3_NULL` call over TCP to our running `NFSTcpListener`
/// and verifies a valid `MSG_ACCEPTED / SUCCESS` reply with matching XID.
#[tokio::test]
async fn live_nfsv3_tcp_null_rpc_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let idx = Arc::new(RwLock::new(IndexStore::new(tmp.path().join("indice.json"))));
    let storage: Arc<dyn StorageBackend> = Arc::new(InMemoryStorage::new());
    let fs = KumoFs::new(
        idx,
        storage,
        VfsConfig {
            staging_dir: tmp.path().join("staging"),
            ..Default::default()
        },
    );

    let handle = MountHandle::start_server_only(fs).await.unwrap();
    assert!(handle.port > 0);

    let mut stream = TcpStream::connect(("127.0.0.1", handle.port))
        .await
        .expect("failed to connect to local NFSv3 TCP server");

    // Build ONC-RPC Call for Program 100003 (NFS), Version 3, Procedure 0 (NULL)
    let xid: u32 = 0x1234_5678;
    let mut rpc_call = Vec::new();
    for word in [
        xid,     // XID
        0,       // msg_type = CALL
        2,       // rpcvers = 2
        100_003, // prog = NFS
        3,       // vers = 3
        0,       // proc = NFSPROC3_NULL
        0,       // cred flavor = AUTH_NONE
        0,       // cred length = 0
        0,       // verf flavor = AUTH_NONE
        0,       // verf length = 0
    ] {
        rpc_call.extend_from_slice(&word.to_be_bytes());
    }

    // Record Marking header: last-fragment bit (0x80000000) | payload length
    let rm_header: u32 = 0x8000_0000 | (rpc_call.len() as u32);
    stream.write_all(&rm_header.to_be_bytes()).await.unwrap();
    stream.write_all(&rpc_call).await.unwrap();
    stream.flush().await.unwrap();

    // Read reply Record Marking header
    let mut hdr_buf = [0u8; 4];
    stream.read_exact(&mut hdr_buf).await.unwrap();
    let reply_rm = u32::from_be_bytes(hdr_buf);
    let reply_len = (reply_rm & 0x7fff_ffff) as usize;
    assert!(reply_len >= 24, "unexpected short RPC reply: {reply_len}");

    let mut reply_buf = vec![0u8; reply_len];
    stream.read_exact(&mut reply_buf).await.unwrap();

    let reply_xid = u32::from_be_bytes(reply_buf[0..4].try_into().unwrap());
    let msg_type = u32::from_be_bytes(reply_buf[4..8].try_into().unwrap());
    let reply_stat = u32::from_be_bytes(reply_buf[8..12].try_into().unwrap());
    let accept_stat = u32::from_be_bytes(reply_buf[20..24].try_into().unwrap());

    assert_eq!(reply_xid, xid);
    assert_eq!(msg_type, 1); // REPLY
    assert_eq!(reply_stat, 0); // MSG_ACCEPTED
    assert_eq!(accept_stat, 0); // SUCCESS

    handle.unmount_and_stop().await.unwrap();
}
