use std::{
    fmt,
    net::{SocketAddrV4, SocketAddrV6},
};

use grammers_client::session::{SessionData, storages::MemorySession, types::DcOption};
use kit_crypto::{CryptoError, Key};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// The signed-in account, to store between runs. Whoever has it can use the account, so it leaves this
/// type only sealed.
#[derive(Clone)]
pub struct SavedSession {
    dc: i32,
    ipv4: SocketAddrV4,
    ipv6: SocketAddrV6,
    /// On the heap, so that moving the session leaves no copy behind.
    key: Box<Zeroizing<[u8; 256]>>,
}

impl fmt::Debug for SavedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedSession").finish_non_exhaustive()
    }
}

/// What is sealed.
#[derive(Serialize, Deserialize)]
struct Stored {
    /// The version of this format.
    v: u8,
    dc: i32,
    ipv4: SocketAddrV4,
    ipv6: SocketAddrV6,
    key: Zeroizing<Vec<u8>>,
}

const VERSION: u8 = 1;

impl SavedSession {
    /// The session of `session`; `None` before the first connection.
    pub(crate) fn of(option: &DcOption) -> Option<Self> {
        Some(Self {
            dc: option.id,
            ipv4: option.ipv4,
            ipv6: option.ipv6,
            key: Box::new(Zeroizing::new(option.auth_key?)),
        })
    }

    pub(crate) fn restore(&self) -> MemorySession {
        let mut data = SessionData {
            home_dc: self.dc,
            ..SessionData::default()
        };
        let option = DcOption {
            id: self.dc,
            ipv4: self.ipv4,
            ipv6: self.ipv6,
            auth_key: Some(**self.key),
        };
        data.dc_options.insert(self.dc, option);
        data.into()
    }

    /// The session, sealed with `key`. `aad` names the row it is stored in: elsewhere it does not open.
    ///
    /// # Errors
    ///
    /// [`CryptoError::Randomness`] when the system has no random bytes.
    pub fn seal(&self, key: &Key, aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let stored = Stored {
            v: VERSION,
            dc: self.dc,
            ipv4: self.ipv4,
            ipv6: self.ipv6,
            key: Zeroizing::new(self.key.to_vec()),
        };
        // Numbers, addresses and bytes always serialize. Room for all of it, so that no copy is left
        // behind by a buffer that grows.
        let mut plain = Zeroizing::new(Vec::with_capacity(2_048));
        serde_json::to_writer(&mut *plain, &stored).map_err(|_| CryptoError::Seal)?;
        kit_crypto::seal(key, aad, &plain)
    }

    /// Opens what [`SavedSession::seal`] gave.
    ///
    /// # Errors
    ///
    /// [`CryptoError::Open`] for another key, another `aad`, or anything that is not a session.
    pub fn open(key: &Key, aad: &[u8], sealed: &[u8]) -> Result<Self, CryptoError> {
        let plain = Zeroizing::new(kit_crypto::open(key, aad, sealed)?);
        let stored: Stored = serde_json::from_slice(&plain).map_err(|_| CryptoError::Open)?;
        let bytes: [u8; 256] = stored
            .key
            .as_slice()
            .try_into()
            .map_err(|_| CryptoError::Open)?;
        if stored.v != VERSION {
            return Err(CryptoError::Open);
        }
        Ok(Self {
            dc: stored.dc,
            ipv4: stored.ipv4,
            ipv6: stored.ipv6,
            key: Box::new(Zeroizing::new(bytes)),
        })
    }
}

#[cfg(test)]
mod tests {
    use grammers_client::session::Session;

    use super::*;

    fn session() -> SavedSession {
        SavedSession::of(&DcOption {
            id: 4,
            ipv4: "149.154.167.92:443".parse().unwrap(),
            ipv6: "[2001:67c:4e8:f004::a]:443".parse().unwrap(),
            auth_key: Some([0xAB; 256]),
        })
        .unwrap()
    }

    #[test]
    fn a_sealed_session_opens_in_its_place_only() {
        let key = Key::from_bytes([1; 32]);
        let sealed = session().seal(&key, b"row 1").unwrap();
        let memory = SavedSession::open(&key, b"row 1", &sealed)
            .unwrap()
            .restore();
        assert_eq!(memory.home_dc_id().unwrap(), 4);
        let option = memory.dc_option(4).unwrap().unwrap();
        assert_eq!(option.auth_key, Some([0xAB; 256]));
        assert_eq!(option.ipv4.to_string(), "149.154.167.92:443");
        assert!(memory.dc_option(1).unwrap().unwrap().auth_key.is_none());

        assert!(SavedSession::open(&key, b"row 2", &sealed).is_err());
        let other = Key::from_bytes([2; 32]);
        assert!(SavedSession::open(&other, b"row 1", &sealed).is_err());
        let nonsense = kit_crypto::seal(&key, b"row 1", b"{}").unwrap();
        assert!(SavedSession::open(&key, b"row 1", &nonsense).is_err());
    }

    #[test]
    fn nothing_of_it_is_printed() {
        assert_eq!(format!("{:?}", session()), "SavedSession { .. }");
    }
}
