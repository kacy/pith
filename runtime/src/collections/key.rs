//! Shared owned and borrowed key types for `Map` and `Set`.
//!
//! Both store `OwnedKey` entries in a [`KeyTable`] and probe it with a borrowed
//! key's `Probe`, so lookups, membership tests, removals, and overwrites never
//! allocate an owned key copy. Only a missing insert/add of a long key allocates,
//! via `From<&Probe> for OwnedKey`.

use hashbrown::hash_table::Entry;
use hashbrown::HashTable;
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
        hash_keys().build_hasher()
    }
}

static HASH_KEYS: OnceLock<ahash::RandomState> = OnceLock::new();

#[inline(always)]
fn hash_keys() -> &'static ahash::RandomState {
    HASH_KEYS.get().unwrap_or_else(|| pick_hash_keys())
}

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

/// What an [`OwnedKey`] holds, in its last byte.
const INT: u8 = 0;
const STR: u8 = 1;
const BYTES: u8 = 2;
/// Added to `STR` or `BYTES` when the content is in a heap block.
const HEAP: u8 = 4;

/// Owned hash-table key / set element.
///
/// Three words. In memory order a short string or bytes key is its content
/// padded with zeros to 22 bytes, its length, and its tag; an int is the int
/// and zeros; a longer key is the address of its content, the length, and its
/// tag. So two short keys are equal exactly when their words are, tag and
/// length included, and comparing, hashing and moving one never goes byte by
/// byte or through a call.
///
/// The tag keeps ints, strings and bytes apart, so a collection never mixes
/// flavors; the constructor's flavor tag keeps each entry point in its own
/// flavor (see [`require_flavor`]).
#[repr(transparent)]
pub struct OwnedKey {
    words: [u64; 3],
}

const _: () = assert!(std::mem::size_of::<OwnedKey>() == 24);

/// The eight bytes at `at`.
///
/// # Safety
/// `at + 8 <= bytes.len()`.
#[inline(always)]
unsafe fn word_at(bytes: &[u8], at: usize) -> u64 {
    // SAFETY: in bounds per the contract above; the read is unaligned.
    unsafe { (bytes.as_ptr().add(at) as *const u64).read_unaligned() }
}

/// Up to eight bytes as a word, padded with zeros at the end.
#[inline(always)]
#[cfg(target_endian = "little")]
fn short_word(bytes: &[u8]) -> u64 {
    let len = bytes.len();
    if len >= 4 {
        // two halves that overlap in the middle, where they agree
        // SAFETY: `len >= 4`, so both reads are in bounds.
        let (head, tail) = unsafe {
            let at = bytes.as_ptr();
            (
                (at as *const u32).read_unaligned() as u64,
                (at.add(len - 4) as *const u32).read_unaligned() as u64,
            )
        };
        return head | tail << ((len - 4) * 8);
    }
    match *bytes {
        [] => 0,
        [a] => a as u64,
        [a, b] => a as u64 | (b as u64) << 8,
        [a, b, c, ..] => a as u64 | (b as u64) << 8 | (c as u64) << 16,
    }
}

/// The words of a key of at most [`INLINE_KEY_MAX`] bytes.
#[inline(always)]
#[cfg(target_endian = "little")]
fn pack(bytes: &[u8], tag: u8) -> [u64; 3] {
    let len = bytes.len();
    // the last, partial word is read as the eight bytes that end the key and
    // shifted down, so nothing past the key is touched
    let rest = |from: usize| {
        let keep = len - from;
        if keep == 0 {
            return 0;
        }
        // SAFETY: called with `len >= 8`.
        unsafe { word_at(bytes, len - 8) >> ((8 - keep) * 8) }
    };
    // SAFETY: each branch checks the length its reads need.
    let (a, b, c) = unsafe {
        if len >= 16 {
            (word_at(bytes, 0), word_at(bytes, 8), rest(16))
        } else if len >= 8 {
            (word_at(bytes, 0), rest(8), 0)
        } else {
            (short_word(bytes), 0, 0)
        }
    };
    [a, b, c | (len as u64) << 48 | (tag as u64) << 56]
}

#[cfg(not(target_endian = "little"))]
fn pack(bytes: &[u8], tag: u8) -> [u64; 3] {
    let mut raw = [0u8; 24];
    raw[..bytes.len()].copy_from_slice(bytes);
    raw[22] = bytes.len() as u8;
    raw[23] = tag;
    let word = |at: usize| {
        let mut word = [0u8; 8];
        word.copy_from_slice(&raw[at..at + 8]);
        u64::from_ne_bytes(word)
    };
    [word(0), word(8), word(16)]
}

