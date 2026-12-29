//! What `std.crypto` needs from `ring`: ciphers that authenticate, key agreement, and
//! signatures. The Pith side checks the arguments, makes room for what these functions
//! write, and keeps the private keys that wait for an agreement.
//!
//! The numbers that name a cipher, a curve or a scheme are the ones in the Pith modules. A
//! function that doesn't know one fails like it does for a key that it can't use.

use ring::{aead, agreement, rand, signature};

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
