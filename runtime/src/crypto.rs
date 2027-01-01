//! What `std.crypto` needs from `ring`: ciphers that authenticate, key agreement, and
//! signatures. The Pith side checks the arguments, makes room for what these functions
//! write, and keeps the private keys that wait for an agreement.
//!
//! The numbers that name a cipher, a curve or a scheme are the ones in the Pith modules. A
//! function that doesn't know one fails like it does for a key that it can't use.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU64, Ordering};

use ring::rand::SecureRandom;
use ring::{aead, agreement, hkdf, hmac, rand, signature};

/// The `len` bytes at an address.
///
/// # Safety
/// They must be readable, and nothing may change them while the result is in use.
unsafe fn bytes<'a>(start: *const u8, len: i64) -> &'a [u8] {
    // SAFETY: Caller guarantees the bytes.
    unsafe { std::slice::from_raw_parts(start, len as usize) }
}

/// Write bytes to an address, and return how many there were.
///
/// # Safety
/// `room` must be valid for that many writes, outside of `found`.
unsafe fn write(found: &[u8], room: *mut u8) -> i64 {
    // SAFETY: Caller guarantees the room.
    unsafe { std::ptr::copy_nonoverlapping(found.as_ptr(), room, found.len()) };
    found.len() as i64
}

/// A cipher of `std.crypto.aead` with its key, and the nonce for one message.
///
/// # Safety
/// `key` must have as many bytes as the cipher takes, and `nonce` 12.
unsafe fn cipher(id: i64, key: *const u8, nonce: *const u8) -> Option<(aead::LessSafeKey, aead::Nonce)> {
    let algorithm = match id {
        1 => &aead::AES_128_GCM,
        2 => &aead::AES_256_GCM,
        3 => &aead::CHACHA20_POLY1305,
        _ => return None,
    };
    // SAFETY: Caller guarantees the lengths.
    let (key, nonce) = unsafe {
        (bytes(key, algorithm.key_len() as i64), bytes(nonce, aead::NONCE_LEN as i64))
    };
    let key = aead::UnboundKey::new(algorithm, key).ok()?;
    let nonce = aead::Nonce::try_assume_unique_for_key(nonce).ok()?;
    Some((aead::LessSafeKey::new(key), nonce))
}

/// Encrypt `text` into `sealed`, with the tag of 16 bytes after it. Returns whether it did.
///
/// # Safety
/// `cipher` says what `key` and `nonce` must be. `sealed` needs room for `text_len` bytes
/// and the tag.
#[no_mangle]
pub unsafe extern "C" fn pith_aead_seal(
    id: i64,
    key: *const u8,
    nonce: *const u8,
    about: *const u8,
    about_len: i64,
    text: *const u8,
    text_len: i64,
    sealed: *mut u8,
) -> i64 {
    // SAFETY: Caller guarantees the key and the nonce.
    let Some((key, nonce)) = (unsafe { cipher(id, key, nonce) }) else {
        return 0;
    };
    // SAFETY: Caller guarantees the bytes and the room, which nothing else uses.
    let (about, in_place, tag_room) = unsafe {
        let text_len = write(bytes(text, text_len), sealed) as usize;
        let in_place = std::slice::from_raw_parts_mut(sealed, text_len);
        (bytes(about, about_len), in_place, sealed.add(text_len))
    };
    let Ok(tag) = key.seal_in_place_separate_tag(nonce, aead::Aad::from(about), in_place) else {
        return 0;
    };
    // SAFETY: Caller guarantees room for the tag.
    unsafe { write(tag.as_ref(), tag_room) };
    1
}

/// Decrypt `text_len` bytes at `sealed` into `text`, if the tag after them is right. Returns
/// whether it is.
///
/// # Safety
/// `cipher` says what `key` and `nonce` must be. `sealed` must have `text_len` bytes and the
/// tag, and `text` needs room for `text_len`.
#[no_mangle]
pub unsafe extern "C" fn pith_aead_open(
    id: i64,
    key: *const u8,
    nonce: *const u8,
    about: *const u8,
    about_len: i64,
    sealed: *const u8,
    text_len: i64,
    text: *mut u8,
) -> i64 {
    // SAFETY: Caller guarantees the key and the nonce.
    let Some((key, nonce)) = (unsafe { cipher(id, key, nonce) }) else {
        return 0;
    };
    // SAFETY: Caller guarantees the bytes and the room, which nothing else uses.
    let (about, tag, in_place) = unsafe {
        let len = write(bytes(sealed, text_len), text) as usize;
        let tag = bytes(sealed.add(len), aead::MAX_TAG_LEN as i64);
        (bytes(about, about_len), tag, std::slice::from_raw_parts_mut(text, len))
    };
    let Ok(tag) = aead::Tag::try_from(tag) else {
        return 0;
    };
    i64::from(key.open_in_place_separate_tag(nonce, aead::Aad::from(about), tag, in_place, 0..).is_ok())
}

/// Make a private key for one agreement, and write its public key. The caller owns the
/// private key. Returns null when the system has no random bytes.
///
/// # Safety
/// `public_key` needs room for the curve's public key: 32 bytes, 65 or 97.
#[no_mangle]
pub unsafe extern "C" fn pith_ecdh_make(
    curve: i64,
    public_key: *mut u8,
) -> *mut agreement::EphemeralPrivateKey {
    let algorithm = match curve {
        1 => &agreement::X25519,
        2 => &agreement::ECDH_P256,
        3 => &agreement::ECDH_P384,
        _ => return std::ptr::null_mut(),
    };
    let made = agreement::EphemeralPrivateKey::generate(algorithm, &rand::SystemRandom::new())
        .and_then(|key| Ok((key.compute_public_key()?, key)));
    let Ok((public, key)) = made else {
        return std::ptr::null_mut();
    };
    // SAFETY: Caller guarantees the room.
    unsafe { write(public.as_ref(), public_key) };
    Box::into_raw(Box::new(key))
}

/// Write the secret that a private key and someone else's public key agree on, and free the
/// private key. Returns the length of the secret, or 0 for a public key that isn't on the
/// same curve.
///
/// # Safety
/// `key` must come from `pith_ecdh_make`, and nothing may use it again. `secret` needs room
/// for 48 bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_ecdh_agree(
    key: *mut agreement::EphemeralPrivateKey,
    public_key: *const u8,
    public_key_len: i64,
    secret: *mut u8,
) -> i64 {
    // SAFETY: Caller guarantees the key and the bytes.
    let (key, public_key) = unsafe { (*Box::from_raw(key), bytes(public_key, public_key_len)) };
    let public_key = agreement::UnparsedPublicKey::new(key.algorithm(), public_key);
    // SAFETY: Caller guarantees the room.
    agreement::agree_ephemeral(key, &public_key, |found| unsafe { write(found, secret) }).unwrap_or(0)
}

