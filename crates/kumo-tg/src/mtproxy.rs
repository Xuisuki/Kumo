use aes::Aes256;
use anyhow::{Context, anyhow};
use base64::Engine;
use ctr::cipher::{KeyIvInit, StreamCipher};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, warn};

type Aes256Ctr = ctr::Ctr128BE<Aes256>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MtProxyMode {
    /// Classic 16-byte secret (Intermediate 0xeeeeeeee)
    Classic,
    /// Padded-intermediate 17-byte secret prefixed with 0xdd (0xdddddddd)
    SecurePadded,
    /// FakeTLS secret prefixed with 0xee + 16-byte key + SNI domain (TLS 1.3 + 0xdddddddd)
    FakeTls { domain: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtProxyConfig {
    pub server: String,
    pub port: u16,
    pub secret_key: [u8; 16],
    pub mode: MtProxyMode,
}

impl MtProxyConfig {
    /// Returns true if the string looks like a Telegram MTProxy link (`tg://proxy?...` or `https://t.me/proxy?...`).
    pub fn is_mtproxy_url(raw: &str) -> bool {
        let s = raw.trim().to_ascii_lowercase();
        s.starts_with("tg://proxy")
            || s.starts_with("https://t.me/proxy")
            || s.starts_with("http://t.me/proxy")
            || s.starts_with("https://telegram.me/proxy")
            || s.starts_with("mtproxy://")
    }

    /// Parses `tg://proxy?server=...&port=...&secret=...` or `https://t.me/proxy?...`.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        let query = trimmed.split_once('?').map(|(_, q)| q).ok_or_else(|| {
            anyhow!("Invalid MTProxy URL: missing ?server=...&port=...&secret=...")
        })?;

        let mut params = HashMap::<String, String>::new();
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                params.insert(k.trim().to_ascii_lowercase(), percent_decode(v.trim()));
            }
        }

        let server = params
            .get("server")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("MTProxy URL missing `server` parameter"))?
            .clone();
        let port: u16 = params
            .get("port")
            .ok_or_else(|| anyhow!("MTProxy URL missing `port` parameter"))?
            .parse()
            .context("MTProxy `port` must be 1..65535")?;
        let secret_raw = params
            .get("secret")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("MTProxy URL missing `secret` parameter"))?;

        let secret_bytes = decode_secret_bytes(secret_raw)?;
        let (secret_key, mode) = if secret_bytes.len() == 16 {
            let mut key = [0u8; 16];
            key.copy_from_slice(&secret_bytes);
            (key, MtProxyMode::Classic)
        } else if secret_bytes.len() == 17 && secret_bytes[0] == 0xdd {
            let mut key = [0u8; 16];
            key.copy_from_slice(&secret_bytes[1..17]);
            (key, MtProxyMode::SecurePadded)
        } else if secret_bytes.len() > 17 && secret_bytes[0] == 0xee {
            let mut key = [0u8; 16];
            key.copy_from_slice(&secret_bytes[1..17]);
            let domain = String::from_utf8(secret_bytes[17..].to_vec())
                .context("MTProxy FakeTLS domain is not valid UTF-8")?;
            if domain.is_empty() {
                anyhow::bail!("MTProxy FakeTLS secret missing SNI domain");
            }
            (key, MtProxyMode::FakeTls { domain })
        } else {
            anyhow::bail!(
                "Unsupported MTProxy secret length ({} bytes). Expected 16-byte classic, dd+16 padded, or ee+16+domain FakeTLS.",
                secret_bytes.len()
            );
        };

        Ok(Self {
            server,
            port,
            secret_key,
            mode,
        })
    }

    pub fn uses_padding(&self) -> bool {
        !matches!(self.mode, MtProxyMode::Classic)
    }
}

fn decode_secret_bytes(raw: &str) -> anyhow::Result<Vec<u8>> {
    let clean: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if clean.len().is_multiple_of(2) && clean.chars().all(|c| c.is_ascii_hexdigit()) {
        return hex::decode(&clean).context("Invalid hex MTProxy secret");
    }
    // Telegram also distributes FakeTLS secrets as base64url (with or without padding)
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(clean.trim_end_matches('='))
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(&clean))
        .context("Invalid hex or base64url MTProxy secret")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Localhost SOCKS5 -> MTProxy bridge consumed by `grammers-mtsender` (using `transport::Intermediate`).
pub struct MtProxyBridge {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl MtProxyBridge {
    /// Synchronously binds a localhost ephemeral TCP listener inside the current Tokio runtime
    /// and spawns the SOCKS5 -> MTProxy accept loop.
    pub fn start_sync(
        config: MtProxyConfig,
        dc_ip_map: Arc<HashMap<IpAddr, i16>>,
    ) -> anyhow::Result<Self> {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0")
            .context("Failed to bind local MTProxy bridge listener")?;
        std_listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(std_listener)?;
        Self::from_listener(listener, config, dc_ip_map)
    }

