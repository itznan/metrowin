use crate::error::{MetroError, MetroResult};
use std::fmt;

/// Matches `PlatformSettings.desktop.kt` `WINDOWS_SECRET_ENTROPY` byte-for-byte.
pub const WINDOWS_SECRET_ENTROPY: &[u8] = b"MetrolistDesktopSecretsV1";

/// Abstract cipher port protecting secret settings blobs at rest.
pub trait SecretCipher: Send + Sync {
    fn protect(&self, plaintext: &[u8]) -> MetroResult<Vec<u8>>;
    fn unprotect(&self, ciphertext: &[u8]) -> MetroResult<Vec<u8>>;
}

/// Platform default cipher: Windows DPAPI on Windows, explicit unsupported error elsewhere unless overridden in tests.
pub fn platform_secret_cipher() -> Box<dyn SecretCipher> {
    #[cfg(windows)]
    {
        Box::new(Win32DpapiCipher)
    }
    #[cfg(not(windows))]
    {
        Box::new(UnsupportedSecretCipher)
    }
}

#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct UnsupportedSecretCipher;

#[cfg(not(windows))]
impl SecretCipher for UnsupportedSecretCipher {
    fn protect(&self, _plaintext: &[u8]) -> MetroResult<Vec<u8>> {
        Err(MetroError::Unsupported(
            "Windows DPAPI secret store is only supported on Windows".to_owned(),
        ))
    }

    fn unprotect(&self, _ciphertext: &[u8]) -> MetroResult<Vec<u8>> {
        Err(MetroError::Unsupported(
            "Windows DPAPI secret store is only supported on Windows".to_owned(),
        ))
    }
}

/// Windows DPAPI current-user encryption (`CryptProtectData` / `CryptUnprotectData`).
#[cfg(windows)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32DpapiCipher;

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_dpapi_impl {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData,
    };

    pub(super) fn protect_dpapi(plaintext: &[u8]) -> MetroResult<Vec<u8>> {
        let len = u32::try_from(plaintext.len()).map_err(|_| {
            MetroError::InvalidInput("secret payload too large for DPAPI".to_owned())
        })?;
        let entropy_len =
            u32::try_from(WINDOWS_SECRET_ENTROPY.len()).expect("const entropy fits u32");
        let input_blob = CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: if plaintext.is_empty() {
                null_mut()
            } else {
                plaintext.as_ptr().cast_mut()
            },
        };
        let entropy_blob = CRYPT_INTEGER_BLOB {
            cbData: entropy_len,
            pbData: WINDOWS_SECRET_ENTROPY.as_ptr().cast_mut(),
        };
        let mut output_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };

        // SAFETY: Input blobs reference valid slices for the synchronous Win32 call;
        // output_blob buffer is allocated by CryptProtectData and freed below via LocalFree.
        let ok = unsafe {
            CryptProtectData(
                &input_blob,
                null(),
                &entropy_blob,
                null_mut(),
                null(),
                0,
                &mut output_blob,
            )
        };
        if ok == 0 {
            return Err(MetroError::Storage(format!(
                "Win32 CryptProtectData failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        // SAFETY: output_blob.pbData is valid for output_blob.cbData bytes until LocalFree.
        let protected = unsafe {
            let slice = std::slice::from_raw_parts(output_blob.pbData, output_blob.cbData as usize)
                .to_vec();
            LocalFree(output_blob.pbData.cast());
            slice
        };
        Ok(protected)
    }

    pub(super) fn unprotect_dpapi(ciphertext: &[u8]) -> MetroResult<Vec<u8>> {
        let len = u32::try_from(ciphertext.len())
            .map_err(|_| MetroError::InvalidInput("ciphertext too large for DPAPI".to_owned()))?;
        let entropy_len =
            u32::try_from(WINDOWS_SECRET_ENTROPY.len()).expect("const entropy fits u32");
        let input_blob = CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: if ciphertext.is_empty() {
                null_mut()
            } else {
                ciphertext.as_ptr().cast_mut()
            },
        };
        let entropy_blob = CRYPT_INTEGER_BLOB {
            cbData: entropy_len,
            pbData: WINDOWS_SECRET_ENTROPY.as_ptr().cast_mut(),
        };
        let mut output_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };

        // SAFETY: Input blobs reference valid slices; output_blob is allocated by DPAPI and freed via LocalFree.
        let ok = unsafe {
            CryptUnprotectData(
                &input_blob,
                null_mut(),
                &entropy_blob,
                null_mut(),
                null(),
                0,
                &mut output_blob,
            )
        };
        if ok == 0 {
            return Err(MetroError::Storage(format!(
                "Win32 CryptUnprotectData failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        // SAFETY: output_blob.pbData is valid for output_blob.cbData bytes until LocalFree;
        // zero buffer before LocalFree so plaintext secrets do not remain on heap.
        let mut plain = unsafe {
            let out_slice =
                std::slice::from_raw_parts_mut(output_blob.pbData, output_blob.cbData as usize);
            let copy = out_slice.to_vec();
            out_slice.fill(0);
            LocalFree(output_blob.pbData.cast());
            copy
        };
        let result = plain.clone();
        plain.fill(0);
        Ok(result)
    }
}

#[cfg(windows)]
impl SecretCipher for Win32DpapiCipher {
    fn protect(&self, plaintext: &[u8]) -> MetroResult<Vec<u8>> {
        windows_dpapi_impl::protect_dpapi(plaintext)
    }

    fn unprotect(&self, ciphertext: &[u8]) -> MetroResult<Vec<u8>> {
        windows_dpapi_impl::unprotect_dpapi(ciphertext)
    }
}

impl fmt::Debug for dyn SecretCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretCipher(..)")
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_dpapi_round_trip_and_tamper_rejection() {
        let cipher = Win32DpapiCipher;
        let payload = b"innerTubeCookie=SAPISID=abc123; __Secure-3PSID=xyz789\n";
        let encrypted = cipher.protect(payload).expect("DPAPI protect succeeds");
        assert_ne!(encrypted.as_slice(), payload);

        let decrypted = cipher
            .unprotect(&encrypted)
            .expect("DPAPI unprotect succeeds");
        assert_eq!(decrypted.as_slice(), payload);

        let mut corrupted = encrypted;
        corrupted[0] ^= 0xFF;
        assert!(cipher.unprotect(&corrupted).is_err());
    }
}