/// Free a private key that nothing agreed with.
///
/// # Safety
/// `key` must come from `pith_ecdh_make`, and nothing may use it again.
#[no_mangle]
pub unsafe extern "C" fn pith_ecdh_free(key: *mut agreement::EphemeralPrivateKey) {
    // SAFETY: Caller guarantees the key.
    drop(unsafe { Box::from_raw(key) });
}

/// Whether a signature of a message is right for a public key.
///
/// # Safety
/// The three addresses must have as many bytes as their lengths say.
#[no_mangle]
pub unsafe extern "C" fn pith_signature_verify(
    scheme: i64,
    key: *const u8,
    key_len: i64,
    message: *const u8,
    message_len: i64,
    signature: *const u8,
    signature_len: i64,
) -> i64 {
    let algorithm: &'static dyn signature::VerificationAlgorithm = match scheme {
        1 => &signature::ED25519,
        2 => &signature::ECDSA_P256_SHA256_ASN1,
        3 => &signature::ECDSA_P256_SHA384_ASN1,
        4 => &signature::ECDSA_P384_SHA384_ASN1,
        5 => &signature::RSA_PKCS1_2048_8192_SHA256,
        6 => &signature::RSA_PKCS1_2048_8192_SHA384,
        7 => &signature::RSA_PKCS1_2048_8192_SHA512,
        8 => &signature::RSA_PSS_2048_8192_SHA256,
        9 => &signature::RSA_PSS_2048_8192_SHA384,
        10 => &signature::RSA_PSS_2048_8192_SHA512,
        _ => return 0,
    };
    // SAFETY: Caller guarantees the bytes.
    let (key, message, signature) = unsafe {
        (bytes(key, key_len), bytes(message, message_len), bytes(signature, signature_len))
    };
    i64::from(signature::UnparsedPublicKey::new(algorithm, key).verify(message, signature).is_ok())
}

/// Write a signature of a message by a private key in pkcs#8 form. Returns its length, or 0
/// for a key that isn't one of the scheme's and when it doesn't fit.
///
/// # Safety
/// `key` and `message` must have as many bytes as their lengths say, and `signature` needs
/// room for `room` bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_signature_sign(
    scheme: i64,
    key: *const u8,
    key_len: i64,
    message: *const u8,
    message_len: i64,
    signature: *mut u8,
    room: i64,
) -> i64 {
    // SAFETY: Caller guarantees the bytes.
    let (key, message) = unsafe { (bytes(key, key_len), bytes(message, message_len)) };
    let made = match scheme {
        1 => sign_ed25519(key, message),
        2 => sign_ecdsa(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, key, message),
        4 => sign_ecdsa(&signature::ECDSA_P384_SHA384_ASN1_SIGNING, key, message),
        5 => sign_rsa(&signature::RSA_PKCS1_SHA256, key, message),
        6 => sign_rsa(&signature::RSA_PKCS1_SHA384, key, message),
        7 => sign_rsa(&signature::RSA_PKCS1_SHA512, key, message),
        8 => sign_rsa(&signature::RSA_PSS_SHA256, key, message),
        9 => sign_rsa(&signature::RSA_PSS_SHA384, key, message),
        10 => sign_rsa(&signature::RSA_PSS_SHA512, key, message),
        11 => sign_ecdsa(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, key, message),
        _ => None,
    };
    match made {
        // SAFETY: Caller guarantees the room.
        Some(made) if made.len() as i64 <= room => unsafe { write(&made, signature) },
        _ => 0,
    }
}

// Making a signature can take a millisecond, which the cycle collector doesn't wait for.

/// The unchecked parser is the one that takes what openssl writes: pkcs#8 v1, which has the
/// seed only. What it leaves out is comparing the seed to the public key, which v1 doesn't
/// have.
fn sign_ed25519(key: &[u8], message: &[u8]) -> Option<Vec<u8>> {
    let _native = crate::cycle::native_bracket();
    let key = signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(key).ok()?;
    Some(key.sign(message).as_ref().to_vec())
}

/// `ring` draws the number that each signature needs from the system, so nothing here can
/// repeat one, which would give the key away.
fn sign_ecdsa(
    algorithm: &'static signature::EcdsaSigningAlgorithm,
    key: &[u8],
    message: &[u8],
) -> Option<Vec<u8>> {
    let _native = crate::cycle::native_bracket();
    let random = rand::SystemRandom::new();
    let key = signature::EcdsaKeyPair::from_pkcs8(algorithm, key, &random).ok()?;
    Some(key.sign(&random, message).ok()?.as_ref().to_vec())
}

fn sign_rsa(encoding: &'static dyn signature::RsaEncoding, key: &[u8], message: &[u8]) -> Option<Vec<u8>> {
    let _native = crate::cycle::native_bracket();
    let key = signature::RsaKeyPair::from_pkcs8(key).ok()?;
    let mut made = vec![0; key.public().modulus_len()];
    key.sign(encoding, &rand::SystemRandom::new(), message, &mut made).ok()?;
    Some(made)
}

/// Validate a raw pointer and signed byte length without constructing a Rust slice.
#[inline]
fn valid_raw_len(ptr: *const u8, len: i64) -> Option<usize> {
    if len < 0 {
        return None;
    }
    if len == 0 {
        return Some(0);
    }
    if ptr.is_null() {
        return None;
    }
    usize::try_from(len).ok()
}

/// Borrow `len` readable bytes at `start`. Returns `Some(&[])` when `len == 0`
/// without dereferencing `start`, and `None` when `len < 0` or `start` is null
/// for a non-empty length.
///
/// # Safety
/// When `len > 0`, `start` must be valid for `len` readable bytes for `'a`.
unsafe fn raw_slice<'a>(start: *const u8, len: i64) -> Option<&'a [u8]> {
    if len < 0 {
        return None;
    }
    if len == 0 {
        return Some(&[]);
    }
    if start.is_null() {
        return None;
    }
    let count = usize::try_from(len).ok()?;
    // SAFETY: Caller guarantees `start` is valid for `count` readable bytes.
    Some(unsafe { std::slice::from_raw_parts(start, count) })
}