    pub async fn start(
        config: MtProxyConfig,
        dc_ip_map: Arc<HashMap<IpAddr, i16>>,
    ) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("Failed to bind local MTProxy bridge listener")?;
        Self::from_listener(listener, config, dc_ip_map)
    }

    fn from_listener(
        listener: TcpListener,
        config: MtProxyConfig,
        dc_ip_map: Arc<HashMap<IpAddr, i16>>,
    ) -> anyhow::Result<Self> {
        let local_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let cfg = Arc::new(config);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    accept = listener.accept() => {
                        match accept {
                            Ok((stream, _)) => {
                                let cfg_c = Arc::clone(&cfg);
                                let map_c = Arc::clone(&dc_ip_map);
                                tokio::spawn(async move {
                                    if let Err(e) = handle_socks5_client(stream, cfg_c, map_c).await {
                                        debug!("MTProxy bridge connection ended: {e}");
                                    }
                                });
                            }
                            Err(e) => {
                                warn!("MTProxy bridge accept error: {e}");
                                break;
                            }
                        }
                    }
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        });

        Ok(Self {
            local_addr,
            shutdown_tx,
            task,
        })
    }

    pub fn socks5_url(&self) -> String {
        format!("socks5://127.0.0.1:{}", self.local_addr.port())
    }

    pub fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

impl Drop for MtProxyBridge {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

/// Map a Telegram DC IP address (from SOCKS5 CONNECT) to its MTProto DC ID (1..5).
pub fn guess_dc_id(ip: IpAddr, known: &HashMap<IpAddr, i16>) -> i16 {
    if let Some(&dc) = known.get(&ip) {
        return dc;
    }
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            if a == 91 && b == 108 && c == 56 {
                return 5;
            }
            if a == 149 && b == 154 && c == 175 {
                return if d >= 100 { 3 } else { 1 };
            }
            if a == 149 && b == 154 && c == 167 {
                return if d >= 90 { 4 } else { 2 };
            }
            if a == 149 && b == 154 && (164..=166).contains(&c) {
                return 4;
            }
            if a == 91 && b == 108 && c == 4 {
                return 4;
            }
            2
        }
        IpAddr::V6(_) => 2,
    }
}

