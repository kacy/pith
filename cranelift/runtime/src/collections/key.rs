//! Shared owned and borrowed key types for `Map` and `Set`.
//!
//! Both hash tables store `OwnedKey` entries and probe with borrowed `KeyRef`
//! values via `hashbrown::HashMap::entry_ref`, so lookups, membership tests,
//! removals, and overwrites never allocate an owned key copy. Only a missing
//! insert/add allocates via `From<&KeyRef> for OwnedKey`.

use hashbrown::Equivalent;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::OnceLock;

/// How a `Map` and a `Set` hash their keys: ahash, which is also hashbrown's
/// default, under keys picked at random once per process.
///
/// hashbrown's default leaves ahash on its built-in keys, so every pith program
/// hashed alike. strings chosen once to share a hash then did so everywhere, and
/// a 1.4 MB form of them held a server's core for twelve seconds. all of the keys
/// have to be secret: ahash multiplies string data by two of them, so changing
/// only the state a hash starts from leaves those strings equal.
#[derive(Clone, Copy, Default)]
pub(super) struct SeededState;

impl BuildHasher for SeededState {
    type Hasher = ahash::AHasher;

    #[inline(always)]
    fn build_hasher(&self) -> Self::Hasher {
        match HASH_KEYS.get() {
            Some(keys) => keys.build_hasher(),
            None => pick_hash_keys().build_hasher(),
        }
    }
}

static HASH_KEYS: OnceLock<ahash::RandomState> = OnceLock::new();

/// pick the keys from the randomness std keys its own maps with, or from the
/// value of `PITH_HASH_SEED`, which makes a run's map order repeatable. the
/// `pith` command sets it for the compiler: that input is the user's own code,
/// and the same code should build the same way every time.
#[cold]
#[inline(never)]
fn pick_hash_keys() -> &'static ahash::RandomState {
    HASH_KEYS.get_or_init(|| {
        // a value that is not a number is a fixed seed all the same
        let fixed = std::env::var("PITH_HASH_SEED").ok().map(|text| text.parse::<u64>().unwrap_or(0));
        let key = |n: u64| match fixed {
            Some(seed) => seed.wrapping_add(n),
            None => std::collections::hash_map::RandomState::new().hash_one(n),
        };
        ahash::RandomState::with_seeds(key(0), key(1), key(2), key(3))
    })
}

/// Maximum byte length stored inline inside [`OwnedKey`] without a heap allocation.
pub const INLINE_KEY_MAX: usize = 22;

/// Owned hash-table key / set element.
///
/// Integer, string, and bytes variants stay distinct so a collection never
/// mixes flavors; the constructor's flavor tag keeps each entry point in its
/// own flavor (see [`require_flavor`]).
///
/// String and bytes keys up to [`INLINE_KEY_MAX`] (22) bytes live inline in
/// the 24-byte enum itself, avoiding per-key heap allocation and pointer-chase
/// cache misses during probes and rehashes.
#[derive(Clone, Debug)]
pub enum OwnedKey {
    Int(i64),
    StringInline { len: u8, buf: [u8; INLINE_KEY_MAX] },
    StringHeap(Box<[u8]>),
    BytesInline { len: u8, buf: [u8; INLINE_KEY_MAX] },
    BytesHeap(Box<[u8]>),
}

const _: () = assert!(std::mem::size_of::<OwnedKey>() == 24);

impl OwnedKey {
    /// Build an owned string key, storing up to `INLINE_KEY_MAX` bytes inline.
    #[inline]
    pub fn string(bytes: &[u8]) -> Self {
        if bytes.len() <= INLINE_KEY_MAX {
            let mut buf = [0u8; INLINE_KEY_MAX];
            buf[..bytes.len()].copy_from_slice(bytes);
            OwnedKey::StringInline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            OwnedKey::StringHeap(bytes.into())
        }
    }

    /// Build an owned bytes key, storing up to `INLINE_KEY_MAX` bytes inline.
    #[inline]
    pub fn bytes(bytes: &[u8]) -> Self {
        if bytes.len() <= INLINE_KEY_MAX {
            let mut buf = [0u8; INLINE_KEY_MAX];
            buf[..bytes.len()].copy_from_slice(bytes);
            OwnedKey::BytesInline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            OwnedKey::BytesHeap(bytes.into())
        }
    }

    /// Borrow string key bytes when this key is a string variant.
    #[inline(always)]
    pub fn as_string_bytes(&self) -> Option<&[u8]> {
        match self {
            OwnedKey::StringInline { len, buf } => Some(&buf[..*len as usize]),
            OwnedKey::StringHeap(b) => Some(b),
            _ => None,
        }
    }