/// Borrow `len` writable bytes at `start`. Returns `Some(&mut [])` when
/// `len == 0`, and `None` when `len < 0` or `start` is null for a non-empty
/// length.
///
/// # Safety
/// When `len > 0`, `start` must be valid for `len` exclusively writable bytes
/// for `'a`.
unsafe fn raw_slice_mut<'a>(start: *mut u8, len: i64) -> Option<&'a mut [u8]> {
    if len < 0 {
        return None;
    }
    if len == 0 {
        return Some(&mut []);
    }
    if start.is_null() {
        return None;
    }
    let count = usize::try_from(len).ok()?;
    // SAFETY: Caller guarantees `start` is valid for `count` writable bytes.
    Some(unsafe { std::slice::from_raw_parts_mut(start, count) })
}

/// Overwrite `len` bytes starting at `ptr` with zeros using volatile stores
/// followed by a `SeqCst` compiler fence so dead-store elimination cannot
/// remove the wipe.
///
/// # Safety
/// When `len > 0`, `ptr` must be valid for `len` writable bytes.
unsafe fn wipe_raw(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    for i in 0..len {
        // SAFETY: Caller guarantees `ptr.add(i)` is writable.
        unsafe { std::ptr::write_volatile(ptr.add(i), 0u8) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// Zeroize `len` bytes starting at `ptr` with volatile writes and a compiler
/// fence. No-op when `ptr` is null or `len <= 0`.
///
/// # Safety
/// When `ptr` is non-null and `len > 0`, `[ptr..ptr + len]` must be writable.
#[no_mangle]
pub unsafe extern "C" fn pith_secret_wipe(ptr: *mut u8, len: i64) {
    if ptr.is_null() || len <= 0 {
        return;
    }
    let Ok(count) = usize::try_from(len) else {
        return;
    };
    // SAFETY: Caller guarantees `[ptr..ptr + count]` is writable.
    unsafe { wipe_raw(ptr, count) };
}

/// Maximum single draw for `pith_secret_random` (64 MiB).
const MAX_SECRET_RANDOM_BYTES: i64 = 64 * 1024 * 1024;

/// Fill `len` bytes at `out` directly from the OS CSPRNG (`ring::rand::SystemRandom`).
/// Returns `1` on success and `0` on invalid arguments or RNG failure.
///
/// # Safety
/// When `len > 0`, `out` must be valid for `len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_secret_random(out: *mut u8, len: i64) -> i64 {
    if !(0..=MAX_SECRET_RANDOM_BYTES).contains(&len) {
        return 0;
    }
    if len == 0 {
        return 1;
    }
    // SAFETY: Caller guarantees `[out..out + len]` is writable.
    let Some(dst) = (unsafe { raw_slice_mut(out, len) }) else {
        return 0;
    };
    let rng = rand::SystemRandom::new();
    if rng.fill(dst).is_ok() {
        1
    } else {
        // SAFETY: `out` is valid for `dst.len()` writable bytes.
        unsafe { wipe_raw(out, dst.len()) };
        0
    }
}

#[inline(never)]
fn constant_time_slice_eq(a: &[u8], b: &[u8]) -> i64 {
    if a.len() != b.len() {
        return 0;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        // Opaque barrier prevents the optimizer from turning the XOR fold
        // into a short-circuiting branch on secret bytes.
        diff |= std::hint::black_box(x ^ y);
    }
    let diff = std::hint::black_box(diff);
    i64::from((u16::from(diff).wrapping_sub(1) >> 8) & 1)
}

/// Constant-time comparison of two raw byte ranges. Returns `1` if equal, `0`
/// otherwise (including on invalid lengths or null pointers for non-empty ranges).
///
/// # Safety
/// When `a_len > 0`, `a` must be readable for `a_len` bytes; likewise for `b` and `b_len`.
#[no_mangle]
pub unsafe extern "C" fn pith_secret_eq(
    a: *const u8,
    a_len: i64,
    b: *const u8,
    b_len: i64,
) -> i64 {
    // SAFETY: Caller guarantees readable ranges for non-zero lengths.
    let (Some(sa), Some(sb)) = (unsafe { raw_slice(a, a_len) }, unsafe { raw_slice(b, b_len) }) else {
        return 0;
    };
    constant_time_slice_eq(sa, sb)
}

// --- Stateful pre-expanded AEAD ciphers ---

const AEAD_CLOSED_BIT: u64 = 1u64 << 63;

/// Pre-expanded AEAD key with a lock-free close gate.
///
/// `state` packs a closed bit in bit 63 and a reference count in bits 0..63
/// (starting at 1 for the open handle, plus 1 per in-flight seal/open call).
/// Multiple tasks can seal and open concurrently with zero locking, and
/// `close()` drops the `LessSafeKey` as soon as in-flight calls finish without
/// risking use-after-free.
struct PreExpandedKey {
    state: AtomicU64,
    #[allow(dead_code)]
    cipher_id: i64,
    key: UnsafeCell<Option<aead::LessSafeKey>>,
}

// SAFETY: `ring::aead::LessSafeKey` is `Send + Sync`, and `PreExpandedKey`
// synchronizes immutable shared access against exclusive teardown via `state`.
unsafe impl Send for PreExpandedKey {}
unsafe impl Sync for PreExpandedKey {}

struct KeyReadGuard<'a> {
    entry: &'a PreExpandedKey,
}

impl KeyReadGuard<'_> {
    fn key(&self) -> Option<&aead::LessSafeKey> {
        // SAFETY: Holding `KeyReadGuard` keeps the reader count above 0, so
        // `key` cannot be mutated or dropped until this guard is dropped.
        unsafe { (*self.entry.key.get()).as_ref() }
    }
}

impl Drop for KeyReadGuard<'_> {
    fn drop(&mut self) {
        let prev = self.entry.state.fetch_sub(1, Ordering::Release);
        if (prev & !AEAD_CLOSED_BIT) == 1 {
            acquire_last_count!(self.entry.state);
            // SAFETY: Count hit 0 after `AEAD_CLOSED_BIT` was set, so no
            // reader remains and no future reader can acquire.
            unsafe {
                *self.entry.key.get() = None;
            }
        }
    }
}

impl PreExpandedKey {
    fn acquire(&self) -> Option<KeyReadGuard<'_>> {
        let mut cur = self.state.load(Ordering::Acquire);
        loop {
            if (cur & AEAD_CLOSED_BIT) != 0 || cur == 0 || cur >= (AEAD_CLOSED_BIT - 1) {
                return None;
            }
            match self.state.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(KeyReadGuard { entry: self }),
                Err(next) => cur = next,
            }
        }
    }

    fn close(&self) {
        let prev = self.state.fetch_or(AEAD_CLOSED_BIT, Ordering::AcqRel);
        if (prev & AEAD_CLOSED_BIT) != 0 {
            return;
        }
        let prev_count = self.state.fetch_sub(1, Ordering::AcqRel);
        if (prev_count & !AEAD_CLOSED_BIT) == 1 {
            // SAFETY: We transitioned to closed and observed the final count
            // drop to 0, so we have exclusive access to `key`.
            unsafe {
                *self.key.get() = None;
            }
        }
    }
}

