//! Encryption of what must be readable again but must not be readable from a leaked store.
//!
//! [`Keyring`] is for secrets kept in the database: each value gets its own data key, itself
//! encrypted under a named key-encryption key held outside the database, so those keys can be
//! replaced by re-wrapping (`llmvega rotate-secrets`). [`seal`] is for short-lived values such as
//! shared cache entries, with a key derived from the pepper. Either way `context` names what a value
//! belongs to, and a value copied onto another row does not open.

use std::collections::HashMap;

use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{Aead, AeadCore, OsRng, Payload},
};
use lv_config::Config;
use lv_store::keys;

const NONCE_LEN: usize = 12;

fn cipher(pepper: &[u8], context: &str) -> Option<ChaCha20Poly1305> {
    ChaCha20Poly1305::new_from_slice(&keys::hash(pepper, &format!("seal:{context}"))).ok()
}

pub(crate) fn seal(pepper: &[u8], context: &str, plain: &[u8]) -> Option<Vec<u8>> {
    let cipher = cipher(pepper, context)?;
    let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
    let sealed = cipher.encrypt(&nonce, plain).ok()?;
    Some([nonce.as_slice(), &sealed].concat())
}

pub(crate) fn open(pepper: &[u8], context: &str, data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < NONCE_LEN {
        return None;
    }
    let (nonce, sealed) = data.split_at(NONCE_LEN);
    cipher(pepper, context)?.decrypt(Nonce::from_slice(nonce), sealed).ok()
}

const FORMAT: [u8; 3] = *b"lv1";
const WRAPPED_KEY_LEN: usize = NONCE_LEN + 32 + 16;

/// The key-encryption keys this gateway holds, and which one new values use.
pub(crate) struct Keyring {
    active: String,
    keys: HashMap<String, ChaCha20Poly1305>,
}

fn key_from(material: &[u8]) -> Option<ChaCha20Poly1305> {
    ChaCha20Poly1305::new_from_slice(&keys::hash(material, "key-encryption-key")).ok()
}

fn encrypt(cipher: &ChaCha20Poly1305, context: &str, plain: &[u8]) -> Option<Vec<u8>> {
    let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
    let sealed = cipher.encrypt(&nonce, Payload { msg: plain, aad: context.as_bytes() }).ok()?;
    Some([nonce.as_slice(), &sealed].concat())
}

fn decrypt(cipher: &ChaCha20Poly1305, context: &str, data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < NONCE_LEN {
        return None;
    }
    let (nonce, sealed) = data.split_at(NONCE_LEN);
    cipher.decrypt(Nonce::from_slice(nonce), Payload { msg: sealed, aad: context.as_bytes() }).ok()
}

impl Keyring {
    /// The keys in `secrets`, or without that section one derived from the pepper.
    pub(crate) fn from_config(cfg: &Config) -> Option<Self> {
        match &cfg.secrets {
            Some(secrets) => {
                let keys = secrets
                    .keys
                    .iter()
                    .map(|(id, value)| Some((id.clone(), key_from(value.as_bytes())?)))
                    .collect::<Option<HashMap<_, _>>>()?;
                Some(Self { active: secrets.active.clone(), keys })
            }
            None => {
                let key = key_from(cfg.auth.key_pepper.as_ref()?.as_bytes())?;
                Some(Self { active: "pepper".into(), keys: HashMap::from([("pepper".to_string(), key)]) })
            }
        }
    }

    pub(crate) fn seal(&self, context: &str, plain: &[u8]) -> Option<Vec<u8>> {
        let data_key = ChaCha20Poly1305::generate_key(&mut OsRng);
        let content = encrypt(&ChaCha20Poly1305::new(&data_key), context, plain)?;
        let wrapped = encrypt(self.keys.get(&self.active)?, context, data_key.as_slice())?;
        let id = self.active.as_bytes();
        let mut out = Vec::with_capacity(FORMAT.len() + 1 + id.len() + wrapped.len() + content.len());
        out.extend_from_slice(&FORMAT);
        out.push(u8::try_from(id.len()).ok()?);
        out.extend_from_slice(id);
        out.extend_from_slice(&wrapped);
        out.extend_from_slice(&content);
        Some(out)
    }

    pub(crate) fn open(&self, context: &str, data: &[u8]) -> Option<Vec<u8>> {
        let rest = data.strip_prefix(&FORMAT)?;
        let (id_len, rest) = rest.split_first()?;
        if rest.len() < *id_len as usize + WRAPPED_KEY_LEN {
            return None;
        }
        let (id, rest) = rest.split_at(*id_len as usize);
        let (wrapped, content) = rest.split_at(WRAPPED_KEY_LEN);
        let key = self.keys.get(std::str::from_utf8(id).ok()?)?;
        let data_key = decrypt(key, context, wrapped)?;
        decrypt(&ChaCha20Poly1305::new_from_slice(&data_key).ok()?, context, content)
    }

    /// The same value under the active key.
    pub(crate) fn rewrap(&self, context: &str, data: &[u8]) -> Option<Vec<u8>> {
        self.seal(context, &self.open(context, data)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring(active: &str, ids: &[&str]) -> Keyring {
        let keys =
            ids.iter().map(|id| (id.to_string(), key_from(format!("material-{id}").as_bytes()).unwrap())).collect();
        Keyring { active: active.into(), keys }
    }

    #[test]
    fn each_value_has_its_own_key_under_a_named_one() {
        let one = ring("k1", &["k1"]);
        let a = one.seal("row:1", b"secret").unwrap();
        let b = one.seal("row:1", b"secret").unwrap();
        assert_ne!(a, b);
        assert!(!a.windows(6).any(|w| w == b"secret"));
        assert_eq!(one.open("row:1", &a).unwrap(), b"secret");
        assert!(one.open("row:2", &a).is_none(), "another row");
        assert!(ring("k2", &["k2"]).open("row:1", &a).is_none(), "another key");
        assert!(one.open("row:1", b"lv1").is_none() && one.open("row:1", b"junk").is_none());
        for at in [5, a.len() / 2, a.len() - 1] {
            let mut tampered = a.clone();
            tampered[at] ^= 1;
            assert!(one.open("row:1", &tampered).is_none(), "byte {at}");
        }
    }

    #[test]
    fn values_move_to_a_new_key() {
        let old = ring("k1", &["k1"]);
        let sealed = old.seal("row:1", b"secret").unwrap();
        let both = ring("k2", &["k1", "k2"]);
        assert_eq!(both.open("row:1", &sealed).unwrap(), b"secret", "the old key still reads");
        let moved = both.rewrap("row:1", &sealed).unwrap();
        assert_eq!(ring("k2", &["k2"]).open("row:1", &moved).unwrap(), b"secret", "without the old key");
        assert!(old.open("row:1", &moved).is_none());
    }

    #[test]
    fn values_open_only_where_they_were_sealed() {
        let sealed = seal(b"pepper", "team_model:1", b"secret").unwrap();
        assert!(!sealed.windows(6).any(|w| w == b"secret"));
        assert_eq!(open(b"pepper", "team_model:1", &sealed).unwrap(), b"secret");
        assert!(open(b"pepper", "team_model:2", &sealed).is_none(), "another row");
        assert!(open(b"other", "team_model:1", &sealed).is_none(), "another pepper");
        assert!(open(b"pepper", "team_model:1", b"short").is_none());
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(open(b"pepper", "team_model:1", &tampered).is_none());
    }
}