    /// Borrow bytes key data when this key is a bytes variant.
    #[inline(always)]
    pub fn as_bytes_slice(&self) -> Option<&[u8]> {
        match self {
            OwnedKey::BytesInline { len, buf } => Some(&buf[..*len as usize]),
            OwnedKey::BytesHeap(b) => Some(b),
            _ => None,
        }
    }
}

impl PartialEq for OwnedKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (OwnedKey::Int(a), OwnedKey::Int(b)) => a == b,
            (
                OwnedKey::StringInline { len: la, buf: ba },
                OwnedKey::StringInline { len: lb, buf: bb },
            ) => la == lb && ba[..*la as usize] == bb[..*lb as usize],
            (OwnedKey::StringHeap(a), OwnedKey::StringHeap(b)) => a == b,
            (
                OwnedKey::BytesInline { len: la, buf: ba },
                OwnedKey::BytesInline { len: lb, buf: bb },
            ) => la == lb && ba[..*la as usize] == bb[..*lb as usize],
            (OwnedKey::BytesHeap(a), OwnedKey::BytesHeap(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for OwnedKey {}

impl Hash for OwnedKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            OwnedKey::Int(n) => {
                0u8.hash(state);
                n.hash(state);
            }
            OwnedKey::StringInline { len, buf } => {
                1u8.hash(state);
                buf[..*len as usize].hash(state);
            }
            OwnedKey::StringHeap(bytes) => {
                1u8.hash(state);
                bytes.hash(state);
            }
            OwnedKey::BytesInline { len, buf } => {
                2u8.hash(state);
                buf[..*len as usize].hash(state);
            }
            OwnedKey::BytesHeap(bytes) => {
                2u8.hash(state);
                bytes.hash(state);
            }
        }
    }
}

/// Borrowed probe form of [`OwnedKey`].
///
/// The `Hash` implementation writes the exact same tag byte and slice bytes as
/// `OwnedKey`, so `hashbrown` probes match stored entries without allocating.
#[derive(Clone, Copy, Debug)]
pub enum KeyRef<'a> {
    Int(i64),
    Str(&'a [u8]),
    Bytes(&'a [u8]),
}

impl Hash for KeyRef<'_> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        match *self {
            KeyRef::Int(n) => {
                0u8.hash(state);
                n.hash(state);
            }
            KeyRef::Str(bytes) => {
                1u8.hash(state);
                bytes.hash(state);
            }
            KeyRef::Bytes(bytes) => {
                2u8.hash(state);
                bytes.hash(state);
            }
        }
    }
}

impl Equivalent<OwnedKey> for KeyRef<'_> {
    #[inline]
    fn equivalent(&self, key: &OwnedKey) -> bool {
        match (*self, key) {
            (KeyRef::Int(a), OwnedKey::Int(b)) => a == *b,
            (KeyRef::Str(a), OwnedKey::StringInline { len, buf }) => a == &buf[..*len as usize],
            (KeyRef::Str(a), OwnedKey::StringHeap(b)) => a == b.as_ref(),
            (KeyRef::Bytes(a), OwnedKey::BytesInline { len, buf }) => a == &buf[..*len as usize],
            (KeyRef::Bytes(a), OwnedKey::BytesHeap(b)) => a == b.as_ref(),
            _ => false,
        }
    }
}

/// Allocate the table's own copy of a borrowed key. Reached only when an insert
/// or set add misses; keys up to [`INLINE_KEY_MAX`] bytes stay inline.
impl From<&KeyRef<'_>> for OwnedKey {
    #[inline]
    fn from(key: &KeyRef<'_>) -> OwnedKey {
        match *key {
            KeyRef::Int(n) => OwnedKey::Int(n),
            KeyRef::Str(bytes) => OwnedKey::string(bytes),
            KeyRef::Bytes(bytes) => OwnedKey::bytes(bytes),
        }
    }
}

impl KeyRef<'_> {
    /// Format the key as text for traces and strict-miss diagnostics.
    pub(crate) fn display(&self) -> String {
        match *self {
            KeyRef::Int(n) => n.to_string(),
            KeyRef::Str(b) => format!("{:?}", String::from_utf8_lossy(b)),
            KeyRef::Bytes(b) => format!("bytes{:?}", b),
        }
    }
}