fn aead_algorithm(id: i64) -> Option<&'static aead::Algorithm> {
    match id {
        1 => Some(&aead::AES_128_GCM),
        2 => Some(&aead::AES_256_GCM),
        3 => Some(&aead::CHACHA20_POLY1305),
        _ => None,
    }
}

/// Expand a key for `cipher` (1 = AES-128-GCM, 2 = AES-256-GCM, 3 = ChaCha20-Poly1305).
/// Returns an opaque non-zero handle on success, or `0` on invalid cipher or key length.
///
/// # Safety
/// `key_ptr` must be valid for `key_len` readable bytes when `key_len > 0`.
#[no_mangle]
pub unsafe extern "C" fn pith_aead_key_new(
    cipher: i64,
    key_ptr: *const u8,
    key_len: i64,
) -> i64 {
    let Some(algorithm) = aead_algorithm(cipher) else {
        return 0;
    };
    // SAFETY: Caller guarantees `key_ptr` is readable for `key_len` bytes.
    let Some(key_bytes) = (unsafe { raw_slice(key_ptr, key_len) }) else {
        return 0;
    };
    if key_bytes.len() != algorithm.key_len() {
        return 0;
    }
    let Ok(unbound) = aead::UnboundKey::new(algorithm, key_bytes) else {
        return 0;
    };
    let entry = Box::new(PreExpandedKey {
        state: AtomicU64::new(1),
        cipher_id: cipher,
        key: UnsafeCell::new(Some(aead::LessSafeKey::new(unbound))),
    });
    Box::into_raw(entry) as i64
}

/// Mark a pre-expanded AEAD key closed and drop the underlying key material
/// once all in-flight operations finish. Safe to call multiple times or
/// concurrently across tasks.
///
/// # Safety
/// `handle` must be `0` or a live handle from `pith_aead_key_new` that has not
/// yet been passed to `pith_aead_key_drop`.
#[no_mangle]
pub unsafe extern "C" fn pith_aead_key_close(handle: i64) {
    if handle == 0 {
        return;
    }
    // SAFETY: Caller guarantees `handle` is live until `pith_aead_key_drop`.
    let entry = unsafe { &*(handle as *const PreExpandedKey) };
    entry.close();
}

/// Free a pre-expanded AEAD key handle when its owning Pith struct is dropped.
///
/// # Safety
/// `handle` must be `0` or a live handle from `pith_aead_key_new` with no
/// remaining concurrent users. Must be called at most once per handle.
#[no_mangle]
pub unsafe extern "C" fn pith_aead_key_drop(handle: i64) {
    if handle == 0 {
        return;
    }
    // SAFETY: Caller transfers exclusive ownership of the Box created by `pith_aead_key_new`.
    let mut entry = unsafe { Box::from_raw(handle as *mut PreExpandedKey) };
    *entry.key.get_mut() = None;
    drop(entry);
}

/// Seal `pt_len` bytes from `pt_ptr` into `out_ptr` followed by the 16-byte tag,
/// using a pre-expanded key handle with zero heap allocations.
///
/// Returns `pt_len + 16` on success, `-2` if the handle is closed, or `-1` on
/// invalid arguments, overflow, or encryption failure.
///
/// # Safety
/// `handle` must be a live handle from `pith_aead_key_new`. `nonce_ptr`,
/// `aad_ptr`, and `pt_ptr` must be readable for their lengths, and `out_ptr`
/// must be writable for `pt_len + 16` bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_aead_key_seal_raw(
    handle: i64,
    nonce_ptr: *const u8,
    nonce_len: i64,
    aad_ptr: *const u8,
    aad_len: i64,
    pt_ptr: *const u8,
    pt_len: i64,
    out_ptr: *mut u8,
) -> i64 {
    if handle == 0 || nonce_len != aead::NONCE_LEN as i64 || pt_len < 0 {
        return -1;
    }
    let Some(out_len) = pt_len.checked_add(aead::MAX_TAG_LEN as i64) else {
        return -1;
    };
    if nonce_ptr.is_null() {
        return -1;
    }
    let Some(_aad_usize) = valid_raw_len(aad_ptr, aad_len) else {
        return -1;
    };
    let Some(pt_usize) = valid_raw_len(pt_ptr, pt_len) else {
        return -1;
    };
    let Some(out_usize) = valid_raw_len(out_ptr as *const u8, out_len) else {
        return -1;
    };
    // SAFETY: Caller guarantees `handle` is live until `pith_aead_key_drop`.
    let entry = unsafe { &*(handle as *const PreExpandedKey) };
    let Some(guard) = entry.acquire() else {
        return -2;
    };
    let Some(key) = guard.key() else {
        return -2;
    };
    // Copy nonce by value before touching `out_ptr` in case buffers overlap.
    let mut nonce_bytes = [0u8; aead::NONCE_LEN];
    // SAFETY: `nonce_ptr` is non-null and caller guarantees `NONCE_LEN` readable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(nonce_ptr, nonce_bytes.as_mut_ptr(), aead::NONCE_LEN);
    }
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    if pt_usize > 0 && out_ptr as *const u8 != pt_ptr {
        // SAFETY: `pt_ptr` and `out_ptr` are valid for `pt_usize` bytes; `copy`
        // handles overlapping and non-overlapping ranges before any slice borrow exists.
        unsafe { std::ptr::copy(pt_ptr, out_ptr, pt_usize) };
    }
    let sealed_ok = {
        // SAFETY: `aad_ptr` is readable for `aad_len` bytes and `out_ptr` is exclusively
        // writable for `out_len` bytes; no slice borrows `pt_ptr`.
        let (Some(aad_slice), Some(out_slice)) = (
            unsafe { raw_slice(aad_ptr, aad_len) },
            unsafe { raw_slice_mut(out_ptr, out_len) },
        ) else {
            return -1;
        };
        let (ct_buf, tag_buf) = out_slice.split_at_mut(pt_usize);
        match key.seal_in_place_separate_tag(nonce, aead::Aad::from(aad_slice), ct_buf) {
            Ok(tag) => {
                tag_buf.copy_from_slice(tag.as_ref());
                true
            }
            Err(_) => false,
        }
    };
    if !sealed_ok {
        // SAFETY: `out_slice` is dropped; `out_ptr` is valid for `out_usize` writable bytes.
        unsafe { wipe_raw(out_ptr, out_usize) };
        return -1;
    }
    out_len
}