/// The tag in a key's last word.
#[inline(always)]
fn tag_of(words: &[u64; 3]) -> u8 {
    (u64::from_le(words[2]) >> 56) as u8
}

/// Hash a short key's words.
///
/// In 128-bit blocks, because that is what ahash multiplies by keys picked for
/// this process: a lone word is multiplied by a constant everyone knows, and
/// whoever chooses the strings can work with that.
///
/// No two keys feed the hasher the same blocks. Up to 14 bytes, the bits of the
/// second word that the length and the tag are mixed into are zero. A longer key
/// adds its last word as a block of its own.
#[inline(always)]
fn hash_words<H: Hasher>(words: &[u64; 3], state: &mut H) {
    state.write_u128(words[0] as u128 | ((words[1] ^ words[2]) as u128) << 64);
    if (u64::from_le(words[2]) >> 48) as u8 > 14 {
        state.write_u128(words[2] as u128);
    }
}

impl OwnedKey {
    #[inline(always)]
    pub fn int(n: i64) -> Self {
        OwnedKey { words: [n as u64, 0, 0] }
    }

    /// Build an owned string key, storing up to `INLINE_KEY_MAX` bytes inline.
    #[inline(always)]
    pub fn string(bytes: &[u8]) -> Self {
        Self::content(bytes, STR)
    }

    /// Build an owned bytes key, storing up to `INLINE_KEY_MAX` bytes inline.
    #[inline(always)]
    pub fn bytes(bytes: &[u8]) -> Self {
        Self::content(bytes, BYTES)
    }

    #[inline(always)]
    fn content(bytes: &[u8], tag: u8) -> Self {
        if bytes.len() <= INLINE_KEY_MAX {
            OwnedKey { words: pack(bytes, tag) }
        } else {
            Self::on_heap(bytes, tag)
        }
    }

    #[inline(never)]
    fn on_heap(bytes: &[u8], tag: u8) -> Self {
        let block: Box<[u8]> = bytes.into();
        let len = block.len() as u64;
        let at = Box::into_raw(block) as *mut u8 as u64;
        OwnedKey { words: [at, len, (((tag | HEAP) as u64) << 56).to_le()] }
    }

    #[inline(always)]
    fn tag(&self) -> u8 {
        tag_of(&self.words)
    }

    /// Whether this is the short key of these words. One comparison of all three:
    /// `==` on the arrays goes through memory.
    #[inline(always)]
    fn is_short(&self, words: &[u64; 3]) -> bool {
        (words[0] ^ self.words[0]) | (words[1] ^ self.words[1]) | (words[2] ^ self.words[2]) == 0
    }

    /// The content of a string or bytes key.
    #[inline(always)]
    fn slice(&self) -> &[u8] {
        if self.tag() & HEAP != 0 {
            // SAFETY: `on_heap` stored the address and length of a block this key owns.
            unsafe { std::slice::from_raw_parts(self.words[0] as *const u8, self.words[1] as usize) }
        } else {
            let len = (u64::from_le(self.words[2]) >> 48) as u8 as usize;
            // SAFETY: the first 22 of the key's 24 bytes are the content, and
            // `pack` never stores a length above that.
            unsafe { std::slice::from_raw_parts(self.words.as_ptr() as *const u8, len) }
        }
    }

    /// The int this key holds, when it holds one.
    #[inline(always)]
    pub fn as_int(&self) -> Option<i64> {
        (self.tag() == INT).then_some(self.words[0] as i64)
    }

    /// Borrow string key bytes when this key is a string.
    #[inline(always)]
    pub fn as_string_bytes(&self) -> Option<&[u8]> {
        (self.tag() & !HEAP == STR).then(|| self.slice())
    }

    /// Borrow bytes key data when this key is a bytes value.
    #[inline(always)]
    pub fn as_bytes_slice(&self) -> Option<&[u8]> {
        (self.tag() & !HEAP == BYTES).then(|| self.slice())
    }

    /// Format the key as text for traces and strict-miss diagnostics.
    pub(crate) fn display(&self) -> String {
        match (self.as_int(), self.as_string_bytes()) {
            (Some(n), _) => n.to_string(),
            (_, Some(b)) => format!("{:?}", String::from_utf8_lossy(b)),
            _ => format!("bytes{:?}", self.slice()),
        }
    }
}

