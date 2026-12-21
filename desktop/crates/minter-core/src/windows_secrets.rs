//! Windows-only storage for the local Desktop profile.
use anyhow::{Context, Result, ensure};
use std::{
    io,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
        Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW,
    },
};
use zeroize::Zeroize;

pub fn restrict(path: &Path) -> Result<()> {
    let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
    ensure!(!name.contains(&0), "invalid file name");
    name.push(0);
    // Protected DACL. OWNER RIGHTS and LocalSystem only, no inherited grants.
    let acl: Vec<u16> = "D:P(A;;FA;;;OW)(A;;FA;;;SY)"
        .encode_utf16()
        .chain([0])
        .collect();
    let mut sd = null_mut();
    // SAFETY: both inputs are NUL-terminated and sd lives through SetFileSecurityW.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.as_ptr(),
            1,
            &mut sd,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let ok = SetFileSecurityW(
            name.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd,
        );
        let error = io::Error::last_os_error();
        LocalFree(sd);
        if ok == 0 {
            return Err(error).context("restrict private file permissions");
        }
    }
    Ok(())
}

fn dpapi(input: &[u8], protect: bool) -> Result<Vec<u8>> {
    ensure!(!input.is_empty(), "empty DPAPI input");
    let data = CRYPT_INTEGER_BLOB {
        cbData: input.len().try_into()?,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: DPAPI only reads data, allocates the successful output with
    // LocalAlloc, and returns its byte length. Copy and wipe before freeing.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &data,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &data,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error().into());
        }
        ensure!(!out.pbData.is_null(), "missing DPAPI output");
        let bytes = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let result = bytes.to_vec();
        bytes.zeroize();
        LocalFree(out.pbData.cast());
        Ok(result)
    }
}

pub fn protect(key: &str) -> Result<String> {
    Ok(format!(
        "dpapi:{}",
        hex::encode(dpapi(key.as_bytes(), true)?)
    ))
}

pub fn unprotect(blob: &str) -> Result<String> {
    Ok(String::from_utf8(dpapi(&hex::decode(blob)?, false)?)?)
}

#[test]
fn current_user_key_roundtrip() {
    let encoded = protect("test-secret").unwrap();
    assert!(!encoded.contains("test-secret"));
    assert_eq!(
        unprotect(encoded.strip_prefix("dpapi:").unwrap()).unwrap(),
        "test-secret"
    );
    assert!(unprotect("ff").is_err());
}