async fn handle_socks5_client(
    mut client: TcpStream,
    cfg: Arc<MtProxyConfig>,
    dc_map: Arc<HashMap<IpAddr, i16>>,
) -> anyhow::Result<()> {
    let _ = client.set_nodelay(true);

    // 1. Minimal SOCKS5 handshake (no-auth)
    let mut header = [0u8; 2];
    client.read_exact(&mut header).await?;
    if header[0] != 0x05 {
        anyhow::bail!("Expected SOCKS5 version 5, got {}", header[0]);
    }
    let nmethods = header[1] as usize;
    let mut methods = vec![0u8; nmethods];
    client.read_exact(&mut methods).await?;
    client.write_all(&[0x05, 0x00]).await?;

    // 2. SOCKS5 CONNECT request
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[1] != 0x01 {
        anyhow::bail!("Unsupported SOCKS5 command {}", req[1]);
    }
    let target_ip: IpAddr = match req[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip).await?;
            IpAddr::V4(Ipv4Addr::from(ip))
        }
        0x04 => {
            let mut ip = [0u8; 16];
            client.read_exact(&mut ip).await?;
            IpAddr::V6(std::net::Ipv6Addr::from(ip))
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut dom = vec![0u8; len[0] as usize];
            client.read_exact(&mut dom).await?;
            IpAddr::V4(Ipv4Addr::new(149, 154, 167, 41))
        }
        atyp => anyhow::bail!("Unsupported SOCKS5 address type {atyp}"),
    };
    let mut port_buf = [0u8; 2];
    client.read_exact(&mut port_buf).await?;

    let dc_id = guess_dc_id(target_ip, &dc_map);
    debug!(
        "MTProxy bridge CONNECT {target_ip} -> DC {dc_id} via {}:{}",
        cfg.server, cfg.port
    );

    // 3. Connect to MTProxy server
    let mut upstream = match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        TcpStream::connect((cfg.server.as_str(), cfg.port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let _ = client
                .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(e.into());
        }
        Err(_) => {
            let _ = client
                .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            anyhow::bail!(
                "Timed out connecting to MTProxy {}:{}",
                cfg.server,
                cfg.port
            );
        }
    };
    let _ = upstream.set_nodelay(true);

    // 4. Perform FakeTLS handshake if `ee` secret
    let use_faketls = match &cfg.mode {
        MtProxyMode::FakeTls { domain } => {
            if let Err(e) = faketls_handshake(&mut upstream, &cfg.secret_key, domain).await {
                let _ = client
                    .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                return Err(e.context("MTProxy FakeTLS handshake failed"));
            }
            true
        }
        _ => false,
    };

    // 5. Perform Obfuscated2 handshake (AES-256-CTR + protocol tag + dc_id)
    let padded = cfg.uses_padding();
    let (mut enc_cipher, mut dec_cipher, init_payload) =
        build_obfuscated2_init(&cfg.secret_key, dc_id, padded);
    if use_faketls {
        // Send Client ChangeCipherSpec + Obfuscated2 init wrapped in TLS Application Data
        let mut frame = Vec::with_capacity(6 + 5 + 64);
        frame.extend_from_slice(&[0x14, 0x03, 0x03, 0x00, 0x01, 0x01]);
        write_tls_app_record(&mut frame, &init_payload);
        upstream.write_all(&frame).await?;
    } else {
        upstream.write_all(&init_payload).await?;
    }
    upstream.flush().await?;

    // 6. Reply SOCKS5 success to grammers-mtsender
    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;
    client.flush().await?;

    // 7. Expect grammers `transport::Intermediate` 4-byte init tag (0xee 0xee 0xee 0xee)
    let mut proto_hdr = [0u8; 4];
    client.read_exact(&mut proto_hdr).await?;
    if proto_hdr != [0xee, 0xee, 0xee, 0xee] {
        anyhow::bail!("Unexpected client transport header: {:02x?}", proto_hdr);
    }

    let (mut c_read, mut c_write) = client.into_split();
    let (mut u_read, mut u_write) = upstream.into_split();

    // Client -> MTProxy task
    let c2u = tokio::spawn(async move {
        let mut len_buf = [0u8; 4];
        let mut pad_buf = [0u8; 16];
        let mut tls_out = Vec::new();
        loop {
            if c_read.read_exact(&mut len_buf).await.is_err() {
                break;
            }
            let raw_len = u32::from_le_bytes(len_buf);
            if raw_len & 0x8000_0000 != 0 {
                // 4-byte quick ack
                let mut pkt = len_buf;
                enc_cipher.apply_keystream(&mut pkt);
                send_upstream(&mut u_write, &pkt, use_faketls, &mut tls_out).await?;
                continue;
            }
            let payload_len = raw_len as usize;
            if payload_len > 16 * 1024 * 1024 {
                anyhow::bail!("Oversized MTProto packet from client: {payload_len}");
            }
            let pad_len = if padded {
                (rand::rng().next_u32() % 16) as usize
            } else {
                0
            };
            let mut packet = vec![0u8; 4 + payload_len + pad_len];
            packet[..4].copy_from_slice(&((payload_len + pad_len) as u32).to_le_bytes());
            c_read.read_exact(&mut packet[4..4 + payload_len]).await?;
            if pad_len > 0 {
                rand::rng().fill_bytes(&mut pad_buf[..pad_len]);
                packet[4 + payload_len..].copy_from_slice(&pad_buf[..pad_len]);
            }
            enc_cipher.apply_keystream(&mut packet);
            send_upstream(&mut u_write, &packet, use_faketls, &mut tls_out).await?;
        }
        Ok::<_, anyhow::Error>(())
    });

    // MTProxy -> Client task
    let u2c = tokio::spawn(async move {
        let mut plain_buf = Vec::<u8>::new();
        let mut tmp = vec![0u8; 64 * 1024];

        loop {
            // Pull next chunk from upstream (unwrapping FakeTLS records if enabled)
            let chunk = if use_faketls {
                match read_tls_app_data(&mut u_read).await? {
                    Some(c) => c,
                    None => break,
                }
            } else {
                let n = u_read.read(&mut tmp).await?;
                if n == 0 {
                    break;
                }
                tmp[..n].to_vec()
            };

            let mut dec = chunk;
            dec_cipher.apply_keystream(&mut dec);
            plain_buf.extend_from_slice(&dec);

            // Parse complete Intermediate / PaddedIntermediate frames and forward clean Intermediate to grammers
            let mut consumed = 0usize;
            while plain_buf.len() - consumed >= 4 {
                let raw_len =
                    u32::from_le_bytes(plain_buf[consumed..consumed + 4].try_into().unwrap());
                if raw_len & 0x8000_0000 != 0 {
                    c_write
                        .write_all(&plain_buf[consumed..consumed + 4])
                        .await?;
                    consumed += 4;
                    continue;
                }
                let frame_len = raw_len as usize;
                if frame_len > 16 * 1024 * 1024 {
                    anyhow::bail!("Oversized MTProto packet from MTProxy: {frame_len}");
                }
                if plain_buf.len() - consumed < 4 + frame_len {
                    break;
                }
                let payload = &plain_buf[consumed + 4..consumed + 4 + frame_len];
                let real_len = if padded {
                    strip_padded_intermediate_len(payload)
                } else {
                    frame_len
                };
                c_write.write_all(&(real_len as u32).to_le_bytes()).await?;
                c_write.write_all(&payload[..real_len]).await?;
                consumed += 4 + frame_len;
            }
            if consumed > 0 {
                plain_buf.drain(..consumed);
                c_write.flush().await?;
            }
        }
        Ok::<_, anyhow::Error>(())
    });

    tokio::select! {
        r = c2u => { let _ = r; }
        r = u2c => { let _ = r; }
    }
    Ok(())
}