impl Drop for OwnedKey {
    #[inline(always)]
    fn drop(&mut self) {
        if self.tag() & HEAP != 0 {
            let block = std::ptr::slice_from_raw_parts_mut(self.words[0] as *mut u8, self.words[1] as usize);
            // SAFETY: `on_heap` took the block out of a `Box`, and this key owns it.
            drop(unsafe { Box::from_raw(block) });
        }
    }
}

impl Clone for OwnedKey {
    fn clone(&self) -> Self {
        let tag = self.tag();
        if tag & HEAP != 0 {
            Self::on_heap(self.slice(), tag & !HEAP)
        } else {
            OwnedKey { words: self.words }
        }
    }
}

impl std::fmt::Debug for OwnedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.display())
    }
}

impl PartialEq for OwnedKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        if self.tag() & HEAP == 0 {
            return self.words == other.words;
        }
        self.tag() == other.tag() && self.slice() == other.slice()
    }
}

impl Eq for OwnedKey {}

impl Hash for OwnedKey {
    #[inline(always)]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let tag = self.tag();
        if tag & HEAP == 0 {
            hash_words(&self.words, state);
        } else {
            Probe::Long(self.slice(), tag & !HEAP).hash(state);
        }
    }
}

/// A borrowed key, as the runtime's entry points hand it in.
#[derive(Clone, Copy, Debug)]
pub enum KeyRef<'a> {
    Int(i64),
    Str(&'a [u8]),
    Bytes(&'a [u8]),
}

impl<'a> KeyRef<'a> {
    /// The form the tables are probed with. A short key is packed once here,
    /// and the hash, every comparison and the stored copy all use the words.
    #[inline(always)]
    pub(crate) fn probe(&self) -> Probe<'a> {
        let (bytes, tag) = match *self {
            KeyRef::Int(n) => return Probe::Short([n as u64, 0, 0]),
            KeyRef::Str(bytes) => (bytes, STR),
            KeyRef::Bytes(bytes) => (bytes, BYTES),
        };
        if bytes.len() <= INLINE_KEY_MAX {
            Probe::Short(pack(bytes, tag))
        } else {
            Probe::Long(bytes, tag)
        }
    }

    /// Whether the key is too long to be stored inline.
    #[inline(always)]
    pub(crate) fn is_long(&self) -> bool {
        matches!(self, KeyRef::Str(bytes) | KeyRef::Bytes(bytes) if bytes.len() > INLINE_KEY_MAX)
    }

    #[inline(always)]
    pub(crate) fn flavor(&self) -> KeyFlavor {
        match self {
            KeyRef::Int(_) => KeyFlavor::Int,
            KeyRef::Str(_) => KeyFlavor::String,
            KeyRef::Bytes(_) => KeyFlavor::Bytes,
        }
    }

    /// Format the key as text for traces and strict-miss diagnostics.
    pub(crate) fn display(&self) -> String {
        OwnedKey::from(&self.probe()).display()
    }
}

/// Borrowed probe form of [`OwnedKey`].
///
/// The `Hash` implementation feeds the hasher exactly what `OwnedKey` does, so
/// probes match stored entries without allocating.
#[derive(Clone, Copy)]
pub(crate) enum Probe<'a> {
    /// The words the owned key would have.
    Short([u64; 3]),
    /// Content that would go to the heap, and its tag without `HEAP`.
    Long(&'a [u8], u8),
}

impl Hash for Probe<'_> {
    #[inline(always)]
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Probe::Short(words) => hash_words(words, state),
            Probe::Long(bytes, tag) => {
                tag.hash(state);
                bytes.hash(state);
            }
        }
    }
}

impl Probe<'_> {
    /// Whether this is the key `key` holds.
    #[inline(always)]
    pub(crate) fn matches(&self, key: &OwnedKey) -> bool {
        match self {
            Probe::Short(words) => key.is_short(words),
            Probe::Long(bytes, tag) => key.tag() == tag | HEAP && *bytes == key.slice(),
        }
    }
}

/// The table's own copy of a borrowed key. Reached only when an insert or set
/// add misses; keys up to [`INLINE_KEY_MAX`] bytes stay inline.
impl From<&Probe<'_>> for OwnedKey {
    #[inline(always)]
    fn from(key: &Probe<'_>) -> OwnedKey {
        match *key {
            Probe::Short(words) => OwnedKey { words },
            Probe::Long(bytes, tag) => OwnedKey::on_heap(bytes, tag),
        }
    }
}