/// Open `ct_len` bytes (ciphertext + 16-byte tag) from `ct_ptr` into `out_ptr`,
/// using a pre-expanded key handle with zero heap allocations.
///
/// On authentication failure, any scratch bytes written to `out_ptr` are wiped
/// with volatile writes before returning `-1`.
///
/// Returns `ct_len - 16` on success, `-2` if the handle is closed, or `-1` on
/// invalid arguments or authentication failure.
///
/// # Safety
/// `handle` must be a live handle from `pith_aead_key_new`. `nonce_ptr`,
/// `aad_ptr`, and `ct_ptr` must be readable for their lengths, and when
/// `ct_len > 16`, `out_ptr` must be writable for `ct_len - 16` bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_aead_key_open_raw(
    handle: i64,
    nonce_ptr: *const u8,
    nonce_len: i64,
    aad_ptr: *const u8,
    aad_len: i64,
    ct_ptr: *const u8,
    ct_len: i64,
    out_ptr: *mut u8,
) -> i64 {
    if handle == 0 || nonce_len != aead::NONCE_LEN as i64 || ct_len < aead::MAX_TAG_LEN as i64 {
        return -1;
    }
    let pt_len = ct_len - aead::MAX_TAG_LEN as i64;
    if nonce_ptr.is_null() {
        return -1;
    }
    let Some(_aad_usize) = valid_raw_len(aad_ptr, aad_len) else {
        return -1;
    };
    let Some(_ct_usize) = valid_raw_len(ct_ptr, ct_len) else {
        return -1;
    };
    let Some(pt_usize) = valid_raw_len(out_ptr as *const u8, pt_len) else {
        return -1;
    };
    // SAFETY: Caller guarantees `handle` is live until `pith_aead_key_drop`.
    let entry = unsafe { &*(handle as *const PreExpandedKey) };
    let Some(guard) = entry.acquire() else {
        return -2;
    };
    let Some(key) = guard.key() else {
        return -2;
    };
    // Copy nonce and tag by value before touching `out_ptr` in case buffers overlap.
    let mut nonce_bytes = [0u8; aead::NONCE_LEN];
    // SAFETY: `nonce_ptr` is non-null and caller guarantees `NONCE_LEN` readable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(nonce_ptr, nonce_bytes.as_mut_ptr(), aead::NONCE_LEN);
    }
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    let mut tag_bytes = [0u8; aead::MAX_TAG_LEN];
    // SAFETY: `ct_ptr` is valid for `pt_usize + MAX_TAG_LEN` readable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(
            ct_ptr.add(pt_usize),
            tag_bytes.as_mut_ptr(),
            aead::MAX_TAG_LEN,
        );
    }
    let Ok(tag) = aead::Tag::try_from(&tag_bytes[..]) else {
        return -1;
    };
    if pt_usize == 0 {
        // SAFETY: `aad_ptr` is readable for `aad_len` bytes.
        let Some(aad_slice) = (unsafe { raw_slice(aad_ptr, aad_len) }) else {
            return -1;
        };
        let mut empty = [0u8; 0];
        let ok = key
            .open_in_place_separate_tag(nonce, aead::Aad::from(aad_slice), tag, &mut empty, 0..)
            .is_ok();
        return if ok { 0 } else { -1 };
    }
    if out_ptr as *const u8 != ct_ptr {
        // SAFETY: `ct_ptr` is readable and `out_ptr` is writable for `pt_usize` bytes;
        // `copy` handles overlapping and non-overlapping ranges before any slice borrow exists.
        unsafe { std::ptr::copy(ct_ptr, out_ptr, pt_usize) };
    }
    let opened_ok = {
        // SAFETY: `aad_ptr` is readable for `aad_len` bytes and `out_ptr` is exclusively
        // writable for `pt_len` bytes; no slice borrows `ct_ptr`.
        let (Some(aad_slice), Some(out_slice)) = (
            unsafe { raw_slice(aad_ptr, aad_len) },
            unsafe { raw_slice_mut(out_ptr, pt_len) },
        ) else {
            return -1;
        };
        key.open_in_place_separate_tag(nonce, aead::Aad::from(aad_slice), tag, out_slice, 0..)
            .is_ok()
    };
    if !opened_ok {
        // SAFETY: `out_slice` is dropped; wipe unauthenticated plaintext bytes before failing.
        unsafe { wipe_raw(out_ptr, pt_usize) };
        return -1;
    }
    pt_len
}

// --- Raw HMAC and HKDF primitives for SecretBytes ---

fn hmac_algorithm(alg: i64) -> Option<hmac::Algorithm> {
    match alg {
        1 => Some(hmac::HMAC_SHA256),
        2 => Some(hmac::HMAC_SHA384),
        3 => Some(hmac::HMAC_SHA512),
        _ => None,
    }
}

/// Compute HMAC (1 = SHA-256, 2 = SHA-384, 3 = SHA-512) directly from raw key
/// and message pointers, writing the tag into `out_ptr`.
/// Returns the tag length on success, or `-1` on invalid arguments.
///
/// # Safety
/// Input ranges must be readable and `out_ptr` must be writable for at least
/// the algorithm's output length (32, 48, or 64 bytes).
#[no_mangle]
pub unsafe extern "C" fn pith_hmac_raw(
    alg: i64,
    key_ptr: *const u8,
    key_len: i64,
    msg_ptr: *const u8,
    msg_len: i64,
    out_ptr: *mut u8,
    out_cap: i64,
) -> i64 {
    let Some(algorithm) = hmac_algorithm(alg) else {
        return -1;
    };
    let out_len = algorithm.digest_algorithm().output_len() as i64;
    if out_cap < out_len {
        return -1;
    }
    // SAFETY: Caller guarantees readable inputs and writable output room.
    let (Some(key_slice), Some(msg_slice), Some(out_slice)) = (
        unsafe { raw_slice(key_ptr, key_len) },
        unsafe { raw_slice(msg_ptr, msg_len) },
        unsafe { raw_slice_mut(out_ptr, out_len) },
    ) else {
        return -1;
    };
    let key = hmac::Key::new(algorithm, key_slice);
    let tag = hmac::sign(&key, msg_slice);
    out_slice.copy_from_slice(tag.as_ref());
    out_len
}

