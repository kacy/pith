//! Cryptographic native kernels backed by `ring`: AEAD (AES-GCM, ChaCha20-Poly1305),
//! X25519 / P-256 / P-384 ECDH key agreement, RSA / ECDSA / Ed25519 signing and
//! verification, HKDF/HMAC, and CSPRNG bytes.
//!
//! Higher-level TLS 1.3/1.2 and X.509 certificate validation live in Pith `std/`.

use crate::blocking;
use crate::bytes::{pith_bytes_from_vec, with_bytes, with_bytes2, with_bytes3, with_bytes4};
use crate::int_hash::IntMap;
use ring::{aead, agreement, rand, signature};
use std::fs;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// Offload pool for CPU/IO-heavy crypto operations (Argon2id password hashing
/// and OS CA bundle loading) so green workers stay responsive and cycle-GC STW
/// never times out waiting for them.
static CRYPTO_POOL: blocking::Pool = blocking::Pool::new("pith-crypto", 4);

struct EcdhKeyEntry {
    public_key: Vec<u8>,
    private_key: Mutex<Option<agreement::EphemeralPrivateKey>>,
}

static NEXT_ECDH_KEY_ID: AtomicI64 = AtomicI64::new(1);
static ECDH_KEYS: LazyLock<Mutex<IntMap<i64, Arc<EcdhKeyEntry>>>> =
    LazyLock::new(|| Mutex::new(IntMap::default()));

fn lookup_ecdh_key(handle: i64) -> Option<Arc<EcdhKeyEntry>> {
    if handle <= 0 {
        return None;
    }
    let table = crate::sync::lock(&ECDH_KEYS);
    table.get(&handle).map(Arc::clone)
}

/// an AEAD key and nonce from raw bytes, or `None` for a key of the wrong
/// length or a nonce that is not 12 bytes.
fn aead_key_nonce(
    alg: &'static aead::Algorithm,
    key: &[u8],
    nonce: &[u8],
) -> Option<(aead::LessSafeKey, aead::Nonce)> {
    if nonce.len() != 12 {
        return None;
    }
    let unbound = aead::UnboundKey::new(alg, key).ok()?;
    let nonce = aead::Nonce::try_assume_unique_for_key(nonce).ok()?;
    Some((aead::LessSafeKey::new(unbound), nonce))
}

fn seal_impl(
    alg: &'static aead::Algorithm,
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> i64 {
    let Some((key, nonce)) = aead_key_nonce(alg, key, nonce) else {
        return 0;
    };
    let mut out = Vec::with_capacity(plaintext.len() + alg.tag_len());
    out.extend_from_slice(plaintext);
    if key
        .seal_in_place_append_tag(nonce, aead::Aad::from(aad), &mut out)
        .is_err()
    {
        return 0;
    }
    pith_bytes_from_vec(out)
}

fn open_impl(
    alg: &'static aead::Algorithm,
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> i64 {
    let Some((key, nonce)) = aead_key_nonce(alg, key, nonce) else {
        return 0;
    };
    let mut in_out = ciphertext.to_vec();
    let Ok(plain) = key.open_in_place(nonce, aead::Aad::from(aad), &mut in_out) else {
        return 0;
    };
    let plain_len = plain.len();
    in_out.truncate(plain_len);
    pith_bytes_from_vec(in_out)
}

fn verify_impl(
    alg: &'static dyn signature::VerificationAlgorithm,
    public_key: &[u8],
    message: &[u8],
    sig: &[u8],
) -> i64 {
    let key = signature::UnparsedPublicKey::new(alg, public_key);
    i64::from(key.verify(message, sig).is_ok())
}

fn sign_rsa_impl(encoding: &'static dyn signature::RsaEncoding, pkcs8: &[u8], message: &[u8]) -> i64 {
    let sig_out = {
        let _native = crate::cycle::native_bracket();
        let Ok(key_pair) = signature::RsaKeyPair::from_pkcs8(pkcs8) else {
            return 0;
        };
        let rng = rand::SystemRandom::new();
        let mut sig = vec![0_u8; key_pair.public().modulus_len()];
        if key_pair.sign(encoding, &rng, message, &mut sig).is_err() {
            return 0;
        }
        sig
    };
    pith_bytes_from_vec(sig_out)
}

fn sign_ecdsa_impl(
    alg: &'static signature::EcdsaSigningAlgorithm,
    pkcs8: &[u8],
    message: &[u8],
) -> i64 {
    let sig_out = {
        let _native = crate::cycle::native_bracket();
        let rng = rand::SystemRandom::new();
        let Ok(key_pair) = signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8, &rng) else {
            return 0;
        };
        let Ok(sig) = key_pair.sign(&rng, message) else {
            return 0;
        };
        sig.as_ref().to_vec()
    };
    pith_bytes_from_vec(sig_out)
}

fn sign_ed25519_impl(pkcs8: &[u8], message: &[u8]) -> i64 {
    let sig_out = {
        let _native = crate::cycle::native_bracket();
        let Ok(key_pair) = signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8) else {
            return 0;
        };
        key_pair.sign(message).as_ref().to_vec()
    };
    pith_bytes_from_vec(sig_out)
}