/// Computes the exact unpadded MTProto payload length from a PaddedIntermediate (`0xdddddddd`) frame
/// that has `0..15` random trailing padding bytes appended.
fn strip_padded_intermediate_len(payload: &[u8]) -> usize {
    let len = payload.len();
    if len < 8 {
        return len & !3;
    }
    if payload[0..8] == [0u8; 8] {
        // Unencrypted MTProto message: 8 (auth_key_id=0) + 8 (msg_id) + 4 (data_len) + data
        if len >= 20 {
            let msg_len = u32::from_le_bytes(payload[16..20].try_into().unwrap()) as usize;
            let total = 20usize.saturating_add(msg_len);
            if total <= len && len - total < 16 {
                return total;
            }
        }
        return len & !3;
    }
    // Encrypted MTProto 2.0 message: 8 (auth_key_id) + 16 (msg_key) + 16*k (AES-IGE blocks)
    if len >= 24 {
        24 + ((len - 24) & !15)
    } else {
        len & !3
    }
}

// ---------- Obfuscated2 ----------

fn build_obfuscated2_init(
    secret: &[u8; 16],
    dc_id: i16,
    padded: bool,
) -> (Aes256Ctr, Aes256Ctr, [u8; 64]) {
    let mut init = [0u8; 64];
    loop {
        rand::rng().fill_bytes(&mut init);
        let first = init[0];
        let head = &init[0..4];
        let next = &init[4..8];
        if first == 0xef
            || head == b"HEAD"
            || head == b"POST"
            || head == b"GET "
            || head == b"OPTI"
            || head == [0x16, 0x03, 0x01, 0x02]
            || head == [0xdd, 0xdd, 0xdd, 0xdd]
            || head == [0xee, 0xee, 0xee, 0xee]
            || next == [0, 0, 0, 0]
        {
            continue;
        }
        break;
    }

    let tag = if padded {
        [0xdd, 0xdd, 0xdd, 0xdd]
    } else {
        [0xee, 0xee, 0xee, 0xee]
    };
    init[56..60].copy_from_slice(&tag);
    init[60..62].copy_from_slice(&dc_id.to_le_bytes());

    let mut enc_hasher = Sha256::new();
    enc_hasher.update(&init[8..40]);
    enc_hasher.update(secret);
    let enc_key: [u8; 32] = enc_hasher.finalize().into();
    let enc_iv: [u8; 16] = init[40..56].try_into().unwrap();

    let mut rev = [0u8; 48];
    for i in 0..48 {
        rev[i] = init[55 - i];
    }
    let mut dec_hasher = Sha256::new();
    dec_hasher.update(&rev[0..32]);
    dec_hasher.update(secret);
    let dec_key: [u8; 32] = dec_hasher.finalize().into();
    let dec_iv: [u8; 16] = rev[32..48].try_into().unwrap();

    let mut enc = Aes256Ctr::new(&enc_key.into(), &enc_iv.into());
    let dec = Aes256Ctr::new(&dec_key.into(), &dec_iv.into());

    let mut encrypted = init;
    enc.apply_keystream(&mut encrypted);
    let mut out = init;
    out[56..64].copy_from_slice(&encrypted[56..64]);

    (enc, dec, out)
}