impl OwnedKey {
    /// Format the key as text for traces and strict-miss diagnostics.
    pub(crate) fn display(&self) -> String {
        match self {
            OwnedKey::Int(n) => n.to_string(),
            OwnedKey::StringInline { len, buf } => {
                format!("{:?}", String::from_utf8_lossy(&buf[..*len as usize]))
            }
            OwnedKey::StringHeap(b) => format!("{:?}", String::from_utf8_lossy(b)),
            OwnedKey::BytesInline { len, buf } => format!("bytes{:?}", &buf[..*len as usize]),
            OwnedKey::BytesHeap(b) => format!("bytes{:?}", b),
        }
    }
}

/// Key / element flavor tag stored on a `MapImpl` or `SetImpl`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyFlavor {
    Int,
    String,
    Bytes,
}

impl KeyFlavor {
    pub(crate) fn from_code(code: i32) -> KeyFlavor {
        match code {
            1 => KeyFlavor::String,
            2 => KeyFlavor::Bytes,
            _ => KeyFlavor::Int,
        }
    }
}

#[cold]
#[inline(never)]
pub(crate) fn flavor_mismatch_exit(
    container_noun: &str,
    field_noun: &str,
    actual: KeyFlavor,
    wanted: KeyFlavor,
    entry: &str,
) -> ! {
    runtime_fatal!(
        "{} called on a {} whose {} are {:?}, not {:?}",
        entry,
        container_noun,
        field_noun,
        actual,
        wanted
    );
}

/// Guard against reaching a bytes-flavored container through a non-bytes entry
/// point (or the reverse): mixing those flavors would reinterpret a bytes
/// handle as a c-string or vice versa (E254, issues #920 and #955).
#[inline(always)]
pub(crate) fn require_flavor(
    container_noun: &str,
    field_noun: &str,
    actual: KeyFlavor,
    wanted: KeyFlavor,
    entry: &str,
) {
    if actual == wanted || (actual != KeyFlavor::Bytes && wanted != KeyFlavor::Bytes) {
        return;
    }
    flavor_mismatch_exit(container_noun, field_noun, actual, wanted, entry);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;

    fn hash_of<T: Hash>(value: &T) -> u64 {
        let mut h = DefaultHasher::new();
        value.hash(&mut h);
        h.finish()
    }

    /// these strings end in one of ahash's built-in keys, which cancels the rest
    /// of the string out of the hash. under hashbrown's default hasher all of them
    /// hash alike, on every machine; an attacker sends them as form fields.
    #[test]
    fn strings_built_against_the_default_keys_do_not_collide() {
        let flood: Vec<Vec<u8>> = (0..64u64)
            .map(|n| [&n.to_le_bytes()[..], b"\x89lN\xec\x98\xfa.\x08"].concat())
            .collect();
        let distinct = |hash: &dyn Fn(&[u8]) -> u64| {
            flood.iter().map(|key| hash(key)).collect::<std::collections::HashSet<_>>().len()
        };
        let default = hashbrown::hash_map::DefaultHashBuilder::default();
        assert_eq!(distinct(&|key| default.hash_one(key)), 1);
        assert_eq!(distinct(&|key| SeededState.hash_one(key)), flood.len());
    }

    #[test]
    fn key_ref_hashes_and_matches_owned_key() {
        let long = b"a-key-longer-than-twenty-two-bytes-to-exercise-heap";
        let pairs: &[(OwnedKey, KeyRef<'_>)] = &[
            (OwnedKey::Int(0), KeyRef::Int(0)),
            (OwnedKey::Int(-42), KeyRef::Int(-42)),
            (OwnedKey::Int(i64::MAX), KeyRef::Int(i64::MAX)),
            (OwnedKey::string(b""), KeyRef::Str(b"")),
            (OwnedKey::string(b"hello"), KeyRef::Str(b"hello")),
            (OwnedKey::string(b"exactly-22-bytes-long!"), KeyRef::Str(b"exactly-22-bytes-long!")),
            (OwnedKey::string(long), KeyRef::Str(long)),
            (OwnedKey::bytes(b""), KeyRef::Bytes(b"")),
            (OwnedKey::bytes(b"\x00\xff"), KeyRef::Bytes(b"\x00\xff")),
            (OwnedKey::bytes(long), KeyRef::Bytes(long)),
        ];
        for (owned, borrowed) in pairs {
            assert_eq!(hash_of(owned), hash_of(borrowed));
            assert!(borrowed.equivalent(owned));
            assert_eq!(&OwnedKey::from(borrowed), owned);
        }
        assert!(!KeyRef::Str(b"a").equivalent(&OwnedKey::bytes(b"a")));
        assert!(!KeyRef::Bytes(b"a").equivalent(&OwnedKey::string(b"a")));
    }
}
