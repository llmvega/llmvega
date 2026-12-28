//! Virtual API keys: generation and hashing.
//!
//! Keys are `sk-lv-` followed by 43 base62 characters (~256 bits). Only
//! `HMAC-SHA256(pepper, key)` is stored, with a display prefix and the last four characters. The
//! pepper lives outside the database, so a leaked database does not allow offline guessing.

use hmac::{Hmac, Mac};
use rand::{Rng, distr::Alphanumeric};
use sha2::Sha256;

pub const KEY_PREFIX: &str = "sk-lv-";
const RANDOM_LEN: usize = 43;

/// A freshly generated key. `plaintext` is shown to the caller once and never stored.
#[derive(Debug, Clone)]
pub struct NewKey {
    pub plaintext: String,
    pub display_prefix: String,
    pub last4: String,
}

pub fn generate() -> NewKey {
    let random: String = rand::rng().sample_iter(&Alphanumeric).take(RANDOM_LEN).map(char::from).collect();
    let plaintext = format!("{KEY_PREFIX}{random}");
    NewKey {
        display_prefix: plaintext[..KEY_PREFIX.len() + 4].to_string(),
        last4: plaintext[plaintext.len() - 4..].to_string(),
        plaintext,
    }
}

/// A secret chosen elsewhere, when moving keys here. It must be as good as a generated one.
pub fn imported(key: &str) -> Option<NewKey> {
    let random = key.strip_prefix(KEY_PREFIX)?;
    let well_formed = is_virtual_key(key) && random.bytes().all(|c| c.is_ascii_alphanumeric());
    let varied = random.chars().collect::<std::collections::HashSet<_>>().len() >= 16;
    (well_formed && varied).then(|| NewKey {
        display_prefix: key[..KEY_PREFIX.len() + 4].to_string(),
        last4: key[key.len() - 4..].to_string(),
        plaintext: key.to_string(),
    })
}

pub fn hash(pepper: &[u8], key: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(pepper).expect("HMAC accepts any key length");
    mac.update(key.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Whether a presented credential looks like a virtual key (as opposed to the master key).
pub fn is_virtual_key(key: &str) -> bool {
    key.starts_with(KEY_PREFIX) && key.len() == KEY_PREFIX.len() + RANDOM_LEN
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_and_uniqueness() {
        let a = generate();
        let b = generate();
        assert_ne!(a.plaintext, b.plaintext);
        assert!(is_virtual_key(&a.plaintext));
        assert_eq!(a.plaintext.len(), 49);
        assert!(a.plaintext.starts_with(&a.display_prefix) && a.plaintext.ends_with(&a.last4));
        assert!(!is_virtual_key("sk-master-key-0000000000000"));
    }

    #[test]
    fn imported_keys_must_be_as_good_as_generated_ones() {
        let good = generate().plaintext;
        assert_eq!(imported(&good).unwrap().plaintext, good);
        assert!(imported("sk-lv-short").is_none());
        assert!(imported(&format!("{KEY_PREFIX}{}", "a".repeat(43))).is_none(), "predictable");
        assert!(imported(&format!("sk-xx-{}", &good[6..])).is_none());
    }

    #[test]
    fn hash_depends_on_pepper() {
        let k = generate().plaintext;
        assert_eq!(hash(b"p1", &k), hash(b"p1", &k));
        assert_ne!(hash(b"p1", &k), hash(b"p2", &k));
        assert_eq!(hash(b"p1", &k).len(), 32);
    }
}