fn x25519_public_key_impl(entry: &EcdhKeyEntry) -> i64 {
    pith_bytes_from_vec(entry.public_key.clone())
}

fn x25519_shared_secret_impl(entry: &EcdhKeyEntry, peer: &[u8]) -> i64 {
    let private_key = {
        let mut guard = crate::sync::lock(&entry.private_key);
        guard.take()
    };
    let Some(private_key) = private_key else {
        return 0;
    };
    let peer_key = agreement::UnparsedPublicKey::new(private_key.algorithm(), peer);
    agreement::agree_ephemeral(private_key, &peer_key, |secret| {
        pith_bytes_from_vec(secret.to_vec())
    })
    .unwrap_or(0)
}

fn blake2b_impl(data: &[u8], key: &[u8], out_len: i64) -> i64 {
    if out_len < 1 || out_len > crate::blake2b::MAX_OUT_LEN as i64 {
        return 0;
    }
    match crate::blake2b::hash(out_len as usize, key, data) {
        Some(digest) => pith_bytes_from_vec(digest),
        None => 0,
    }
}

fn argon2id_impl(
    password: &[u8],
    salt: &[u8],
    passes: i64,
    memory_kib: i64,
    lanes: i64,
    out_len: i64,
) -> i64 {
    // the argon2 module re-validates ranges; these checks only make the
    // i64 -> u32/usize conversions safe
    if passes < 0 || memory_kib < 0 || lanes < 0 || out_len < 0 {
        return 0;
    }
    if passes > u32::MAX as i64 || memory_kib > u32::MAX as i64 || lanes > u32::MAX as i64 {
        return 0;
    }
    let passes = passes as u32;
    let memory_kib = memory_kib as u32;
    let lanes = lanes as u32;
    let out_len = out_len as usize;
    // Offload onto `CRYPTO_POOL` when on a green worker (and wrap in a
    // `native_bracket()` when running inline) so password hashing never
    // starves green tasks or stalls cycle-GC stop-the-world.
    let tag_opt = blocking::run_or_inline(
        &CRYPTO_POOL,
        || crate::argon2::argon2id(password, salt, b"", b"", passes, memory_kib, lanes, out_len).ok(),
        || {
            let mut pw = password.to_vec();
            let s = salt.to_vec();
            move || {
                let res =
                    crate::argon2::argon2id(&pw, &s, b"", b"", passes, memory_kib, lanes, out_len)
                        .ok();
                crate::argon2::zeroize_bytes(&mut pw);
                res
            }
        },
    );
    match tag_opt {
        Some(tag) => pith_bytes_from_vec(tag),
        None => 0,
    }
}