/// The hash of a key, owned or borrowed.
#[inline(always)]
fn hash_of_key(key: &impl Hash) -> u64 {
    let mut state = SeededState.build_hasher();
    key.hash(&mut state);
    state.finish()
}

/// Process-seeded hash of a single `i64` key.
#[inline(always)]
fn hash_i64(key: i64) -> u64 {
    hash_keys().hash_one(key)
}

/// Direct `HashTable<(i64, i64)>` backing `Map[Int, V]` for 8-byte values.
///
/// Mirrors [`KeyTable`]: every hot operation (`get`, `get_mut`, `insert`,
/// `remove`, `get_or_insert`) inlines straight into the FFI entry point with
/// zero intermediate `hashbrown::HashMap` call frames; only growth stays out of line.
#[derive(Clone, Default)]
pub(crate) struct IntTable(HashTable<(i64, i64)>);

impl IntTable {
    #[inline(always)]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline(always)]
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    #[inline(always)]
    pub(crate) fn get(&self, key: i64) -> Option<i64> {
        self.0
            .find(hash_i64(key), |entry| entry.0 == key)
            .map(|entry| entry.1)
    }

    #[inline(always)]
    pub(crate) fn get_mut(&mut self, key: i64) -> Option<&mut i64> {
        self.0
            .find_mut(hash_i64(key), |entry| entry.0 == key)
            .map(|entry| &mut entry.1)
    }

    /// `get_mut` without a call in it: see `KeyTable::held`.
    #[inline(always)]
    pub(crate) fn held(&mut self, key: i64) -> Option<&mut i64> {
        let Some(keys) = HASH_KEYS.get() else {
            std::hint::cold_path();
            return None;
        };
        self.0.find_mut(keys.hash_one(key), |entry| entry.0 == key).map(|entry| &mut entry.1)
    }

    #[inline(always)]
    pub(crate) fn contains_key(&self, key: i64) -> bool {
        self.0.find(hash_i64(key), |entry| entry.0 == key).is_some()
    }

    #[inline(always)]
    pub(crate) fn get_or_insert(&mut self, key: i64, new: i64) -> (&mut i64, bool) {
        match self
            .0
            .entry(hash_i64(key), |entry| entry.0 == key, |entry| hash_i64(entry.0))
        {
            Entry::Occupied(slot) => (&mut slot.into_mut().1, true),
            Entry::Vacant(slot) => (&mut slot.insert((key, new)).into_mut().1, false),
        }
    }

    #[inline(always)]
    pub(crate) fn insert(&mut self, key: i64, value: i64) -> Option<i64> {
        match self
            .0
            .entry(hash_i64(key), |entry| entry.0 == key, |entry| hash_i64(entry.0))
        {
            Entry::Occupied(slot) => Some(std::mem::replace(&mut slot.into_mut().1, value)),
            Entry::Vacant(slot) => {
                slot.insert((key, value));
                None
            }
        }
    }

    #[inline(always)]
    pub(crate) fn remove(&mut self, key: i64) -> Option<i64> {
        match self.0.find_entry(hash_i64(key), |entry| entry.0 == key) {
            Ok(slot) => Some(slot.remove().0 .1),
            Err(_) => None,
        }
    }

    #[inline(always)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&i64, &i64)> {
        self.0.iter().map(|(k, v)| (k, v))
    }

    #[inline(always)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = &i64> {
        self.0.iter().map(|(k, _)| k)
    }

    #[inline(always)]
    pub(crate) fn values(&self) -> impl Iterator<Item = &i64> {
        self.0.iter().map(|(_, v)| v)
    }

    #[inline(always)]
    pub(crate) fn into_values(self) -> impl Iterator<Item = i64> {
        self.0.into_iter().map(|(_, v)| v)
    }
}

/// The table behind a string- or bytes-keyed map and behind every set.
///
/// `hashbrown`'s `HashMap` shares its hash and its probe between all of its
/// methods, so each stays a call of its own and a lookup went through five
/// frames. Here every operation is one straight run of code in the entry point
/// that needs it; only growing the table is a call.
pub(crate) struct KeyTable<V>(HashTable<(OwnedKey, V)>);

impl<V> Default for KeyTable<V> {
    fn default() -> Self {
        KeyTable(HashTable::new())
    }
}

impl<V: Clone> Clone for KeyTable<V> {
    fn clone(&self) -> Self {
        KeyTable(self.0.clone())
    }
}