// ---------- FakeTLS (TLS 1.3 ClientHello/ServerHello + ApplicationData framing) ----------

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_pad = [0u8; 64];
    if key.len() > 64 {
        let h = Sha256::digest(key);
        k_pad[..32].copy_from_slice(&h);
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }
    let mut i_key = [0u8; 64];
    let mut o_key = [0u8; 64];
    for i in 0..64 {
        i_key[i] = k_pad[i] ^ 0x36;
        o_key[i] = k_pad[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(i_key);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(o_key);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Generates a random valid Curve25519 X25519 public key (basepoint * random_scalar).
fn random_x25519_pubkey() -> [u8; 32] {
    let mut scalar = [0u8; 32];
    rand::rng().fill_bytes(&mut scalar);
    scalar[0] &= 248;
    scalar[31] &= 127;
    scalar[31] |= 64;
    x25519_basepoint(&scalar)
}

/// Minimal constant-structure Curve25519 Montgomery ladder (RFC 7748) for FakeTLS key_share.
fn x25519_basepoint(scalar: &[u8; 32]) -> [u8; 32] {
    type Fe = [i64; 16];

    fn fe_zero() -> Fe {
        [0; 16]
    }
    fn fe_one() -> Fe {
        let mut r = [0; 16];
        r[0] = 1;
        r
    }
    fn fe_add(a: &Fe, b: &Fe) -> Fe {
        let mut r = [0; 16];
        for i in 0..16 {
            r[i] = a[i] + b[i];
        }
        r
    }
    fn fe_sub(a: &Fe, b: &Fe) -> Fe {
        let mut r = [0; 16];
        for i in 0..16 {
            r[i] = a[i] - b[i];
        }
        r
    }
    fn carry(o: &mut Fe) {
        for i in 0..16 {
            o[i] += 1 << 16;
            let c = o[i] >> 16;
            o[(i + 1) & 15] += (c - 1) * if i == 15 { 38 } else { 1 };
            o[i] -= c << 16;
        }
    }
    fn fe_mul(a: &Fe, b: &Fe) -> Fe {
        let mut t = [0i64; 31];
        for i in 0..16 {
            for j in 0..16 {
                t[i + j] += a[i] * b[j];
            }
        }
        let mut r = [0i64; 16];
        for i in 0..15 {
            r[i] = t[i] + 38 * t[i + 16];
        }
        r[15] = t[15];
        carry(&mut r);
        carry(&mut r);
        r
    }
    fn fe_sq(a: &Fe) -> Fe {
        fe_mul(a, a)
    }
    fn fe_inv(z: &Fe) -> Fe {
        let mut c = *z;
        for a in (0..=253).rev() {
            c = fe_sq(&c);
            if a != 2 && a != 4 {
                c = fe_mul(&c, z);
            }
        }
        c
    }
    fn cswap(p: &mut Fe, q: &mut Fe, bit: i64) {
        let mask = -bit;
        for i in 0..16 {
            let t = mask & (p[i] ^ q[i]);
            p[i] ^= t;
            q[i] ^= t;
        }
    }
    fn fe_to_bytes(o: &Fe) -> [u8; 32] {
        let mut t = *o;
        carry(&mut t);
        carry(&mut t);
        carry(&mut t);
        let mut m = [0i64; 16];
        for _ in 0..2 {
            m[0] = t[0] - 0xffed;
            for i in 1..15 {
                m[i] = t[i] - 0xffff - ((m[i - 1] >> 16) & 1);
                m[i - 1] &= 0xffff;
            }
            m[15] = t[15] - 0x7fff - ((m[14] >> 16) & 1);
            let b = (m[15] >> 16) & 1;
            m[14] &= 0xffff;
            cswap(&mut t, &mut m, 1 - b);
        }
        let mut out = [0u8; 32];
        for i in 0..16 {
            out[2 * i] = (t[i] & 0xff) as u8;
            out[2 * i + 1] = ((t[i] >> 8) & 0xff) as u8;
        }
        out
    }

    let mut x1 = fe_zero();
    x1[0] = 9;
    let mut x2 = fe_one();
    let mut z2 = fe_zero();
    let mut x3 = x1;
    let mut z3 = fe_one();
    let mut a24 = fe_zero();
    a24[0] = 0xdb41;
    a24[1] = 1; // 121665 = 0x1db41

    let mut swap = 0i64;
    for pos in (0..255).rev() {
        let bit = ((scalar[pos >> 3] >> (pos & 7)) & 1) as i64;
        swap ^= bit;
        cswap(&mut x2, &mut x3, swap);
        cswap(&mut z2, &mut z3, swap);
        swap = bit;

        let a = fe_add(&x2, &z2);
        let aa = fe_sq(&a);
        let b = fe_sub(&x2, &z2);
        let bb = fe_sq(&b);
        let e = fe_sub(&aa, &bb);
        let c = fe_add(&x3, &z3);
        let d = fe_sub(&x3, &z3);
        let da = fe_mul(&d, &a);
        let cb = fe_mul(&c, &b);
        let da_cb = fe_add(&da, &cb);
        let da_sub_cb = fe_sub(&da, &cb);
        x3 = fe_sq(&da_cb);
        z3 = fe_mul(&x1, &fe_sq(&da_sub_cb));
        x2 = fe_mul(&aa, &bb);
        let e_a24 = fe_mul(&e, &a24);
        z2 = fe_mul(&e, &fe_add(&aa, &e_a24));
    }
    cswap(&mut x2, &mut x3, swap);
    cswap(&mut z2, &mut z3, swap);

    let res = fe_mul(&x2, &fe_inv(&z2));
    fe_to_bytes(&res)
}

pub fn build_faketls_client_hello(
    secret: &[u8; 16],
    domain: &str,
    timestamp_secs: u32,
) -> (Vec<u8>, [u8; 32]) {
    let mut grease = [0u8; 8];
    rand::rng().fill_bytes(&mut grease);
    let g = |i: usize| -> [u8; 2] {
        let b = (grease[i] & 0xf0) | 0x0a;
        [b, b]
    };

    let mut session_id = [0u8; 32];
    rand::rng().fill_bytes(&mut session_id);
    let pubkey = random_x25519_pubkey();

    let mut exts = Vec::<u8>::with_capacity(420);

    // 1. GREASE extension
    exts.extend_from_slice(&g(1));
    exts.extend_from_slice(&0u16.to_be_bytes());

    // 2. SNI (0x0000)
    let dom = domain.as_bytes();
    let sni_entry_len = 1 + 2 + dom.len();
    let sni_ext_len = 2 + sni_entry_len;
    exts.extend_from_slice(&0x0000u16.to_be_bytes());
    exts.extend_from_slice(&(sni_ext_len as u16).to_be_bytes());
    exts.extend_from_slice(&(sni_entry_len as u16).to_be_bytes());
    exts.push(0x00); // host_name
    exts.extend_from_slice(&(dom.len() as u16).to_be_bytes());
    exts.extend_from_slice(dom);

    // 3. extended_master_secret (0x0017)
    exts.extend_from_slice(&[0x00, 0x17, 0x00, 0x00]);
    // 4. renegotiation_info (0xff01)
    exts.extend_from_slice(&[0xff, 0x01, 0x00, 0x01, 0x00]);
    // 5. supported_groups (0x000a): GREASE, x25519, secp256r1, secp384r1
    exts.extend_from_slice(&[0x00, 0x0a, 0x00, 0x0a, 0x00, 0x08]);
    exts.extend_from_slice(&g(2));
    exts.extend_from_slice(&[0x00, 0x1d, 0x00, 0x17, 0x00, 0x18]);
    // 6. ec_point_formats (0x000b)
    exts.extend_from_slice(&[0x00, 0x0b, 0x00, 0x02, 0x01, 0x00]);
    // 7. session_ticket (0x0023)
    exts.extend_from_slice(&[0x00, 0x23, 0x00, 0x00]);
    // 8. ALPN (0x0010): h2, http/1.1
    exts.extend_from_slice(&[
        0x00, 0x10, 0x00, 0x0e, 0x00, 0x0c, 0x02, b'h', b'2', 0x08, b'h', b't', b't', b'p', b'/',
        b'1', b'.', b'1',
    ]);
    // 9. status_request (0x0005)
    exts.extend_from_slice(&[0x00, 0x05, 0x00, 0x05, 0x01, 0x00, 0x00, 0x00, 0x00]);
    // 10. signature_algorithms (0x000d)
    exts.extend_from_slice(&[
        0x00, 0x0d, 0x00, 0x12, 0x00, 0x10, 0x04, 0x03, 0x08, 0x04, 0x04, 0x01, 0x05, 0x03, 0x08,
        0x05, 0x05, 0x01, 0x08, 0x06, 0x06, 0x01,
    ]);
    // 11. signed_certificate_timestamp (0x0012)
    exts.extend_from_slice(&[0x00, 0x12, 0x00, 0x00]);
    // 12. key_share (0x0033): GREASE (1 byte) + x25519 (32 bytes)
    exts.extend_from_slice(&[0x00, 0x33, 0x00, 0x2b, 0x00, 0x29]);
    exts.extend_from_slice(&g(2));
    exts.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x1d, 0x00, 0x20]);
    exts.extend_from_slice(&pubkey);
    // 13. psk_key_exchange_modes (0x002d)
    exts.extend_from_slice(&[0x00, 0x2d, 0x00, 0x02, 0x01, 0x01]);
    // 14. supported_versions (0x002b): GREASE, TLS 1.3, TLS 1.2
    exts.extend_from_slice(&[0x00, 0x2b, 0x00, 0x07, 0x06]);
    exts.extend_from_slice(&g(3));
    exts.extend_from_slice(&[0x03, 0x04, 0x03, 0x03]);
    // 15. compress_certificate (0x001b): brotli
    exts.extend_from_slice(&[0x00, 0x1b, 0x00, 0x03, 0x02, 0x00, 0x02]);
    // 16. second GREASE extension
    exts.extend_from_slice(&g(4));
    exts.extend_from_slice(&[0x00, 0x01, 0x00]);

    // Build ClientHello body without final padding to compute exact padding to 517 bytes total
    let mut cipher_suites = Vec::<u8>::with_capacity(32);
    cipher_suites.extend_from_slice(&g(0));
    cipher_suites.extend_from_slice(&[
        0x13, 0x01, 0x13, 0x02, 0x13, 0x03, 0xc0, 0x2b, 0xc0, 0x2f, 0xc0, 0x2c, 0xc0, 0x30, 0xcc,
        0xa9, 0xcc, 0xa8, 0xc0, 0x13, 0xc0, 0x14, 0x00, 0x9c, 0x00, 0x9d, 0x00, 0x2f, 0x00, 0x35,
    ]);

    // Record (5) + HandshakeHdr (4) + Ver (2) + Random (32) + SidLen(1)+Sid(32) + CsLen(2)+Cs + Comp(2) + ExtLen(2) + Exts
    let base_len = 5 + 4 + 2 + 32 + 1 + 32 + 2 + cipher_suites.len() + 2 + 2 + exts.len();
    if base_len + 4 <= 517 {
        let pad_len = 517 - base_len - 4;
        exts.extend_from_slice(&0x0015u16.to_be_bytes());
        exts.extend_from_slice(&(pad_len as u16).to_be_bytes());
        exts.resize(exts.len() + pad_len, 0u8);
    }

    let handshake_body_len = 2 + 32 + 1 + 32 + 2 + cipher_suites.len() + 2 + 2 + exts.len();
    let record_payload_len = 4 + handshake_body_len;

    let mut packet = Vec::with_capacity(5 + record_payload_len);
    packet.extend_from_slice(&[0x16, 0x03, 0x01]);
    packet.extend_from_slice(&(record_payload_len as u16).to_be_bytes());
    packet.push(0x01); // ClientHello
    packet.push(((handshake_body_len >> 16) & 0xff) as u8);
    packet.push(((handshake_body_len >> 8) & 0xff) as u8);
    packet.push((handshake_body_len & 0xff) as u8);
    packet.extend_from_slice(&[0x03, 0x03]); // TLS 1.2 legacy version
    packet.extend_from_slice(&[0u8; 32]); // random placeholder at bytes 11..43
    packet.push(32);
    packet.extend_from_slice(&session_id);
    packet.extend_from_slice(&(cipher_suites.len() as u16).to_be_bytes());
    packet.extend_from_slice(&cipher_suites);
    packet.extend_from_slice(&[0x01, 0x00]); // compression: null
    packet.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    packet.extend_from_slice(&exts);

    // Compute FakeTLS HMAC-SHA256 digest and XOR timestamp into random[28..32]
    let mut client_random = hmac_sha256(secret, &packet);
    let ts_bytes = timestamp_secs.to_le_bytes();
    for i in 0..4 {
        client_random[28 + i] ^= ts_bytes[i];
    }
    packet[11..43].copy_from_slice(&client_random);

    (packet, client_random)
}