/// encrypt `plaintext` and append the tag. every argument is a bytes handle;
/// the result is a bytes handle, or 0 when any input is invalid.
unsafe fn seal(alg: &'static aead::Algorithm, key: i64, nonce: i64, aad: i64, plaintext: i64) -> i64 {
    // SAFETY: All four handles are validated by `with_bytes4` before borrowing their slices.
    unsafe { with_bytes4(key, nonce, aad, plaintext, |k, n, a, p| seal_impl(alg, k, n, a, p)) }
        .unwrap_or(0)
}

/// check the tag and decrypt `ciphertext`. every argument is a bytes handle;
/// the result is a bytes handle, or 0 when any input is invalid or the tag
/// does not match.
unsafe fn open(alg: &'static aead::Algorithm, key: i64, nonce: i64, aad: i64, ciphertext: i64) -> i64 {
    // SAFETY: All four handles are validated by `with_bytes4` before borrowing their slices.
    unsafe {
        with_bytes4(key, nonce, aad, ciphertext, |k, n, a, c| {
            open_impl(alg, k, n, a, c)
        })
    }
    .unwrap_or(0)
}

/// 1 when `sig` is a valid signature of `message` under `public_key`, else 0.
/// every argument is a bytes handle; an invalid one verifies nothing.
unsafe fn verify(
    alg: &'static dyn signature::VerificationAlgorithm,
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: All three handles are validated by `with_bytes3` before borrowing their slices.
    unsafe { with_bytes3(public_key, message, sig, |pk, m, s| verify_impl(alg, pk, m, s)) }
        .unwrap_or(0)
}

/// sign `message` with an RSA key in pkcs#8 form. both arguments are bytes
/// handles; the result is a bytes handle, or 0 on an invalid input.
unsafe fn sign_rsa(encoding: &'static dyn signature::RsaEncoding, pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Both handles are validated by `with_bytes2` before borrowing their slices.
    unsafe { with_bytes2(pkcs8, message, |k, m| sign_rsa_impl(encoding, k, m)) }.unwrap_or(0)
}

/// sign `message` with an ECDSA key in pkcs#8 form. both arguments are bytes
/// handles; the result is a bytes handle, or 0 on an invalid input. the
/// per-signature nonce comes from the system rng inside ring and is never
/// chosen here, which is what keeps ecdsa keys from leaking through a
/// repeated nonce.
unsafe fn sign_ecdsa(alg: &'static signature::EcdsaSigningAlgorithm, pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Both handles are validated by `with_bytes2` before borrowing their slices.
    unsafe { with_bytes2(pkcs8, message, |k, m| sign_ecdsa_impl(alg, k, m)) }.unwrap_or(0)
}

fn ecdh_keygen(alg: &'static agreement::Algorithm) -> i64 {
    let rng = rand::SystemRandom::new();
    let Ok(key) = agreement::EphemeralPrivateKey::generate(alg, &rng) else {
        return 0;
    };
    let Ok(public_key) = key.compute_public_key() else {
        return 0;
    };
    let entry = Arc::new(EcdhKeyEntry {
        public_key: public_key.as_ref().to_vec(),
        private_key: Mutex::new(Some(key)),
    });
    let id = NEXT_ECDH_KEY_ID.fetch_add(1, Ordering::Relaxed);
    if id <= 0 {
        return 0;
    }
    let mut table = crate::sync::lock(&ECDH_KEYS);
    table.insert(id, entry);
    id
}

#[no_mangle]
pub extern "C" fn pith_crypto_x25519_keygen() -> i64 {
    ecdh_keygen(&agreement::X25519)
}

// a p-256 key rides the same handle plumbing as x25519: the private key
// remembers its own algorithm, so public_key/shared_secret/close serve both.
#[no_mangle]
pub extern "C" fn pith_crypto_p256_keygen() -> i64 {
    ecdh_keygen(&agreement::ECDH_P256)
}