impl<V> KeyTable<V> {
    #[inline(always)]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// The value under `key`. The search for a short key is inlined and keeps the
    /// key's words in registers. The search for a long key is a call.
    #[inline(always)]
    pub(crate) fn get(&self, key: &KeyRef<'_>) -> Option<&V> {
        let probe = key.probe();
        let Probe::Short(words) = probe else { return self.get_long(&probe) };
        self.0.find(hash_of_key(&probe), |entry| entry.0.is_short(&words)).map(|entry| &entry.1)
    }

    #[inline(never)]
    fn get_long(&self, probe: &Probe<'_>) -> Option<&V> {
        self.0.find(hash_of_key(probe), |entry| probe.matches(&entry.0)).map(|entry| &entry.1)
    }

    #[inline(always)]
    pub(crate) fn get_mut(&mut self, key: &KeyRef<'_>) -> Option<&mut V> {
        let probe = key.probe();
        self.0.find_mut(hash_of_key(&probe), |entry| probe.matches(&entry.0)).map(|entry| &mut entry.1)
    }

    /// The value under a short key, found without a call. `None` is also the
    /// answer for a long key and before the first hash has picked the hash keys,
    /// so it does not say that the key is missing: `get_mut` does.
    #[inline(always)]
    pub(crate) fn held(&mut self, key: &KeyRef<'_>) -> Option<&mut V> {
        let (Probe::Short(words), Some(keys)) = (key.probe(), HASH_KEYS.get()) else {
            std::hint::cold_path();
            return None;
        };
        // what `hash_of_key` does, without a second look at which kind of key it is
        let mut state = keys.build_hasher();
        hash_words(&words, &mut state);
        self.0.find_mut(state.finish(), |entry| entry.0.is_short(&words)).map(|entry| &mut entry.1)
    }

    #[inline(always)]
    pub(crate) fn contains_key(&self, key: &KeyRef<'_>) -> bool {
        self.get(key).is_some()
    }

    /// The value under `key`, stored as `new` when there was none, and whether
    /// there was. The table's own copy of the key is built only then.
    #[inline(always)]
    pub(crate) fn get_or_insert(&mut self, key: &KeyRef<'_>, new: V) -> (&mut V, bool) {
        let probe = key.probe();
        let hash = hash_of_key(&probe);
        match self.0.entry(hash, |entry| probe.matches(&entry.0), |entry| hash_of_key(&entry.0)) {
            Entry::Occupied(slot) => (&mut slot.into_mut().1, true),
            Entry::Vacant(slot) => {
                (&mut slot.insert((OwnedKey::from(&probe), new)).into_mut().1, false)
            }
        }
    }

    /// Store `value` under `key` and hand back what it replaced.
    #[inline(always)]
    pub(crate) fn insert(&mut self, key: &KeyRef<'_>, value: V) -> Option<V> {
        let probe = key.probe();
        let hash = hash_of_key(&probe);
        match self.0.entry(hash, |entry| probe.matches(&entry.0), |entry| hash_of_key(&entry.0)) {
            Entry::Occupied(slot) => Some(std::mem::replace(&mut slot.into_mut().1, value)),
            Entry::Vacant(slot) => {
                slot.insert((OwnedKey::from(&probe), value));
                None
            }
        }
    }