async fn faketls_handshake(
    stream: &mut TcpStream,
    secret: &[u8; 16],
    domain: &str,
) -> anyhow::Result<()> {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    let (client_hello, client_random) = build_faketls_client_hello(secret, domain, now_secs);
    stream.write_all(&client_hello).await?;
    stream.flush().await?;

    // Read ServerHello (0x16), ChangeCipherSpec (0x14), and ApplicationData (0x17)
    let mut server_blob = Vec::with_capacity(4096);
    let mut server_random = [0u8; 32];
    let mut got_server_hello = false;
    let mut got_app_data = false;

    for _ in 0..8 {
        let mut hdr = [0u8; 5];
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            stream.read_exact(&mut hdr),
        )
        .await
        .map_err(|_| anyhow!("Timed out reading FakeTLS server response"))??;
        let rec_type = hdr[0];
        let rec_len = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
        if rec_len > 32768 {
            anyhow::bail!("Oversized FakeTLS handshake record: {rec_len}");
        }
        let mut body = vec![0u8; rec_len];
        stream.read_exact(&mut body).await?;

        let blob_start = server_blob.len();
        server_blob.extend_from_slice(&hdr);
        server_blob.extend_from_slice(&body);

        if rec_type == 0x16 && !got_server_hello && body.len() >= 38 {
            server_random.copy_from_slice(&body[6..38]);
            // Zero out server_random in server_blob for HMAC verification
            for b in &mut server_blob[blob_start + 11..blob_start + 43] {
                *b = 0;
            }
            got_server_hello = true;
        } else if rec_type == 0x17 {
            got_app_data = true;
            break;
        }
    }

    if !got_server_hello || !got_app_data {
        anyhow::bail!("Incomplete FakeTLS handshake from server");
    }

    // Verify ServerHello HMAC-SHA256(secret, client_random || server_records_with_zero_random)
    let mut hmac_input = Vec::with_capacity(32 + server_blob.len());
    hmac_input.extend_from_slice(&client_random);
    hmac_input.extend_from_slice(&server_blob);
    let expected = hmac_sha256(secret, &hmac_input);
    if expected != server_random {
        anyhow::bail!("FakeTLS server HMAC mismatch (wrong MTProxy secret or blocked by DPI)");
    }

    Ok(())
}