/// Generate a P-384 (secp384r1) ephemeral key pair for ECDH.
#[no_mangle]
pub extern "C" fn pith_crypto_p384_keygen() -> i64 {
    ecdh_keygen(&agreement::ECDH_P384)
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_x25519_public_key(handle: i64) -> i64 {
    lookup_ecdh_key(handle)
        .map(|entry| x25519_public_key_impl(&entry))
        .unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_x25519_shared_secret(
    handle: i64,
    peer_public_key: i64,
) -> i64 {
    let Some(entry) = lookup_ecdh_key(handle) else {
        return 0;
    };
    // SAFETY: `peer_public_key` is validated by `with_bytes` before borrowing its slice.
    unsafe { with_bytes(peer_public_key, |peer| x25519_shared_secret_impl(&entry, peer)) }
        .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn pith_crypto_x25519_close(handle: i64) {
    if handle <= 0 {
        return;
    }
    let removed = {
        let mut table = crate::sync::lock(&ECDH_KEYS);
        table.remove(&handle)
    };
    drop(removed);
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_aes_256_gcm_seal(
    key: i64,
    nonce: i64,
    aad: i64,
    plaintext: i64,
) -> i64 {
    // SAFETY: Handles validated inside `seal`.
    unsafe { seal(&aead::AES_256_GCM, key, nonce, aad, plaintext) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_aes_256_gcm_open(
    key: i64,
    nonce: i64,
    aad: i64,
    ciphertext: i64,
) -> i64 {
    // SAFETY: Handles validated inside `open`.
    unsafe { open(&aead::AES_256_GCM, key, nonce, aad, ciphertext) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_aes_128_gcm_seal(
    key: i64,
    nonce: i64,
    aad: i64,
    plaintext: i64,
) -> i64 {
    // SAFETY: Handles validated inside `seal`.
    unsafe { seal(&aead::AES_128_GCM, key, nonce, aad, plaintext) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_aes_128_gcm_open(
    key: i64,
    nonce: i64,
    aad: i64,
    ciphertext: i64,
) -> i64 {
    // SAFETY: Handles validated inside `open`.
    unsafe { open(&aead::AES_128_GCM, key, nonce, aad, ciphertext) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_chacha20_poly1305_seal(
    key: i64,
    nonce: i64,
    aad: i64,
    plaintext: i64,
) -> i64 {
    // SAFETY: Handles validated inside `seal`.
    unsafe { seal(&aead::CHACHA20_POLY1305, key, nonce, aad, plaintext) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_chacha20_poly1305_open(
    key: i64,
    nonce: i64,
    aad: i64,
    ciphertext: i64,
) -> i64 {
    // SAFETY: Handles validated inside `open`.
    unsafe { open(&aead::CHACHA20_POLY1305, key, nonce, aad, ciphertext) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_ed25519(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::ED25519, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_ecdsa_p256_sha256_asn1(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::ECDSA_P256_SHA256_ASN1, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_ecdsa_p256_sha384_asn1(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::ECDSA_P256_SHA384_ASN1, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_ecdsa_p384_sha384_asn1(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::ECDSA_P384_SHA384_ASN1, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_rsa_pkcs1_sha256(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::RSA_PKCS1_2048_8192_SHA256, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_rsa_pkcs1_sha384(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::RSA_PKCS1_2048_8192_SHA384, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_rsa_pss_sha256(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::RSA_PSS_2048_8192_SHA256, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_rsa_pss_sha384(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::RSA_PSS_2048_8192_SHA384, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_rsa_pss_sha512(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::RSA_PSS_2048_8192_SHA512, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_verify_rsa_pkcs1_sha512(
    public_key: i64,
    message: i64,
    sig: i64,
) -> i64 {
    // SAFETY: Handles validated inside `verify`.
    unsafe { verify(&signature::RSA_PKCS1_2048_8192_SHA512, public_key, message, sig) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_rsa_pss_sha256_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Handles validated inside `sign_rsa`.
    unsafe { sign_rsa(&signature::RSA_PSS_SHA256, pkcs8, message) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_rsa_pss_sha384_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Handles validated inside `sign_rsa`.
    unsafe { sign_rsa(&signature::RSA_PSS_SHA384, pkcs8, message) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_rsa_pss_sha512_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Handles validated inside `sign_rsa`.
    unsafe { sign_rsa(&signature::RSA_PSS_SHA512, pkcs8, message) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_rsa_pkcs1_sha384_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Handles validated inside `sign_rsa`.
    unsafe { sign_rsa(&signature::RSA_PKCS1_SHA384, pkcs8, message) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_rsa_pkcs1_sha512_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Handles validated inside `sign_rsa`.
    unsafe { sign_rsa(&signature::RSA_PKCS1_SHA512, pkcs8, message) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_ecdsa_p384_sha384_asn1_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Handles validated inside `sign_ecdsa`.
    unsafe { sign_ecdsa(&signature::ECDSA_P384_SHA384_ASN1_SIGNING, pkcs8, message) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_rsa_pkcs1_sha256_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Handles validated inside `sign_rsa`.
    unsafe { sign_rsa(&signature::RSA_PKCS1_SHA256, pkcs8, message) }
}

/// Sign `message` with an ed25519 private key in pkcs#8 form. The
/// maybe_unchecked parser is what accepts openssl's output: openssl writes
/// pkcs#8 v1 (seed only), and ring's strict parser demands v2 with the
/// public key embedded. "unchecked" only skips the seed/public-key
/// consistency check that v1 makes impossible. The signature itself is
/// deterministic, so there is no rng to mishandle. Returns a 64-byte
/// signature handle, or 0 on a malformed key.
#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_ed25519_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Both handles are validated by `with_bytes2` before borrowing their slices.
    unsafe { with_bytes2(pkcs8, message, sign_ed25519_impl) }.unwrap_or(0)
}

/// Sign `message` with a p-256 private key in pkcs#8 form. Uses the FIXED
/// encoding, so the signature comes out as raw r‖s (64 bytes), the form jws
/// carries, rather than asn.1 der. Returns 0 on a malformed key.
#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_ecdsa_p256_sha256_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Handles validated inside `sign_ecdsa`.
    unsafe { sign_ecdsa(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8, message) }
}

/// Sign `message` with an ECDSA P-256 key (SHA-256), producing an ASN.1 DER
/// signature, the form TLS carries in ServerKeyExchange and CertificateVerify,
/// unlike the raw r||s of the FIXED variant above. Returns 0 on a malformed
/// key.
#[no_mangle]
pub unsafe extern "C" fn pith_crypto_sign_ecdsa_p256_sha256_asn1_pkcs8(pkcs8: i64, message: i64) -> i64 {
    // SAFETY: Handles validated inside `sign_ecdsa`.
    unsafe { sign_ecdsa(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8, message) }
}

/// BLAKE2b digest of `data`, keyed when `key` is non-empty. `out_len` selects
/// the digest length (1 to 64 bytes). Returns a bytes handle, or 0 on invalid
/// input.
#[no_mangle]
pub unsafe extern "C" fn pith_crypto_blake2b(data: i64, key: i64, out_len: i64) -> i64 {
    // SAFETY: Both handles are validated by `with_bytes2` before borrowing their slices.
    unsafe { with_bytes2(data, key, |d, k| blake2b_impl(d, k, out_len)) }.unwrap_or(0)
}

/// Argon2id tag for `password` and `salt` with the given time cost (passes),
/// memory cost (KiB), and parallelism. Returns a bytes handle, or 0 when a
/// parameter is out of range (including the runtime's memory-cost cap).
#[no_mangle]
pub unsafe extern "C" fn pith_crypto_argon2id(
    password: i64,
    salt: i64,
    passes: i64,
    memory_kib: i64,
    lanes: i64,
    out_len: i64,
) -> i64 {
    // SAFETY: Both handles are validated by `with_bytes2` before borrowing their slices.
    unsafe {
        with_bytes2(password, salt, |pw, s| {
            argon2id_impl(pw, s, passes, memory_kib, lanes, out_len)
        })
    }
    .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn pith_os_cert_roots_pem() -> *mut i8 {
    let mut candidates = Vec::new();
    // through the overlay, so a program that sets SSL_CERT_FILE from pith is
    // still heard: `set_env` no longer writes to libc (see `env_overlay`).
    if let Some(path) = crate::env_overlay::get("SSL_CERT_FILE") {
        candidates.push(path);
    }
    candidates.extend([
        "/etc/ssl/certs/ca-certificates.crt".to_string(),
        "/etc/pki/tls/certs/ca-bundle.crt".to_string(),
        "/etc/ssl/ca-bundle.pem".to_string(),
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem".to_string(),
    ]);

    let found = blocking::run(&CRYPTO_POOL, move || {
        for path in candidates {
            if let Ok(data) = fs::read(&path) {
                if data
                    .windows(27)
                    .any(|window| window == b"-----BEGIN CERTIFICATE-----")
                {
                    return Some(data);
                }
            }
        }
        None
    });
    match found {
        Some(data) => crate::pith_copy_bytes_to_cstring(&data),
        None => crate::pith_cstring_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_x25519_handles_return_safe_defaults() {
        unsafe {
            assert_eq!(pith_crypto_x25519_public_key(12345), 0);
            assert_eq!(pith_crypto_x25519_shared_secret(12345, 0), 0);
        }
        pith_crypto_x25519_close(12345);
    }

    #[test]
    fn closed_x25519_handle_is_rejected() {
        let handle = pith_crypto_x25519_keygen();
        assert!(handle > 0);
        pith_crypto_x25519_close(handle);
        unsafe {
            assert_eq!(pith_crypto_x25519_public_key(handle), 0);
            assert_eq!(pith_crypto_x25519_shared_secret(handle, 0), 0);
        }
        pith_crypto_x25519_close(handle);
    }

    #[test]
    fn concurrent_x25519_close_frees_once() {
        use std::sync::{Arc, Barrier};
        for _ in 0..64 {
            let handle = pith_crypto_x25519_keygen();
            assert!(handle > 0);
            let barrier = Arc::new(Barrier::new(4));
            let mut threads = Vec::new();
            for _ in 0..4 {
                let b = Arc::clone(&barrier);
                threads.push(std::thread::spawn(move || {
                    b.wait();
                    pith_crypto_x25519_close(handle);
                }));
            }
            for t in threads {
                t.join().unwrap();
            }
        }
    }

    #[test]
    fn concurrent_x25519_shared_secret_succeeds_at_most_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};
        for _ in 0..64 {
            let handle = pith_crypto_x25519_keygen();
            let peer_handle = pith_crypto_x25519_keygen();
            let peer_pub = unsafe { pith_crypto_x25519_public_key(peer_handle) };
            assert!(handle > 0 && peer_pub > 0);
            let barrier = Arc::new(Barrier::new(4));
            let successes = Arc::new(AtomicUsize::new(0));
            let mut threads = Vec::new();
            for i in 0..4 {
                let b = Arc::clone(&barrier);
                let s = Arc::clone(&successes);
                threads.push(std::thread::spawn(move || {
                    b.wait();
                    if i == 3 {
                        pith_crypto_x25519_close(handle);
                    } else if i == 2 {
                        let pk = unsafe { pith_crypto_x25519_public_key(handle) };
                        if pk != 0 {
                            unsafe { crate::bytes::pith_bytes_release(pk) };
                        }
                    } else {
                        let sec = unsafe { pith_crypto_x25519_shared_secret(handle, peer_pub) };
                        if sec != 0 {
                            s.fetch_add(1, Ordering::Relaxed);
                            unsafe { crate::bytes::pith_bytes_release(sec) };
                        }
                    }
                }));
            }
            for t in threads {
                t.join().unwrap();
            }
            assert!(successes.load(Ordering::Relaxed) <= 1);
            pith_crypto_x25519_close(handle);
            pith_crypto_x25519_close(peer_handle);
            unsafe { crate::bytes::pith_bytes_release(peer_pub) };
        }
    }
}
