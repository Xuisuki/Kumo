use crate::keychain::{ACCOUNT_SESSION, SecretError, SecretStore};
use grammers_session::types::{
    ChannelState, DcOption, PeerId, PeerInfo, UpdateState, UpdatesState,
};
use grammers_session::{BoxFuture, Session, SessionData};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::net::{SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredDcOption {
    id: i32,
    ipv4: SocketAddrV4,
    ipv6: SocketAddrV6,
    auth_key_hex: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredChannelState {
    id: i64,
    pts: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredUpdatesState {
    pts: i32,
    qts: i32,
    date: i32,
    seq: i32,
    channels: Vec<StoredChannelState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSession {
    version: u32,
    home_dc: i32,
    dc_options: Vec<StoredDcOption>,
    updates_state: StoredUpdatesState,
}

impl StoredSession {
    fn from_data(data: &SessionData) -> Self {
        let mut dc_options: Vec<StoredDcOption> = data
            .dc_options
            .values()
            .map(|dc| StoredDcOption {
                id: dc.id,
                ipv4: dc.ipv4,
                ipv6: dc.ipv6,
                auth_key_hex: dc.auth_key.map(hex::encode),
            })
            .collect();
        dc_options.sort_by_key(|d| d.id);

        Self {
            version: 1,
            home_dc: data.home_dc,
            dc_options,
            updates_state: StoredUpdatesState {
                pts: data.updates_state.pts,
                qts: data.updates_state.qts,
                date: data.updates_state.date,
                seq: data.updates_state.seq,
                channels: data
                    .updates_state
                    .channels
                    .iter()
                    .map(|c| StoredChannelState {
                        id: c.id,
                        pts: c.pts,
                    })
                    .collect(),
            },
        }
    }

    fn into_data(self) -> SessionData {
        let mut data = SessionData {
            home_dc: self.home_dc,
            dc_options: HashMap::new(),
            peer_infos: HashMap::new(),
            updates_state: UpdatesState {
                pts: self.updates_state.pts,
                qts: self.updates_state.qts,
                date: self.updates_state.date,
                seq: self.updates_state.seq,
                channels: self
                    .updates_state
                    .channels
                    .into_iter()
                    .map(|c| ChannelState {
                        id: c.id,
                        pts: c.pts,
                    })
                    .collect(),
            },
        };
        // Start from default DC options so statically known DCs are always present,
        // then overlay saved options (including auth keys).
        let defaults = SessionData::default();
        data.dc_options = defaults.dc_options;
        for dc in self.dc_options {
            let auth_key = dc.auth_key_hex.and_then(|h| {
                let bytes = hex::decode(h).ok()?;
                let arr: [u8; 256] = bytes.try_into().ok()?;
                Some(arr)
            });
            data.dc_options.insert(
                dc.id,
                DcOption {
                    id: dc.id,
                    ipv4: dc.ipv4,
                    ipv6: dc.ipv6,
                    auth_key,
                },
            );
        }
        data
    }
}

#[derive(Debug)]
pub enum KeychainSessionError {
    Poisoned,
    Secret(SecretError),
    Serde(serde_json::Error),
}

impl fmt::Display for KeychainSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Poisoned => write!(f, "session mutex poisoned"),
            Self::Secret(e) => write!(f, "secret store error: {e}"),
            Self::Serde(e) => write!(f, "session serialization error: {e}"),
        }
    }
}

impl std::error::Error for KeychainSessionError {}

/// Telegram MTProto session persisted directly inside macOS Keychain (or any `SecretStore`).
pub struct KeychainSession {
    store: Arc<dyn SecretStore>,
    account: String,
    data: Mutex<SessionData>,
}

impl KeychainSession {
    pub fn load(store: Arc<dyn SecretStore>) -> Result<Self, KeychainSessionError> {
        Self::load_account(store, ACCOUNT_SESSION)
    }

    pub fn load_account(
        store: Arc<dyn SecretStore>,
        account: impl Into<String>,
    ) -> Result<Self, KeychainSessionError> {
        let account = account.into();
        let data = match store
            .get_bytes(&account)
            .map_err(KeychainSessionError::Secret)?
        {
            Some(bytes) if !bytes.is_empty() => {
                let stored: StoredSession =
                    serde_json::from_slice(&bytes).map_err(KeychainSessionError::Serde)?;
                stored.into_data()
            }
            _ => SessionData::default(),
        };
        Ok(Self {
            store,
            account,
            data: Mutex::new(data),
        })
    }

    pub fn fresh(store: Arc<dyn SecretStore>) -> Self {
        Self {
            store,
            account: ACCOUNT_SESSION.to_string(),
            data: Mutex::new(SessionData::default()),
        }
    }

    /// Persist current session state to the backing `SecretStore` (macOS Keychain).
    pub fn persist(&self) -> Result<(), KeychainSessionError> {
        let stored = {
            let guard = self
                .data
                .lock()
                .map_err(|_| KeychainSessionError::Poisoned)?;
            StoredSession::from_data(&guard)
        };
        let bytes = serde_json::to_vec(&stored).map_err(KeychainSessionError::Serde)?;
        self.store
            .set_bytes(&self.account, &bytes)
            .map_err(KeychainSessionError::Secret)?;
        Ok(())
    }

    pub fn clear(&self) -> Result<(), KeychainSessionError> {
        {
            let mut guard = self
                .data
                .lock()
                .map_err(|_| KeychainSessionError::Poisoned)?;
            *guard = SessionData::default();
        }
        self.store
            .delete(&self.account)
            .map_err(KeychainSessionError::Secret)?;
        Ok(())
    }

    pub fn has_auth_key(&self) -> bool {
        self.data
            .lock()
            .ok()
            .is_some_and(|d| d.dc_options.values().any(|dc| dc.auth_key.is_some()))
    }

    /// Returns a map from Telegram DC IP addresses (IPv4 & IPv6) to their numeric DC IDs.
    /// Used by the local MTProxy bridge to set the Obfuscated2 target `dc_id`.
    pub fn dc_ip_map(&self) -> HashMap<std::net::IpAddr, i16> {
        let mut map = HashMap::new();
        // Always seed with statically known production DC defaults first
        for dc in SessionData::default().dc_options.values() {
            map.insert(std::net::IpAddr::V4(*dc.ipv4.ip()), dc.id as i16);
            map.insert(std::net::IpAddr::V6(*dc.ipv6.ip()), dc.id as i16);
        }
        // Overlay any dynamic DC options learned in this session
        if let Ok(guard) = self.data.lock() {
            for dc in guard.dc_options.values() {
                map.insert(std::net::IpAddr::V4(*dc.ipv4.ip()), dc.id as i16);
                map.insert(std::net::IpAddr::V6(*dc.ipv6.ip()), dc.id as i16);
            }
        }
        map
    }
}

impl Session for KeychainSession {
    type Error = KeychainSessionError;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        Ok(self
            .data
            .lock()
            .map_err(|_| KeychainSessionError::Poisoned)?
            .home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            {
                let mut guard = self
                    .data
                    .lock()
                    .map_err(|_| KeychainSessionError::Poisoned)?;
                guard.home_dc = dc_id;
            }
            self.persist()
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        Ok(self
            .data
            .lock()
            .map_err(|_| KeychainSessionError::Poisoned)?
            .dc_options
            .get(&dc_id)
            .cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Self::Error>> {
        let dc_option = dc_option.clone();
        Box::pin(async move {
            let should_persist = {
                let mut guard = self
                    .data
                    .lock()
                    .map_err(|_| KeychainSessionError::Poisoned)?;
                let changed = guard.dc_options.get(&dc_option.id) != Some(&dc_option);
                guard.dc_options.insert(dc_option.id, dc_option);
                changed
            };
            if should_persist {
                self.persist()?;
            }
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        Box::pin(async move {
            Ok(self
                .data
                .lock()
                .map_err(|_| KeychainSessionError::Poisoned)?
                .peer_infos
                .get(&peer)
                .cloned())
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let mut guard = self
                .data
                .lock()
                .map_err(|_| KeychainSessionError::Poisoned)?;
            guard
                .peer_infos
                .entry(peer.id())
                .or_insert_with(|| peer.clone())
                .extend_info(&peer);
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        Box::pin(async move {
            Ok(self
                .data
                .lock()
                .map_err(|_| KeychainSessionError::Poisoned)?
                .updates_state
                .clone())
        })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            {
                let mut data = self
                    .data
                    .lock()
                    .map_err(|_| KeychainSessionError::Poisoned)?;
                match update {
                    UpdateState::All(updates_state) => {
                        data.updates_state = updates_state;
                    }
                    UpdateState::Primary { pts, date, seq } => {
                        data.updates_state.pts = pts;
                        data.updates_state.date = date;
                        data.updates_state.seq = seq;
                    }
                    UpdateState::Secondary { qts } => {
                        data.updates_state.qts = qts;
                    }
                    UpdateState::Channel { id, pts } => {
                        data.updates_state.channels.retain(|c| c.id != id);
                        data.updates_state.channels.push(ChannelState { id, pts });
                    }
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keychain::MemorySecretStore;

    #[tokio::test]
    async fn keychain_session_roundtrip() {
        let store = Arc::new(MemorySecretStore::default());
        let session = KeychainSession::load(store.clone()).unwrap();
        assert!(!session.has_auth_key());

        session.set_home_dc_id(4).await.unwrap();
        let mut dc4 = session.dc_option(4).unwrap().unwrap();
        dc4.auth_key = Some([0xABu8; 256]);
        session.set_dc_option(&dc4).await.unwrap();
        assert!(session.has_auth_key());

        // Reload from store
        let reloaded = KeychainSession::load(store).unwrap();
        assert_eq!(reloaded.home_dc_id().unwrap(), 4);
        assert_eq!(
            reloaded.dc_option(4).unwrap().unwrap().auth_key,
            Some([0xABu8; 256])
        );
    }
}