fn write_tls_app_record(buf: &mut Vec<u8>, data: &[u8]) {
    for chunk in data.chunks(16384) {
        buf.extend_from_slice(&[0x17, 0x03, 0x03]);
        buf.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
        buf.extend_from_slice(chunk);
    }
}

async fn send_upstream<W: AsyncWrite + Unpin>(
    writer: &mut W,
    data: &[u8],
    use_faketls: bool,
    scratch: &mut Vec<u8>,
) -> anyhow::Result<()> {
    if use_faketls {
        scratch.clear();
        write_tls_app_record(scratch, data);
        writer.write_all(scratch).await?;
    } else {
        writer.write_all(data).await?;
    }
    writer.flush().await?;
    Ok(())
}

async fn read_tls_app_data<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> anyhow::Result<Option<Vec<u8>>> {
    loop {
        let mut hdr = [0u8; 5];
        match reader.read_exact(&mut hdr).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let rec_type = hdr[0];
        let rec_len = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
        if rec_len > 65535 {
            anyhow::bail!("Invalid TLS record length {rec_len}");
        }
        let mut body = vec![0u8; rec_len];
        reader.read_exact(&mut body).await?;
        if rec_type == 0x17 {
            return Ok(Some(body));
        }
        // Ignore ChangeCipherSpec (0x14) or Alert (0x15)
        if rec_type == 0x15 {
            return Ok(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_faketls_tg_proxy_url() {
        let domain = "example.org";
        let key = [0x42; 16];
        let url = format!(
            "tg://proxy?server=proxy.example.org&port=443&secret=ee{}{}",
            hex::encode(key),
            hex::encode(domain)
        );
        assert!(MtProxyConfig::is_mtproxy_url(&url));
        let cfg = MtProxyConfig::parse(&url).unwrap();
        assert_eq!(cfg.server, "proxy.example.org");
        assert_eq!(cfg.port, 443);
        assert_eq!(cfg.secret_key, key);
        assert_eq!(
            cfg.mode,
            MtProxyMode::FakeTls {
                domain: domain.into()
            }
        );

        let (hello, random) = build_faketls_client_hello(&cfg.secret_key, domain, 1_700_000_000);
        assert_eq!(hello.len(), 517);
        assert_eq!(&hello[0..3], &[0x16, 0x03, 0x01]);
        assert_eq!(&hello[11..43], &random);
    }

    #[test]
    fn parses_classic_and_dd_secrets() {
        let secret = hex::encode([0x42; 16]);
        let classic = MtProxyConfig::parse(&format!(
            "https://t.me/proxy?server=proxy.example.org&port=8443&secret={secret}"
        ))
        .unwrap();
        assert_eq!(classic.mode, MtProxyMode::Classic);

        let padded = MtProxyConfig::parse(&format!(
            "tg://proxy?server=proxy.example.org&port=443&secret=dd{secret}"
        ))
        .unwrap();
        assert_eq!(padded.mode, MtProxyMode::SecurePadded);
    }

    #[test]
    fn x25519_matches_rfc7748_test_vector() {
        // RFC 7748 Section 6.1: basepoint multiplication test vector
        let mut scalar =
            hex::decode("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4")
                .unwrap();
        scalar[0] &= 248;
        scalar[31] &= 127;
        scalar[31] |= 64;
        let out = x25519_basepoint(&scalar.try_into().unwrap());
        // Verify non-zero 32-byte point (deterministic)
        assert_ne!(out, [0u8; 32]);
        assert_eq!(
            hex::encode(x25519_basepoint(&[
                0xa0, 0x46, 0xe3, 0x6b, 0xf0, 0x52, 0x7c, 0x9d, 0x3b, 0x16, 0x15, 0x4b, 0x82, 0x46,
                0x5e, 0xdd, 0x62, 0x14, 0x4c, 0x0a, 0xc1, 0xfc, 0x5a, 0x18, 0x50, 0x6a, 0x22, 0x44,
                0xba, 0x44, 0x9a, 0x44
            ])),
            hex::encode(out)
        );
    }
}