/// Constant-time HMAC verification directly from raw pointers. Returns `1` if
/// valid, `0` otherwise.
///
/// # Safety
/// Input ranges must be readable for their lengths.
#[no_mangle]
pub unsafe extern "C" fn pith_hmac_verify_raw(
    alg: i64,
    key_ptr: *const u8,
    key_len: i64,
    msg_ptr: *const u8,
    msg_len: i64,
    expected_ptr: *const u8,
    expected_len: i64,
) -> i64 {
    let Some(algorithm) = hmac_algorithm(alg) else {
        return 0;
    };
    // SAFETY: Caller guarantees readable inputs.
    let (Some(key_slice), Some(msg_slice), Some(expected_slice)) = (
        unsafe { raw_slice(key_ptr, key_len) },
        unsafe { raw_slice(msg_ptr, msg_len) },
        unsafe { raw_slice(expected_ptr, expected_len) },
    ) else {
        return 0;
    };
    let key = hmac::Key::new(algorithm, key_slice);
    i64::from(hmac::verify(&key, msg_slice, expected_slice).is_ok())
}

struct HkdfOutputLen(usize);

impl hkdf::KeyType for HkdfOutputLen {
    fn len(&self) -> usize {
        self.0
    }
}

const HKDF_SHA256_HASH_LEN: i64 = 32;
const HKDF_SHA256_MAX_OUT: i64 = 255 * HKDF_SHA256_HASH_LEN;

/// HKDF-SHA256 Extract directly from raw pointers into a 32-byte output buffer.
/// Returns `32` on success, or `-1` on invalid arguments.
///
/// # Safety
/// Input ranges must be readable and `out_ptr` must be writable for 32 bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_hkdf_sha256_extract_raw(
    salt_ptr: *const u8,
    salt_len: i64,
    ikm_ptr: *const u8,
    ikm_len: i64,
    out_ptr: *mut u8,
    out_cap: i64,
) -> i64 {
    if out_cap < HKDF_SHA256_HASH_LEN {
        return -1;
    }
    // SAFETY: Caller guarantees readable inputs and writable output room.
    let (Some(salt_slice), Some(ikm_slice), Some(out_slice)) = (
        unsafe { raw_slice(salt_ptr, salt_len) },
        unsafe { raw_slice(ikm_ptr, ikm_len) },
        unsafe { raw_slice_mut(out_ptr, HKDF_SHA256_HASH_LEN) },
    ) else {
        return -1;
    };
    let zero_salt = [0u8; 32];
    let effective_salt = if salt_slice.is_empty() {
        &zero_salt[..]
    } else {
        salt_slice
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, effective_salt);
    let prk = hmac::sign(&key, ikm_slice);
    out_slice.copy_from_slice(prk.as_ref());
    HKDF_SHA256_HASH_LEN
}

/// HKDF-SHA256 Expand directly from raw pointers into an output buffer.
/// Returns `out_len` on success, or `-1` on invalid arguments.
///
/// # Safety
/// Input ranges must be readable and `out_ptr` must be writable for `out_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_hkdf_sha256_expand_raw(
    prk_ptr: *const u8,
    prk_len: i64,
    info_ptr: *const u8,
    info_len: i64,
    out_ptr: *mut u8,
    out_len: i64,
) -> i64 {
    if !(0..=HKDF_SHA256_MAX_OUT).contains(&out_len) {
        return -1;
    }
    // SAFETY: Caller guarantees readable inputs.
    let (Some(prk_slice), Some(info_slice)) = (
        unsafe { raw_slice(prk_ptr, prk_len) },
        unsafe { raw_slice(info_ptr, info_len) },
    ) else {
        return -1;
    };
    if out_len == 0 {
        return 0;
    }
    // SAFETY: Caller guarantees `out_ptr` is writable for `out_len` bytes.
    let Some(out_slice) = (unsafe { raw_slice_mut(out_ptr, out_len) }) else {
        return -1;
    };
    let prk = hkdf::Prk::new_less_safe(hkdf::HKDF_SHA256, prk_slice);
    let info_parts = [info_slice];
    let Ok(okm) = prk.expand(&info_parts, HkdfOutputLen(out_slice.len())) else {
        return -1;
    };
    if okm.fill(out_slice).is_err() {
        // SAFETY: Wipe partial output on failure.
        unsafe { wipe_raw(out_ptr, out_slice.len()) };
        return -1;
    }
    out_len
}