    #[inline(always)]
    pub(crate) fn remove(&mut self, key: &KeyRef<'_>) -> Option<V> {
        let probe = key.probe();
        match self.0.find_entry(hash_of_key(&probe), |entry| probe.matches(&entry.0)) {
            Ok(slot) => Some(slot.remove().0 .1),
            Err(_) => None,
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&OwnedKey, &V)> {
        self.0.iter().map(|(key, value)| (key, value))
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &OwnedKey> {
        self.0.iter().map(|(key, _)| key)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.0.iter().map(|(_, value)| value)
    }

    pub(crate) fn into_values(self) -> impl Iterator<Item = V> {
        self.0.into_iter().map(|(_, value)| value)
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
            (OwnedKey::int(0), KeyRef::Int(0)),
            (OwnedKey::int(-42), KeyRef::Int(-42)),
            (OwnedKey::int(i64::MAX), KeyRef::Int(i64::MAX)),
            (OwnedKey::string(b""), KeyRef::Str(b"")),
            (OwnedKey::string(b"hello"), KeyRef::Str(b"hello")),
            (OwnedKey::string(b"exactly-22-bytes-long!"), KeyRef::Str(b"exactly-22-bytes-long!")),
            (OwnedKey::string(long), KeyRef::Str(long)),
            (OwnedKey::bytes(b""), KeyRef::Bytes(b"")),
            (OwnedKey::bytes(b"\x00\xff"), KeyRef::Bytes(b"\x00\xff")),
            (OwnedKey::bytes(long), KeyRef::Bytes(long)),
        ];
        for (owned, borrowed) in pairs {
            assert_eq!(hash_of(owned), hash_of(&borrowed.probe()));
            assert!(borrowed.probe().matches(owned));
            assert_eq!(&OwnedKey::from(&borrowed.probe()), owned);
        }
        assert!(!KeyRef::Str(b"a").probe().matches(&OwnedKey::bytes(b"a")));
        assert!(!KeyRef::Bytes(b"a").probe().matches(&OwnedKey::string(b"a")));
    }

    /// Every length around every branch in `pack`, each in a block of exactly
    /// its size so that a read past the end is one a checker sees.
    #[test]
    fn a_short_key_is_its_bytes_padded_with_zeros() {
        let mut next = 0x9e37_79b9_u32;
        for len in 0..=INLINE_KEY_MAX + 10 {
            for _ in 0..50 {
                let content: Box<[u8]> = (0..len)
                    .map(|_| {
                        next = next.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        (next >> 24) as u8
                    })
                    .collect();
                for (key, tag, read) in [
                    (OwnedKey::string(&content), STR, OwnedKey::as_string_bytes as fn(&OwnedKey) -> Option<&[u8]>),
                    (OwnedKey::bytes(&content), BYTES, OwnedKey::as_bytes_slice),
                ] {
                    assert_eq!(read(&key), Some(&content[..]));
                    assert_eq!(read(&key.clone()), Some(&content[..]));
                    assert_eq!(key.as_int(), None);
                    if len <= INLINE_KEY_MAX {
                        let mut raw = [0u8; 24];
                        raw[..len].copy_from_slice(&content);
                        (raw[22], raw[23]) = (len as u8, tag);
                        let words: Vec<u8> = key.words.iter().flat_map(|w| w.to_ne_bytes()).collect();
                        assert_eq!(words, raw);
                    }
                }
            }
        }
    }

    /// Changing, adding or dropping any one byte makes another key, and the
    /// hash sees it.
    #[test]
    fn keys_that_differ_anywhere_are_different_keys() {
        let base = b"0123456789abcdefghijklmnopqrstuv";
        for len in 0..=base.len() {
            let key = OwnedKey::string(&base[..len]);
            let probe = KeyRef::Str(&base[..len]).probe();
            assert!(probe.matches(&key));
            let mut others: Vec<Vec<u8>> = (0..len)
                .map(|at| {
                    let mut other = base[..len].to_vec();
                    other[at] ^= 0x80;
                    other
                })
                .collect();
            others.push([&base[..len], b"\0"].concat());
            others.extend(len.checked_sub(1).map(|short| base[..short].to_vec()));
            for other in others {
                assert!(!probe.matches(&OwnedKey::string(&other)), "{len}: {other:?}");
                assert_ne!(key, OwnedKey::string(&other));
                assert_ne!(hash_of_key(&probe), hash_of_key(&OwnedKey::string(&other)));
            }
            assert!(!probe.matches(&OwnedKey::bytes(&base[..len])));
            assert!(!probe.matches(&OwnedKey::int(0)));
        }
    }

    /// The same flood as above, through the hash the tables really use, and
    /// one of keys whose length and last bytes are made to cancel out.
    #[test]
    fn a_table_spreads_keys_built_to_collide() {
        let ends_in_a_known_key = (0..64u64).map(|n| [&n.to_le_bytes()[..], b"\x89lN\xec\x98\xfa.\x08"].concat());
        let cancels_its_length = (0..64u8).map(|n| {
            let mut key = vec![b'k'; 14 + n as usize % 3];
            key[0] = n / 3;
            if let Some(last) = key.get_mut(14) {
                *last = 14 ^ (14 + n % 3);
            }
            key
        });
        for flood in [ends_in_a_known_key.collect::<Vec<_>>(), cancels_its_length.collect()] {
            let hashes: std::collections::HashSet<u64> =
                flood.iter().map(|key| hash_of_key(&KeyRef::Bytes(key).probe())).collect();
            assert_eq!(hashes.len(), flood.len());
        }
    }
}
