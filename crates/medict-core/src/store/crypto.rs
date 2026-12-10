//! At-rest encryption of the dictation store (spec §4.3): Windows DPAPI in
//! user scope, so only the same Windows account can read the data back.
//! Elsewhere there is no backend yet (the system keychain is a later phase):
//! [`available`] is `false` and the store writes plaintext.

use anyhow::Result;

/// Whether this platform can encrypt. When `false`, [`protect`] and
/// [`unprotect`] return their input unchanged.
pub fn available() -> bool {
    cfg!(windows)
}

/// Encrypts `data` for the current Windows user.
#[cfg(windows)]
pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
    use windows::Win32::Security::Cryptography::{CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN};
    dpapi(data, |input, output| unsafe {
        CryptProtectData(
            input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            output,
        )
    })
}

/// Decrypts what [`protect`] produced for the current Windows user.
#[cfg(windows)]
pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN};
    dpapi(data, |input, output| unsafe {
        CryptUnprotectData(
            input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            output,
        )
    })
}

/// Runs one DPAPI call over `data` and copies out (then frees) its result.
#[cfg(windows)]
fn dpapi(
    data: &[u8],
    call: impl FnOnce(
        *const windows::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB,
        *mut windows::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB,
    ) -> windows::core::Result<()>,
) -> Result<Vec<u8>> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB;
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len())?,
        // DPAPI only reads the input.
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    call(&input, &mut output)?;
    // SAFETY: on success DPAPI hands over `cbData` bytes at `pbData`, which
    // the caller must free with LocalFree.
    let bytes = unsafe {
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(output.pbData.cast())));
        out
    };
    Ok(bytes)
}

/// No backend: returns `data` unchanged (see [`available`]).
#[cfg(not(windows))]
pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
    Ok(data.to_vec())
}

/// No backend: returns `data` unchanged (see [`available`]).
#[cfg(not(windows))]
pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
    Ok(data.to_vec())
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn dpapi_round_trip() {
        let secret = "paciente con fibrilación auricular".as_bytes();
        let sealed = super::protect(secret).expect("protect");
        assert_ne!(sealed, secret);
        assert_eq!(super::unprotect(&sealed).expect("unprotect"), secret);
    }
}
