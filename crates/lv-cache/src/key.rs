//! Cache keys and the form entries take.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Raised when what goes into a key changes, so that old entries are simply never found.
const KEY_VERSION: &[u8] = b"llmvega-cache-v1";

/// JSON with object keys in order, so that the same request hashes the same however it was written.
pub fn canonical(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// Hashes the parts of a key. Each part is written with its length, so that no two different lists
/// of parts run together into the same bytes.
pub struct Hasher(blake3::Hasher);

impl Hasher {
    /// With a secret, someone reading the backend cannot test whether a given prompt was asked.
    pub fn new(secret: Option<&[u8]>) -> Self {
        let mut hasher = match secret {
            Some(secret) => blake3::Hasher::new_keyed(blake3::hash(secret).as_bytes()),
            None => blake3::Hasher::new(),
        };
        hasher.update(KEY_VERSION);
        Self(hasher)
    }

    pub fn part(mut self, bytes: &[u8]) -> Self {
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
        self
    }

    pub fn finish(self) -> String {
        self.0.finalize().to_hex().to_string()
    }
}

fn valid_namespace(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace.len() <= 128
        && !namespace.starts_with('.')
        && namespace.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
}

/// A key is `namespace/hash`. Keys can arrive from outside and become file names, so nothing else
/// is accepted, and in particular nothing that climbs out of a directory or means something to `SCAN`.
pub fn valid_key(key: &str) -> bool {
    key.split_once('/').is_some_and(|(namespace, hash)| {
        valid_namespace(namespace)
            && !hash.is_empty()
            && hash.len() <= 128
            && hash.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// Empty, for everything, or a namespace.
pub fn valid_prefix(prefix: &str) -> bool {
    prefix.is_empty() || valid_namespace(prefix)
}

/// The namespace a key is filed under, without any sub-namespace a request chose.
pub fn namespace_of_key(key: &str) -> Option<&str> {
    let (namespace, _) = key.split_once('/').filter(|_| valid_key(key))?;
    Some(namespace.split('.').next().unwrap_or(namespace))
}

/// Whether a stored namespace falls under a prefix being removed: itself, or `prefix.sub`.
pub(crate) fn under_prefix(namespace: &str, prefix: &str) -> bool {
    prefix.is_empty() || namespace == prefix || namespace.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('.'))
}

/// What is known about a cached response besides its bytes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EntryInfo {
    pub content_type: String,
    /// Seconds since the epoch.
    pub created_at: i64,
    pub model_group: String,
    /// What serving this again saves.
    pub tokens: u64,
    /// Decimal text, as money is.
    pub cost: Option<String>,
}

/// A cached response: the length of the information, the information, then the body.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub info: EntryInfo,
    pub body: Vec<u8>,
}

impl Entry {
    pub fn encode(&self) -> Vec<u8> {
        let info = serde_json::to_vec(&self.info).unwrap_or_default();
        let mut out = Vec::with_capacity(4 + info.len() + self.body.len());
        out.extend_from_slice(&(info.len() as u32).to_le_bytes());
        out.extend_from_slice(&info);
        out.extend_from_slice(&self.body);
        out
    }

    /// `None` for anything that is not an entry: a miss, rather than an answer made of garbage.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let length = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
        let info = bytes.get(4..4usize.checked_add(length)?)?;
        Some(Self { info: serde_json::from_slice(info).ok()?, body: bytes[4 + length..].to_vec() })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_order_of_fields_does_not_matter_but_the_order_of_items_does() {
        let a = json!({"b": 1, "a": {"y": [1, 2], "x": "é\"q"}});
        let b = json!({"a": {"x": "é\"q", "y": [1, 2]}, "b": 1});
        assert_eq!(canonical(&a), canonical(&b));
        assert_eq!(canonical(&a), r#"{"a":{"x":"é\"q","y":[1,2]},"b":1}"#);
        assert_ne!(canonical(&json!([1, 2])), canonical(&json!([2, 1])));
    }

    #[test]
    fn parts_cannot_run_together() {
        let hash = |parts: &[&str]| parts.iter().fold(Hasher::new(None), |h, p| h.part(p.as_bytes())).finish();
        assert_eq!(hash(&["ab", "c"]), hash(&["ab", "c"]));
        assert_ne!(hash(&["ab", "c"]), hash(&["a", "bc"]));
    }

    #[test]
    fn a_secret_changes_every_key() {
        let hash = |secret: Option<&[u8]>| Hasher::new(secret).part(b"prompt").finish();
        assert_ne!(hash(None), hash(Some(b"one")));
        assert_ne!(hash(Some(b"one")), hash(Some(b"two")));
        assert_eq!(hash(Some(b"one")), hash(Some(b"one")));
    }

    #[test]
    fn keys_cannot_climb_out_of_a_directory() {
        for good in ["team-1/abc", "team-1.sub-2/abc", "shared/0f"] {
            assert!(valid_key(good), "{good}");
        }
        for bad in
            ["", "abc", "/abc", "team/", "../x/abc", "team/../abc", "a/b/c", ".hidden/abc", "a*/b", "a/b*", "a/b\n"]
        {
            assert!(!valid_key(bad), "{bad}");
        }
        assert!(valid_prefix("") && valid_prefix("team-1"));
        for bad in ["..", "a/b", "a*", "."] {
            assert!(!valid_prefix(bad), "{bad}");
        }
    }

    #[test]
    fn a_keys_namespace_is_its_tenant() {
        assert_eq!(namespace_of_key("team-1.sub-2/abc"), Some("team-1"));
        assert_eq!(namespace_of_key("team-1/abc"), Some("team-1"));
        assert_eq!(namespace_of_key("../abc"), None);
        assert!(under_prefix("team-1", "team-1") && under_prefix("team-1.sub", "team-1") && under_prefix("x", ""));
        assert!(!under_prefix("team-12", "team-1"), "another team whose id starts the same");
    }

    #[test]
    fn entries_survive_the_trip_and_garbage_does_not_pass_for_one() {
        let entry = Entry {
            info: EntryInfo { content_type: "application/json".into(), created_at: 5, tokens: 9, ..Default::default() },
            body: b"{\"a\":1}".to_vec(),
        };
        assert_eq!(Entry::decode(&entry.encode()), Some(entry.clone()));
        assert_eq!(Entry::decode(b""), None);
        assert_eq!(Entry::decode(&[255, 255, 255, 255, 1]), None);
        assert_eq!(Entry::decode(&[2, 0, 0, 0, b'n', b'o']), None);
    }
}
