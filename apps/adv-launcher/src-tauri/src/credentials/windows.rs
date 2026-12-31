//! User-scoped DPAPI protection, with a distinct purpose per credential store.
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};
use zeroize::Zeroize;

fn blob(data: &[u8]) -> Option<CRYPT_INTEGER_BLOB> {
    Some(CRYPT_INTEGER_BLOB {
        cbData: data.len().try_into().ok()?,
        pbData: data.as_ptr().cast_mut(),
    })
}

pub(super) fn protect(scope: &str, data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
    let bytes = blob(data)?;
    let entropy = blob(scope.as_bytes())?;
    let mut out = CRYPT_INTEGER_BLOB::default();
    let flags = CRYPTPROTECT_UI_FORBIDDEN;
    // SAFETY: DPAPI reads both inputs during this call. On success it allocates
    // cbData bytes for the caller, released with LocalFree after the copy.
    unsafe {
        let ok = if encrypt {
            CryptProtectData(&bytes, null(), &entropy, null(), null(), flags, &mut out)
        } else {
            CryptUnprotectData(
                &bytes,
                null_mut(),
                &entropy,
                null(),
                null(),
                flags,
                &mut out,
            )
        };
        if ok == 0 || out.pbData.is_null() {
            return None;
        }
        let buf = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let result = buf.to_vec();
        buf.zeroize();
        LocalFree(out.pbData.cast());
        Some(result)
    }
}

// spec: HOST-VNDB-7
#[test]
fn dpapi_roundtrip_is_bound_to_the_store() {
    let data = b"local fixture";
    let sealed = protect("accounts", data, true).unwrap();
    assert_ne!(sealed, data);
    assert_eq!(protect("accounts", &sealed, false).unwrap(), data);
    assert!(protect("cloud", &sealed, false).is_none());
}