/// Combined HKDF-SHA256 Extract + Expand directly from raw pointers into an
/// output buffer without exposing the intermediate PRK.
/// Returns `out_len` on success, or `-1` on invalid arguments.
///
/// # Safety
/// Input ranges must be readable and `out_ptr` must be writable for `out_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_hkdf_sha256_raw(
    ikm_ptr: *const u8,
    ikm_len: i64,
    salt_ptr: *const u8,
    salt_len: i64,
    info_ptr: *const u8,
    info_len: i64,
    out_ptr: *mut u8,
    out_len: i64,
) -> i64 {
    if !(0..=HKDF_SHA256_MAX_OUT).contains(&out_len) {
        return -1;
    }
    // SAFETY: Caller guarantees readable inputs.
    let (Some(ikm_slice), Some(salt_slice), Some(info_slice)) = (
        unsafe { raw_slice(ikm_ptr, ikm_len) },
        unsafe { raw_slice(salt_ptr, salt_len) },
        unsafe { raw_slice(info_ptr, info_len) },
    ) else {
        return -1;
    };
    if out_len == 0 {
        return 0;
    }
    // SAFETY: Caller guarantees `out_ptr` is writable for `out_len` bytes.
    let Some(out_slice) = (unsafe { raw_slice_mut(out_ptr, out_len) }) else {
        return -1;
    };
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, salt_slice);
    let prk = salt.extract(ikm_slice);
    let info_parts = [info_slice];
    let Ok(okm) = prk.expand(&info_parts, HkdfOutputLen(out_slice.len())) else {
        return -1;
    };
    if okm.fill(out_slice).is_err() {
        // SAFETY: Wipe partial output on failure.
        unsafe { wipe_raw(out_ptr, out_slice.len()) };
        return -1;
    }
    out_len
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    fn from_hex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn pre_expanded_key_is_send_and_sync() {
        assert_send_sync::<aead::LessSafeKey>();
        assert_send_sync::<PreExpandedKey>();
    }

    #[test]
    fn secret_wipe_zeroes_buffer_and_ignores_invalid_args() {
        let mut buf = [0xAAu8; 64];
        unsafe {
            pith_secret_wipe(std::ptr::null_mut(), 64);
            pith_secret_wipe(buf.as_mut_ptr(), 0);
            pith_secret_wipe(buf.as_mut_ptr(), -5);
        }
        assert!(buf.iter().all(|&b| b == 0xAA));

        unsafe { pith_secret_wipe(buf.as_mut_ptr(), buf.len() as i64) };
        for i in 0..buf.len() {
            let b = unsafe { std::ptr::read_volatile(buf.as_ptr().add(i)) };
            assert_eq!(b, 0);
        }
    }

    #[test]
    fn secret_random_fills_and_validates() {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        unsafe {
            assert_eq!(pith_secret_random(a.as_mut_ptr(), 32), 1);
            assert_eq!(pith_secret_random(b.as_mut_ptr(), 32), 1);
            assert_ne!(a, b);
            assert_eq!(pith_secret_random(std::ptr::null_mut(), 0), 1);
            assert_eq!(pith_secret_random(std::ptr::null_mut(), 16), 0);
            assert_eq!(pith_secret_random(a.as_mut_ptr(), -1), 0);
            assert_eq!(pith_secret_random(a.as_mut_ptr(), MAX_SECRET_RANDOM_BYTES + 1), 0);
        }
    }

    #[test]
    fn secret_eq_checks_slices_in_constant_time() {
        let a = b"secret-key-bytes";
        let b = b"secret-key-bytes";
        let c = b"secret-key-bytez";
        let d = b"short";
        unsafe {
            assert_eq!(pith_secret_eq(a.as_ptr(), a.len() as i64, b.as_ptr(), b.len() as i64), 1);
            assert_eq!(pith_secret_eq(a.as_ptr(), a.len() as i64, c.as_ptr(), c.len() as i64), 0);
            assert_eq!(pith_secret_eq(a.as_ptr(), a.len() as i64, d.as_ptr(), d.len() as i64), 0);
            assert_eq!(pith_secret_eq(std::ptr::null(), 0, std::ptr::null(), 0), 1);
            assert_eq!(pith_secret_eq(std::ptr::null(), 4, b.as_ptr(), 4), 0);
            assert_eq!(pith_secret_eq(a.as_ptr(), -1, b.as_ptr(), -1), 0);
        }
    }

    #[test]
    fn aead_key_round_trips_wipes_on_auth_failure_and_closes() {
        let key = [0u8; 32];
        let nonce = [0u8; 12];
        let aad = b"header";
        let pt = b"secret payload bytes";

        for (cipher, klen) in [(1i64, 16i64), (2i64, 32i64), (3i64, 32i64)] {
            unsafe {
                // Invalid key lengths fail cleanly.
                assert_eq!(pith_aead_key_new(cipher, key.as_ptr(), klen - 1), 0);
                let h = pith_aead_key_new(cipher, key.as_ptr(), klen);
                assert_ne!(h, 0);

                // Empty plaintext round-trip.
                let mut empty_ct = [0u8; 16];
                assert_eq!(
                    pith_aead_key_seal_raw(h, nonce.as_ptr(), 12, std::ptr::null(), 0, std::ptr::null(), 0, empty_ct.as_mut_ptr()),
                    16
                );
                assert_eq!(
                    pith_aead_key_open_raw(h, nonce.as_ptr(), 12, std::ptr::null(), 0, empty_ct.as_ptr(), 16, std::ptr::null_mut()),
                    0
                );

                // Non-empty plaintext round-trip.
                let mut ct = vec![0u8; pt.len() + 16];
                assert_eq!(
                    pith_aead_key_seal_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, pt.as_ptr(), pt.len() as i64, ct.as_mut_ptr()),
                    (pt.len() + 16) as i64
                );
                let mut opened = vec![0xFFu8; pt.len()];
                assert_eq!(
                    pith_aead_key_open_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, ct.as_ptr(), ct.len() as i64, opened.as_mut_ptr()),
                    pt.len() as i64
                );
                assert_eq!(&opened[..], &pt[..]);

                // Tampered tag must fail AND wipe the output scratch buffer.
                let last = ct.len() - 1;
                ct[last] ^= 0x01;
                opened.fill(0x55);
                assert_eq!(
                    pith_aead_key_open_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, ct.as_ptr(), ct.len() as i64, opened.as_mut_ptr()),
                    -1
                );
                assert!(opened.iter().all(|&b| b == 0));

                // Close is idempotent and prevents further use.
                pith_aead_key_close(h);
                pith_aead_key_close(h);
                assert_eq!(
                    pith_aead_key_seal_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, pt.as_ptr(), pt.len() as i64, ct.as_mut_ptr()),
                    -2
                );
                assert_eq!(
                    pith_aead_key_open_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, ct.as_ptr(), ct.len() as i64, opened.as_mut_ptr()),
                    -2
                );

                pith_aead_key_drop(h);
            }
        }
    }

    #[test]
    fn aead_key_in_place_and_overlapping_buffers() {
        let key = [0x11u8; 32];
        let nonce = [0x22u8; 12];
        let aad = b"frame-aad";
        let pt = b"overlapping-aead-plaintext-payload";

        for (cipher, klen) in [(1i64, 16i64), (2i64, 32i64), (3i64, 32i64)] {
            unsafe {
                let h = pith_aead_key_new(cipher, key.as_ptr(), klen);
                assert_ne!(h, 0);

                // 1. Exact in-place seal (out_ptr == pt_ptr) and exact in-place open (out_ptr == ct_ptr).
                let mut buf = vec![0u8; pt.len() + 16];
                buf[..pt.len()].copy_from_slice(pt);
                let base = buf.as_mut_ptr();
                assert_eq!(
                    pith_aead_key_seal_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, base, pt.len() as i64, base),
                    (pt.len() + 16) as i64
                );
                let sealed_copy = buf.clone();
                assert_eq!(
                    pith_aead_key_open_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, base, buf.len() as i64, base),
                    pt.len() as i64
                );
                assert_eq!(&buf[..pt.len()], pt);

                // 2. Forward-shifted overlapping seal (out_ptr = pt_ptr + 4) and forward-shifted open
                // (out_ptr = ct_ptr + 4, which overwrites part of the tag during copy).
                let mut fwd = vec![0u8; pt.len() + 32];
                fwd[..pt.len()].copy_from_slice(pt);
                let fp = fwd.as_mut_ptr();
                assert_eq!(
                    pith_aead_key_seal_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, fp, pt.len() as i64, fp.add(4)),
                    (pt.len() + 16) as i64
                );
                assert_eq!(&fwd[4..4 + pt.len() + 16], &sealed_copy[..]);
                assert_eq!(
                    pith_aead_key_open_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, fp.add(4), (pt.len() + 16) as i64, fp.add(8)),
                    pt.len() as i64
                );
                assert_eq!(&fwd[8..8 + pt.len()], pt);

                // 3. Backward-shifted overlapping seal (out_ptr = pt_ptr - 4) and open (out_ptr = ct_ptr - 4).
                let mut bwd = vec![0u8; pt.len() + 32];
                bwd[8..8 + pt.len()].copy_from_slice(pt);
                let bp = bwd.as_mut_ptr();
                assert_eq!(
                    pith_aead_key_seal_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, bp.add(8), pt.len() as i64, bp.add(4)),
                    (pt.len() + 16) as i64
                );
                assert_eq!(&bwd[4..4 + pt.len() + 16], &sealed_copy[..]);
                assert_eq!(
                    pith_aead_key_open_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, bp.add(4), (pt.len() + 16) as i64, bp),
                    pt.len() as i64
                );
                assert_eq!(&bwd[..pt.len()], pt);

                // 4. Auth failure on in-place and shifted-overlapping open wipes the output range.
                let mut bad_inplace = sealed_copy.clone();
                let last = bad_inplace.len() - 1;
                bad_inplace[last] ^= 0x80;
                let bip = bad_inplace.as_mut_ptr();
                assert_eq!(
                    pith_aead_key_open_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, bip, bad_inplace.len() as i64, bip),
                    -1
                );
                assert!(bad_inplace[..pt.len()].iter().all(|&b| b == 0));

                let mut bad_shift = vec![0xAAu8; pt.len() + 32];
                bad_shift[..sealed_copy.len()].copy_from_slice(&sealed_copy);
                bad_shift[sealed_copy.len() - 1] ^= 0x04;
                let bsp = bad_shift.as_mut_ptr();
                assert_eq!(
                    pith_aead_key_open_raw(h, nonce.as_ptr(), 12, aad.as_ptr(), aad.len() as i64, bsp, sealed_copy.len() as i64, bsp.add(4)),
                    -1
                );
                assert!(bad_shift[4..4 + pt.len()].iter().all(|&b| b == 0));

                pith_aead_key_drop(h);
            }
        }
    }

    #[test]
    fn aead_key_concurrent_seal_open_and_close() {
        let key = [0x42u8; 32];
        let handle = unsafe { pith_aead_key_new(2, key.as_ptr(), 32) };
        assert_ne!(handle, 0);

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
        let mut threads = Vec::new();
        for tid in 0..4u8 {
            let b = barrier.clone();
            threads.push(std::thread::spawn(move || {
                b.wait();
                let mut ct = [0u8; 48];
                let mut out = [0u8; 32];
                let pt = [tid; 32];
                let mut nonce = [0u8; 12];
                nonce[0] = tid;
                for i in 0..2000u32 {
                    nonce[4..8].copy_from_slice(&i.to_le_bytes());
                    let n = unsafe {
                        pith_aead_key_seal_raw(
                            handle,
                            nonce.as_ptr(),
                            12,
                            std::ptr::null(),
                            0,
                            pt.as_ptr(),
                            32,
                            ct.as_mut_ptr(),
                        )
                    };
                    if n == -2 {
                        break;
                    }
                    assert_eq!(n, 48);
                    let m = unsafe {
                        pith_aead_key_open_raw(
                            handle,
                            nonce.as_ptr(),
                            12,
                            std::ptr::null(),
                            0,
                            ct.as_ptr(),
                            48,
                            out.as_mut_ptr(),
                        )
                    };
                    if m == -2 {
                        break;
                    }
                    assert_eq!(m, 32);
                    assert_eq!(out, pt);
                }
            }));
        }

        barrier.wait();
        std::thread::yield_now();
        unsafe { pith_aead_key_close(handle) };
        for t in threads {
            t.join().unwrap();
        }
        unsafe { pith_aead_key_drop(handle) };
    }

    #[test]
    fn hmac_and_hkdf_raw_match_rfc_vectors() {
        // RFC 4231 Test Case 1 for HMAC-SHA256 / SHA384 / SHA512
        let key = [0x0bu8; 20];
        let msg = b"Hi There";
        let mut tag = [0u8; 64];
        unsafe {
            assert_eq!(
                pith_hmac_raw(1, key.as_ptr(), 20, msg.as_ptr(), 8, tag.as_mut_ptr(), 32),
                32
            );
            let exp256 = from_hex("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7");
            assert_eq!(&tag[..32], &exp256[..]);
            assert_eq!(
                pith_hmac_verify_raw(1, key.as_ptr(), 20, msg.as_ptr(), 8, exp256.as_ptr(), 32),
                1
            );
            assert_eq!(
                pith_hmac_verify_raw(1, key.as_ptr(), 20, b"hi there".as_ptr(), 8, exp256.as_ptr(), 32),
                0
            );

            assert_eq!(
                pith_hmac_raw(3, key.as_ptr(), 20, msg.as_ptr(), 8, tag.as_mut_ptr(), 64),
                64
            );
            let exp512 = from_hex(
                "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cdedaa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854",
            );
            assert_eq!(&tag[..64], &exp512[..]);
            assert_eq!(
                pith_hmac_verify_raw(3, key.as_ptr(), 20, msg.as_ptr(), 8, exp512.as_ptr(), 64),
                1
            );
        }

        // RFC 5869 Test Case 1 for HKDF-SHA256
        let ikm = [0x0bu8; 22];
        let salt = from_hex("000102030405060708090a0b0c");
        let info = from_hex("f0f1f2f3f4f5f6f7f8f9");
        let exp_prk = from_hex("077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5");
        let exp_okm = from_hex(
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
        );

        let mut prk = [0u8; 32];
        let mut okm = [0u8; 42];
        let mut okm2 = [0u8; 42];
        unsafe {
            assert_eq!(
                pith_hkdf_sha256_extract_raw(salt.as_ptr(), salt.len() as i64, ikm.as_ptr(), ikm.len() as i64, prk.as_mut_ptr(), 32),
                32
            );
            assert_eq!(&prk[..], &exp_prk[..]);
            assert_eq!(
                pith_hkdf_sha256_expand_raw(prk.as_ptr(), 32, info.as_ptr(), info.len() as i64, okm.as_mut_ptr(), 42),
                42
            );
            assert_eq!(&okm[..], &exp_okm[..]);
            assert_eq!(
                pith_hkdf_sha256_raw(ikm.as_ptr(), ikm.len() as i64, salt.as_ptr(), salt.len() as i64, info.as_ptr(), info.len() as i64, okm2.as_mut_ptr(), 42),
                42
            );
            assert_eq!(&okm2[..], &exp_okm[..]);
            // Zero output length succeeds, oversized fails.
            assert_eq!(
                pith_hkdf_sha256_raw(ikm.as_ptr(), ikm.len() as i64, std::ptr::null(), 0, std::ptr::null(), 0, std::ptr::null_mut(), 0),
                0
            );
            assert_eq!(
                pith_hkdf_sha256_raw(ikm.as_ptr(), ikm.len() as i64, std::ptr::null(), 0, std::ptr::null(), 0, okm.as_mut_ptr(), HKDF_SHA256_MAX_OUT + 1),
                -1
            );
        }
    }
}
