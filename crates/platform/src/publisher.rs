//! Independent update trust anchor. Only the public P-256 key is part of the program.
//! Signatures are raw 32-byte r and s values, as used by Windows CNG and ECDsaCng.
use crate::util::{sha256_bytes, unhex};
use smooth_core::release::{self, Version, SIGNATURE_SIZE};
use windows::Win32::Security::Cryptography::*;

const KEY: &str = include_str!("../../../.github/update-key.hex");

pub fn verifies(version: Version, size: u64, sum: &str, signature: &[u8]) -> bool {
    if !(1..=release::LARGEST).contains(&size) || sum.len() != 64 || !sum.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    verify(KEY.trim(), release::message(version, size, sum).as_bytes(), signature)
}

fn verify(public: &str, message: &[u8], signature: &[u8]) -> bool {
    let Some(blob) = unhex(public) else { return false };
    if blob.len() != 72 || !blob.starts_with(b"ECS1\x20\0\0\0") || signature.len() != SIGNATURE_SIZE {
        return false;
    }
    let Some(hash) = sha256_bytes(message) else { return false };
    unsafe {
        let mut key = BCRYPT_KEY_HANDLE::default();
        if BCryptImportKeyPair(BCRYPT_ECDSA_P256_ALG_HANDLE, None, BCRYPT_ECCPUBLIC_BLOB, &mut key, &blob, 0).is_err() {
            return false;
        }
        let verified = BCryptVerifySignature(key, None, &hash, signature, BCRYPT_FLAGS(0)).is_ok();
        let _ = BCryptDestroyKey(key);
        verified
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verifies_p1363_and_rejects_changes_or_another_publisher() {
        // Fixture from a disposable .NET ECDsaCng key, unrelated to the release key.
        let public = "4543533120000000318c3b9fe2db4fb3fc53f5c93d72f22727a03bb265c869b9fd6b84a7a112fd474eb93713419a77a3e0a2dc76b2e0a05da0b90d59a330998c94fb2085168df99b";
        let mut sig = unhex("4aa9bb5a068286d959745dc7b890b4e23d6181d22d5a1557543b1108595427cea38ff519cb89276c541319ca5e9ff61f58e3cc6689435a0a91b9f2880b90ab6e").unwrap();
        assert_eq!(unhex(KEY.trim()).unwrap().len(), 72);
        assert!(verify(public, b"Smooth test only", &sig));
        assert!(!verify(KEY.trim(), b"Smooth test only", &sig));
        assert!(!verify(public, b"Smooth test only!", &sig));
        assert!(!verify(public, b"Smooth test only", &sig[..63]));
        assert!(!verify("00", b"Smooth test only", &sig));
        sig[63] ^= 1;
        assert!(!verify(public, b"Smooth test only", &sig));
    }
}
