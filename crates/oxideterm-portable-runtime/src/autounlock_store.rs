// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

//! OS storage for the portable auto-unlock key.
//!
//! Windows wraps the token with a non-exportable RSA key persisted in the
//! user's CNG key store, named by the vault identity: the common path makes
//! no credential-manager or DPAPI calls, which is the pattern behavioral
//! antivirus engines flag as credential theft. Legacy DPAPI blobs and
//! credential-manager entries are migrated once on first read. Non-Windows
//! platforms keep the native secret store.

use std::path::Path;

use oxideterm_secret_store::NativeSecretStore;
use zeroize::Zeroizing;

#[cfg(target_os = "windows")]
use zeroize::Zeroize;

#[cfg(target_os = "windows")]
use oxideterm_atomic_file::{durable_remove, durable_write};

#[cfg(target_os = "windows")]
use windows::core::{Free, HSTRING};

#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{HLOCAL, LocalFree};

#[cfg(target_os = "windows")]
use windows::Win32::Security::Cryptography::{
    BCRYPT_PKCS1_PADDING_INFO, BCRYPT_SHA256_ALGORITHM, CERT_KEY_SPEC, CRYPT_INTEGER_BLOB,
    CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData, MS_KEY_STORAGE_PROVIDER,
    NCRYPT_ALLOW_DECRYPT_FLAG, NCRYPT_EXPORT_POLICY_PROPERTY, NCRYPT_FLAGS, NCRYPT_KEY_HANDLE,
    NCRYPT_KEY_USAGE_PROPERTY, NCRYPT_LENGTH_PROPERTY, NCRYPT_PAD_PKCS1_FLAG, NCRYPT_PROV_HANDLE,
    NCRYPT_RSA_ALGORITHM, NCryptCreatePersistedKey, NCryptDecrypt, NCryptDeleteKey, NCryptEncrypt,
    NCryptFinalizeKey, NCryptOpenKey, NCryptOpenStorageProvider, NCryptSetProperty,
};

use super::keystore::PortableKeystoreError;

const PORTABLE_AUTO_UNLOCK_SERVICE: &str = "com.oxideterm.portable-auto-unlock";

#[cfg(target_os = "windows")]
const AUTO_UNLOCK_TOKEN_FILE_SUFFIX: &str = "autounlock";

// Fixed application entropy for legacy DPAPI blobs. It is not a secret; it
// only prevents unrelated DPAPI consumers from decrypting a blob without
// this exact byte string.
#[cfg(target_os = "windows")]
const AUTO_UNLOCK_DPAPI_ENTROPY: &[u8] = b"OxideTerm.PortableAutoUnlock.v1";

#[cfg(any(target_os = "windows", test))]
const NCRYPT_RSA_KEY_LENGTH: u32 = 2048;

// The RSA-2048 ciphertext length doubles as the wrapped form's marker.
#[cfg(any(target_os = "windows", test))]
const NCRYPT_RSA_CIPHERTEXT_LEN: usize = 256;

// CryptProtectData blobs start with this version word and GUID, so a legacy
// blob stays recognizable even when it happens to match the RSA ciphertext
// length.
#[cfg(any(target_os = "windows", test))]
const DPAPI_BLOB_MAGIC: &[u8] = &[
    0x01, 0x00, 0x00, 0x00, 0xd0, 0x8c, 0x9d, 0xdf, 0x01, 0x15, 0xd1, 0x11,
];

fn legacy_store() -> NativeSecretStore {
    // The legacy entry lives in the OS credential manager; bypass the app
    // vault so reads and deletes target the system store even while the
    // vault is open.
    NativeSecretStore::os_only(PORTABLE_AUTO_UNLOCK_SERVICE)
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, PartialEq, Eq)]
enum AutoUnlockBlobKind {
    LegacyDpapi,
    Ksp,
    Invalid,
}

// Classification is pure byte logic so it stays testable on non-Windows CI
// hosts.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn classify_auto_unlock_blob(bytes: &[u8]) -> AutoUnlockBlobKind {
    if bytes.starts_with(DPAPI_BLOB_MAGIC) {
        AutoUnlockBlobKind::LegacyDpapi
    } else if bytes.len() == NCRYPT_RSA_CIPHERTEXT_LEN {
        AutoUnlockBlobKind::Ksp
    } else {
        AutoUnlockBlobKind::Invalid
    }
}

/// Persists the auto-unlock token. On Windows the token is wrapped with the
/// vault's CNG key and written next to the vault; the legacy credential
/// manager entry is removed afterwards so later launches never read the
/// credential manager.
pub fn store_auto_unlock_token(
    vault_path: &Path,
    vault_identity: &str,
    account: &str,
    token: &str,
) -> Result<(), PortableKeystoreError> {
    #[cfg(target_os = "windows")]
    {
        let wrapped = protect_token(vault_identity, token)?;
        durable_write(&token_file_path(vault_path), wrapped.as_slice())
            .map_err(PortableKeystoreError::Io)?;
        remove_legacy_entry(account);
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (vault_path, vault_identity);
        legacy_store()
            .store(account, token)
            .map_err(|_| PortableKeystoreError::CredentialStore)
    }
}

/// Removes the legacy credential manager entry. The deletion is best
/// effort: a leftover entry cannot unlock the vault on its own, and
/// `delete_auto_unlock_token` retries the cleanup when the portable
/// keystore is removed.
#[cfg(target_os = "windows")]
fn remove_legacy_entry(account: &str) {
    let _ = legacy_store().delete(account);
}

/// Loads the auto-unlock token, returning `None` when automatic unlock is
/// not configured. On Windows legacy forms are migrated once into the CNG
/// wrapped file: the file write must succeed before the legacy source is
/// dropped, so a failure leaves it as the fallback for the next start.
pub fn take_auto_unlock_token(
    vault_path: &Path,
    vault_identity: &str,
    account: &str,
) -> Result<Option<Zeroizing<String>>, PortableKeystoreError> {
    #[cfg(target_os = "windows")]
    {
        let path = token_file_path(vault_path);
        match std::fs::read(&path) {
            Ok(bytes) => {
                let token = match classify_auto_unlock_blob(&bytes) {
                    AutoUnlockBlobKind::Ksp => match unwrap_token(vault_identity, &bytes) {
                        Some(token) => token,
                        // A stale credential must not block the password
                        // fallback or be retried on every subsequent launch.
                        None => return Err(discard_stale_token(&path)),
                    },
                    AutoUnlockBlobKind::LegacyDpapi => {
                        let token = match legacy_dpapi_token(&bytes) {
                            Some(token) => token,
                            None => return Err(discard_stale_token(&path)),
                        };
                        // Migrate the legacy blob into the CNG form in place;
                        // a write failure keeps the blob as the fallback.
                        let wrapped = protect_token(vault_identity, &token)?;
                        durable_write(&path, wrapped.as_slice())
                            .map_err(PortableKeystoreError::Io)?;
                        token
                    }
                    AutoUnlockBlobKind::Invalid => {
                        return Err(discard_stale_token(&path));
                    }
                };
                return Ok(Some(token));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(PortableKeystoreError::Io(error)),
        }
        let Some(token) = legacy_store()
            .get(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)?
        else {
            return Ok(None);
        };
        let wrapped = protect_token(vault_identity, &token)?;
        durable_write(&path, wrapped.as_slice()).map_err(PortableKeystoreError::Io)?;
        remove_legacy_entry(account);
        Ok(Some(token))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (vault_path, vault_identity);
        legacy_store()
            .get(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)
    }
}

/// Reports whether an auto-unlock token exists without loading it.
pub fn auto_unlock_token_exists(
    vault_path: &Path,
    account: &str,
) -> Result<bool, PortableKeystoreError> {
    #[cfg(target_os = "windows")]
    {
        if token_file_path(vault_path).exists() {
            return Ok(true);
        }
        legacy_store()
            .exists(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = vault_path;
        legacy_store()
            .exists(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)
    }
}

/// Removes every stored form of the auto-unlock token. On Windows the
/// legacy credential manager entry is deleted before the file because a
/// surviving entry would be re-migrated into the file on the next start
/// and re-enable auto-unlock. The CNG key cannot unlock a missing blob,
/// so it is cleaned up best effort.
pub fn delete_auto_unlock_token(
    vault_path: &Path,
    vault_identity: Option<&str>,
    account: &str,
) -> Result<(), PortableKeystoreError> {
    #[cfg(target_os = "windows")]
    {
        legacy_store()
            .delete(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)?;
        if let Some(vault_identity) = vault_identity {
            let _ = delete_ksp_key(vault_identity);
        }
        durable_remove(&token_file_path(vault_path)).map_err(PortableKeystoreError::Io)?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (vault_path, vault_identity);
        legacy_store()
            .delete(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)
    }
}

/// Removes the CNG key left by a superseded vault identity. Best effort:
/// without the blob the key cannot decrypt anything, so a surviving key
/// cannot re-enable auto-unlock.
#[cfg(target_os = "windows")]
pub fn delete_stale_auto_unlock_key(vault_identity: &str) {
    let _ = delete_ksp_key(vault_identity);
}

// Off Windows the token never left the native secret store, so there is no
// CNG key to clean up.
#[cfg(not(target_os = "windows"))]
pub fn delete_stale_auto_unlock_key(_vault_identity: &str) {}

#[cfg(target_os = "windows")]
fn token_file_path(vault_path: &Path) -> std::path::PathBuf {
    vault_path.with_extension(AUTO_UNLOCK_TOKEN_FILE_SUFFIX)
}

// CNG key names are per account, so a short stable prefix keeps the vault's
// keys away from unrelated applications.
#[cfg(target_os = "windows")]
fn ksp_key_name(vault_identity: &str) -> String {
    format!("OxideTerm.AutoUnlock.{vault_identity}")
}

// Reports dropping a stale blob. The caller must not claim the removal when
// the blob still exists.
#[cfg(target_os = "windows")]
fn discard_stale_token(path: &Path) -> PortableKeystoreError {
    match durable_remove(path) {
        Ok(()) => PortableKeystoreError::InvalidAutoUnlockCredential,
        Err(error) => PortableKeystoreError::Io(error),
    }
}

// Opens the user's CNG key store and returns the vault's persisted key.
// The provider handle is released on every path before returning.
#[cfg(target_os = "windows")]
fn ksp_key(vault_identity: &str, create: bool) -> Result<NCRYPT_KEY_HANDLE, PortableKeystoreError> {
    use windows::Win32::Foundation::NTE_EXISTS;

    let mut provider = NCRYPT_PROV_HANDLE::default();
    if unsafe { NCryptOpenStorageProvider(&mut provider, MS_KEY_STORAGE_PROVIDER, 0) }.is_err() {
        return Err(PortableKeystoreError::CredentialStore);
    }
    // CNG key names reach the disk as file names, so the vault identity
    // must travel through an HSTRING, the only string type that implements
    // Param<PCWSTR> alongside the PCWSTR constants.
    let key_name = HSTRING::from(ksp_key_name(vault_identity));
    let outcome = (|| -> Result<NCRYPT_KEY_HANDLE, PortableKeystoreError> {
        let mut key = NCRYPT_KEY_HANDLE::default();
        if !create {
            return unsafe {
                NCryptOpenKey(
                    provider,
                    &mut key,
                    &key_name,
                    CERT_KEY_SPEC(0),
                    NCRYPT_FLAGS(0),
                )
            }
            .map_err(|_| PortableKeystoreError::CredentialStore)
            .map(|()| key);
        }
        let created = unsafe {
            NCryptCreatePersistedKey(
                provider,
                &mut key,
                NCRYPT_RSA_ALGORITHM,
                &key_name,
                CERT_KEY_SPEC(0),
                // dwFlags only accepts zero (or NCRYPT_MACHINE_KEY_FLAG); the
                // key-usage flags are a separate property set below, and
                // passing them here is rejected by the KSP.
                NCRYPT_FLAGS(0),
            )
        };
        match created {
            Ok(()) => {
                // All three are finalize-time properties. Key usage is
                // restricted to decryption: the windows crate exposes no
                // encrypt usage flag, and none is needed because wrapping
                // uses the public key, which is not usage-gated. The export
                // policy of zero denies every export form, so no process can
                // carry the private key out of the OS store.
                let result = unsafe {
                    NCryptSetProperty(
                        key.into(),
                        NCRYPT_LENGTH_PROPERTY,
                        &NCRYPT_RSA_KEY_LENGTH.to_le_bytes(),
                        NCRYPT_FLAGS(0),
                    )
                    .and(NCryptSetProperty(
                        key.into(),
                        NCRYPT_KEY_USAGE_PROPERTY,
                        &NCRYPT_ALLOW_DECRYPT_FLAG.to_le_bytes(),
                        NCRYPT_FLAGS(0),
                    ))
                    .and(NCryptSetProperty(
                        key.into(),
                        NCRYPT_EXPORT_POLICY_PROPERTY,
                        &0u32.to_le_bytes(),
                        NCRYPT_FLAGS(0),
                    ))
                    .and(NCryptFinalizeKey(key, NCRYPT_FLAGS(0)))
                }
                .map_err(|_| PortableKeystoreError::CredentialStore);
                // A key that failed setup is ours to release; a finalized
                // key is handed back to the caller, which releases it.
                if result.is_err() {
                    unsafe {
                        key.free();
                    }
                }
                result?;
                Ok(key)
            }
            // A key left by an interrupted store still wraps the token, so
            // reuse it instead of failing the save.
            Err(error) if error.code() == NTE_EXISTS => unsafe {
                NCryptOpenKey(
                    provider,
                    &mut key,
                    &key_name,
                    CERT_KEY_SPEC(0),
                    NCRYPT_FLAGS(0),
                )
            }
            .map_err(|_| PortableKeystoreError::CredentialStore)
            .map(|()| key),
            Err(_) => Err(PortableKeystoreError::CredentialStore),
        }
    })();
    unsafe {
        provider.free();
    }
    outcome
}

/// Wraps the token with the vault's CNG key. The caller owns the key and
/// releases it through `Free` after use.
#[cfg(target_os = "windows")]
fn protect_token(
    vault_identity: &str,
    token: &str,
) -> Result<Zeroizing<Vec<u8>>, PortableKeystoreError> {
    let mut key = ksp_key(vault_identity, true)?;
    let padding = BCRYPT_PKCS1_PADDING_INFO {
        pszAlgId: BCRYPT_SHA256_ALGORITHM,
    };
    let mut ciphertext = [0u8; NCRYPT_RSA_CIPHERTEXT_LEN];
    let mut written = 0u32;
    let result = unsafe {
        NCryptEncrypt(
            key,
            Some(token.as_bytes()),
            Some(&padding as *const BCRYPT_PKCS1_PADDING_INFO as *const core::ffi::c_void),
            Some(&mut ciphertext),
            &mut written,
            NCRYPT_PAD_PKCS1_FLAG,
        )
    }
    .map_err(|_| PortableKeystoreError::CredentialStore);
    unsafe {
        key.free();
    }
    result?;
    Ok(Zeroizing::new(ciphertext.to_vec()))
}

/// Unwraps a token with the vault's CNG key. Retried once because a
/// transient CNG outage must not read as a stale credential; any other
/// failure is reported as `None` so the caller can drop the blob and keep
/// the password fallback.
#[cfg(target_os = "windows")]
fn unwrap_token(vault_identity: &str, ciphertext: &[u8]) -> Option<Zeroizing<String>> {
    let attempt = || -> Option<Zeroizing<String>> {
        let mut key = ksp_key(vault_identity, false).ok()?;
        let padding = BCRYPT_PKCS1_PADDING_INFO {
            pszAlgId: BCRYPT_SHA256_ALGORITHM,
        };
        let mut plaintext = [0u8; NCRYPT_RSA_CIPHERTEXT_LEN];
        let mut read = 0u32;
        let outcome = unsafe {
            NCryptDecrypt(
                key,
                Some(ciphertext),
                Some(&padding as *const BCRYPT_PKCS1_PADDING_INFO as *const core::ffi::c_void),
                Some(&mut plaintext),
                &mut read,
                NCRYPT_PAD_PKCS1_FLAG,
            )
        }
        .map_err(|_| ());
        unsafe {
            key.free();
        }
        outcome.ok()?;
        let token = std::str::from_utf8(&plaintext[..read as usize])
            .ok()
            .map(|text| Zeroizing::new(text.to_owned()));
        // Wipe the stack buffer before any early exit path leaves scope;
        // the Zeroizing owner keeps the returned copy wiped at drop.
        plaintext.zeroize();
        token
    };
    attempt().or_else(|| attempt())
}

// Decrypts one legacy DPAPI blob. `None` means the blob cannot be read on
// this machine and must be treated as a stale credential.
#[cfg(target_os = "windows")]
fn legacy_dpapi_token(bytes: &[u8]) -> Option<Zeroizing<String>> {
    let mut input = bytes.to_vec();
    let mut entropy = AUTO_UNLOCK_DPAPI_ENTROPY.to_vec();
    let output = unprotect_blob(&mut input, &mut entropy)
        .or_else(|| unprotect_blob(&mut input, &mut entropy))?;
    let plaintext =
        unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let token = match std::str::from_utf8(plaintext) {
        Ok(text) => Zeroizing::new(text.to_owned()),
        Err(_) => {
            plaintext.zeroize();
            unsafe {
                let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
            }
            return None;
        }
    };
    // The plaintext buffer belongs to DPAPI, so it is wiped before the
    // handle is released back to the allocator.
    plaintext.zeroize();
    unsafe {
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
    }
    Some(token)
}

#[cfg(target_os = "windows")]
fn delete_ksp_key(vault_identity: &str) -> Result<(), PortableKeystoreError> {
    let mut key = ksp_key(vault_identity, false)?;
    let result = unsafe { NCryptDeleteKey(key, 0) };
    unsafe {
        key.free();
    }
    result.map_err(|_| PortableKeystoreError::CredentialStore)
}

#[cfg(target_os = "windows")]
fn unprotect_blob(blob: &mut [u8], entropy: &mut [u8]) -> Option<CRYPT_INTEGER_BLOB> {
    let input_blob = CRYPT_INTEGER_BLOB {
        cbData: blob.len() as u32,
        pbData: blob.as_mut_ptr(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_mut_ptr(),
    };
    let mut output_blob = CRYPT_INTEGER_BLOB::default();
    let unprotected = unsafe {
        CryptUnprotectData(
            &input_blob,
            None,
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output_blob,
        )
    };
    unprotected.is_ok().then_some(output_blob)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use crate::PORTABLE_KEYSTORE_FILENAME;
    use std::path::Path;

    // The base64 shape every real token takes: the encoded 32-byte
    // derived key.
    const TOKEN: &str = "YWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFh";

    #[test]
    fn auto_unlock_entropy_is_versioned_and_stable() {
        // The entropy is part of the stored blob format, so changing it
        // would invalidate every already-migrated portable vault.
        assert_eq!(
            AUTO_UNLOCK_DPAPI_ENTROPY,
            b"OxideTerm.PortableAutoUnlock.v1"
        );
    }

    #[test]
    fn token_file_replaces_the_vault_extension() {
        let vault = Path::new("C:\\OxideTerm").join(PORTABLE_KEYSTORE_FILENAME);
        let path = token_file_path(&vault);
        // The directory is preserved and only the extension is swapped.
        assert_eq!(
            path,
            std::path::Path::new("C:\\OxideTerm\\keystore.autounlock")
        );
    }

    fn temp_vault() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let vault = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        (temp, vault)
    }

    #[test]
    fn ksp_wrap_round_trip_preserves_the_token() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-round-trip";
        store_auto_unlock_token(&vault, identity, "acct", TOKEN).unwrap();
        let taken = take_auto_unlock_token(&vault, identity, "acct")
            .unwrap()
            .expect("stored token");
        assert_eq!(taken.as_str(), TOKEN);
        // The file now holds the wrapped form, not a legacy one.
        assert_eq!(
            classify_auto_unlock_blob(&std::fs::read(token_file_path(&vault)).unwrap()),
            AutoUnlockBlobKind::Ksp
        );
        delete_auto_unlock_token(&vault, Some(identity), "acct").unwrap();
        assert!(!token_file_path(&vault).exists());
    }

    #[test]
    fn re_store_reuses_the_leftover_key() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-leftover-key";
        store_auto_unlock_token(&vault, identity, "acct", TOKEN).unwrap();
        // Simulate an interrupted store: the key exists, the blob is gone.
        durable_remove(&token_file_path(&vault)).unwrap();
        store_auto_unlock_token(&vault, identity, "acct", TOKEN).unwrap();
        let taken = take_auto_unlock_token(&vault, identity, "acct")
            .unwrap()
            .expect("stored token");
        assert_eq!(taken.as_str(), TOKEN);
        delete_auto_unlock_token(&vault, Some(identity), "acct").unwrap();
    }

    #[test]
    fn legacy_dpapi_blob_is_migrated_to_the_ksp_form() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-dpapi-migration";
        let blob = dpapi_protect_for_test(TOKEN);
        std::fs::write(&token_file_path(&vault), &blob).unwrap();
        assert_eq!(
            classify_auto_unlock_blob(&blob),
            AutoUnlockBlobKind::LegacyDpapi
        );

        let taken = take_auto_unlock_token(&vault, identity, "acct")
            .unwrap()
            .expect("migrated token");
        assert_eq!(taken.as_str(), TOKEN);
        // The wrapped form replaced the legacy blob in place.
        assert_eq!(
            classify_auto_unlock_blob(&std::fs::read(token_file_path(&vault)).unwrap()),
            AutoUnlockBlobKind::Ksp
        );
        delete_auto_unlock_token(&vault, Some(identity), "acct").unwrap();
    }

    #[test]
    fn stale_ksp_blob_falls_back_to_the_password_prompt() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-stale-blob";
        store_auto_unlock_token(&vault, identity, "acct", TOKEN).unwrap();
        // Simulate the blob outliving its key, as after a lost profile or
        // a move to another machine.
        delete_stale_auto_unlock_key(identity);
        assert!(matches!(
            take_auto_unlock_token(&vault, identity, "acct"),
            Err(PortableKeystoreError::InvalidAutoUnlockCredential)
        ));
        assert!(!token_file_path(&vault).exists());
    }

    #[test]
    fn delete_leaves_no_unlockable_form() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-delete";
        store_auto_unlock_token(&vault, identity, "acct", TOKEN).unwrap();
        delete_auto_unlock_token(&vault, Some(identity), "acct").unwrap();
        // No surviving file, key, or credential-manager form can re-enable
        // automatic unlock after a disable.
        assert!(
            take_auto_unlock_token(&vault, identity, "acct")
                .unwrap()
                .is_none()
        );
    }

    // TEMPORARY DIAGNOSTIC (remove once the failing CNG call is
    // identified): probes the property chain step by step so the CI log
    // names the failing call and its HRESULT. The final panic makes the
    // captured report visible in the log, because passing-test output
    // would otherwise be swallowed.
    #[test]
    fn diagnose_ksp_property_chain_reports_hresults() {
        use windows::Win32::Foundation::NTE_EXISTS;
        use windows::Win32::Security::Cryptography::{
            BCRYPT_OAEP_PADDING_INFO, BCRYPT_SHA1_ALGORITHM, NCRYPT_PAD_OAEP_FLAG,
            NCRYPT_PAD_PKCS1_FLAG,
        };
        use windows::core::Free;

        fn describe(error: &windows::core::Error) -> String {
            format!("0x{:08X}", error.code().0 as u32)
        }

        fn status(result: &windows::core::Result<()>) -> String {
            match result {
                Ok(()) => "ok".to_string(),
                Err(error) => describe(error),
            }
        }

        let mut provider = NCRYPT_PROV_HANDLE::default();
        let opened =
            unsafe { NCryptOpenStorageProvider(&mut provider, MS_KEY_STORAGE_PROVIDER, 0) };
        if let Err(error) = opened {
            panic!(
                "probe: open storage provider failed -> {}",
                describe(&error)
            );
        }

        // Production is the exact current property chain; minimal omits
        // usage and export policy to isolate which one the KSP rejects.
        // Fresh names make a leftover key from an earlier run surface as
        // NTE_EXISTS instead of being silently reused.
        let probes: &[(&str, Option<u32>, Option<u32>)] = &[
            ("production", Some(NCRYPT_ALLOW_DECRYPT_FLAG), Some(0)),
            ("minimal", None, None),
        ];
        let mut report = String::new();
        for (label, usage, export) in probes {
            let name = HSTRING::from(format!("OxideTerm.AutoUnlock.v2-diag2-{label}"));
            let mut key = NCRYPT_KEY_HANDLE::default();
            let created = unsafe {
                NCryptCreatePersistedKey(
                    provider,
                    &mut key,
                    NCRYPT_RSA_ALGORITHM,
                    &name,
                    CERT_KEY_SPEC(0),
                    NCRYPT_FLAGS(0),
                )
            };
            match &created {
                Ok(()) => report.push_str(&format!("probe {label}: create ok\n")),
                Err(error) if error.code() == NTE_EXISTS => {
                    let opened = unsafe {
                        NCryptOpenKey(provider, &mut key, &name, CERT_KEY_SPEC(0), NCRYPT_FLAGS(0))
                    };
                    if let Err(error) = opened {
                        report.push_str(&format!(
                            "probe {label}: create NTE_EXISTS, open failed -> {}\n",
                            describe(&error)
                        ));
                        continue;
                    }
                    report.push_str(&format!(
                        "probe {label}: create NTE_EXISTS (leftover key), open ok\n"
                    ));
                }
                Err(error) => {
                    report.push_str(&format!(
                        "probe {label}: create failed -> {}\n",
                        describe(error)
                    ));
                    continue;
                }
            }
            let length = unsafe {
                NCryptSetProperty(
                    key.into(),
                    NCRYPT_LENGTH_PROPERTY,
                    &NCRYPT_RSA_KEY_LENGTH.to_le_bytes(),
                    NCRYPT_FLAGS(0),
                )
            };
            report.push_str(&format!("probe {label}: length -> {}\n", status(&length)));
            if let Some(usage) = usage {
                let set = unsafe {
                    NCryptSetProperty(
                        key.into(),
                        NCRYPT_KEY_USAGE_PROPERTY,
                        &usage.to_le_bytes(),
                        NCRYPT_FLAGS(0),
                    )
                };
                report.push_str(&format!("probe {label}: key-usage -> {}\n", status(&set)));
            }
            if let Some(export) = export {
                let set = unsafe {
                    NCryptSetProperty(
                        key.into(),
                        NCRYPT_EXPORT_POLICY_PROPERTY,
                        &export.to_le_bytes(),
                        NCRYPT_FLAGS(0),
                    )
                };
                report.push_str(&format!(
                    "probe {label}: export-policy -> {}\n",
                    status(&set)
                ));
            }
            let finalized = unsafe { NCryptFinalizeKey(key, NCRYPT_FLAGS(0)) };
            report.push_str(&format!(
                "probe {label}: finalize -> {}\n",
                status(&finalized)
            ));
            if finalized.is_ok() {
                // NCryptEncrypt/Decrypt read dwFlags as the padding scheme;
                // NCRYPT_FLAGS(0) made every padding struct fail with
                // NTE_BAD_PADDING. Probe both schemes with the correct flag
                // to confirm which ones the MS software KSP accepts.
                let mut round_trip =
                    |name: &str, padding: *const core::ffi::c_void, flags: NCRYPT_FLAGS| {
                        let mut cipher = [0u8; NCRYPT_RSA_CIPHERTEXT_LEN];
                        let mut plain = [0u8; NCRYPT_RSA_CIPHERTEXT_LEN];
                        let mut len = 0u32;
                        let encrypted = unsafe {
                            NCryptEncrypt(
                                key,
                                Some("probe-token".as_bytes()),
                                Some(padding),
                                Some(&mut cipher),
                                &mut len,
                                flags,
                            )
                        };
                        report.push_str(&format!(
                            "probe {label}: encrypt ({name}) -> {encrypted:?}\n"
                        ));
                        if encrypted.is_ok() {
                            let decrypted = unsafe {
                                NCryptDecrypt(
                                    key,
                                    Some(&cipher),
                                    Some(padding),
                                    Some(&mut plain),
                                    &mut len,
                                    flags,
                                )
                            };
                            report.push_str(&format!(
                                "probe {label}: decrypt ({name}) -> {decrypted:?}\n"
                            ));
                        }
                    };
                let oep256 = BCRYPT_OAEP_PADDING_INFO {
                    pszAlgId: BCRYPT_SHA256_ALGORITHM,
                    pbLabel: core::ptr::null_mut(),
                    cbLabel: 0,
                };
                round_trip(
                    "oep-sha256",
                    &oep256 as *const _ as *const core::ffi::c_void,
                    NCRYPT_PAD_OAEP_FLAG,
                );
                let oep1 = BCRYPT_OAEP_PADDING_INFO {
                    pszAlgId: BCRYPT_SHA1_ALGORITHM,
                    pbLabel: core::ptr::null_mut(),
                    cbLabel: 0,
                };
                round_trip(
                    "oep-sha1",
                    &oep1 as *const _ as *const core::ffi::c_void,
                    NCRYPT_PAD_OAEP_FLAG,
                );
                let pk256 = BCRYPT_PKCS1_PADDING_INFO {
                    pszAlgId: BCRYPT_SHA256_ALGORITHM,
                };
                round_trip(
                    "pkcs1-sha256",
                    &pk256 as *const _ as *const core::ffi::c_void,
                    NCRYPT_PAD_PKCS1_FLAG,
                );
                let pk1 = BCRYPT_PKCS1_PADDING_INFO {
                    pszAlgId: BCRYPT_SHA1_ALGORITHM,
                };
                round_trip(
                    "pkcs1-sha1",
                    &pk1 as *const _ as *const core::ffi::c_void,
                    NCRYPT_PAD_PKCS1_FLAG,
                );
            }
            unsafe {
                let _ = NCryptDeleteKey(key, 0);
                key.free();
            }
        }
        unsafe {
            provider.free();
        }
        panic!("probe finished, per-step report follows:\n{report}");
    }

    // Produces the exact legacy blob shape existing installs hold on disk,
    // so the migration test exercises real data, not a stand-in.
    fn dpapi_protect_for_test(token: &str) -> Vec<u8> {
        use windows::Win32::Security::Cryptography::CryptProtectData;
        use windows::core::PCWSTR;

        let mut input = token.as_bytes().to_vec();
        let mut entropy = AUTO_UNLOCK_DPAPI_ENTROPY.to_vec();
        let input_blob = CRYPT_INTEGER_BLOB {
            cbData: input.len() as u32,
            pbData: input.as_mut_ptr(),
        };
        let entropy_blob = CRYPT_INTEGER_BLOB {
            cbData: entropy.len() as u32,
            pbData: entropy.as_mut_ptr(),
        };
        let mut output_blob = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptProtectData(
                &input_blob,
                PCWSTR::null(),
                Some(&entropy_blob),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output_blob,
            )
            .unwrap();
            let blob = unsafe {
                std::slice::from_raw_parts(output_blob.pbData, output_blob.cbData as usize)
            }
            .to_vec();
            unsafe {
                let _ = LocalFree(Some(HLOCAL(output_blob.pbData.cast())));
            }
            blob
        }
    }
}

// The classifier is platform-independent, so it runs on every CI host,
// not only where the CNG store exists.
#[cfg(test)]
mod blob_tests {
    use super::{AutoUnlockBlobKind, DPAPI_BLOB_MAGIC, classify_auto_unlock_blob};

    #[test]
    fn blob_classifier_dispatches_on_magic_and_length() {
        // The DPAPI form is recognized by its magic even at the RSA
        // length, where the two forms would otherwise be indistinguishable.
        let mut dpapi_at_rsa_length = DPAPI_BLOB_MAGIC.to_vec();
        dpapi_at_rsa_length.resize(256, 0);
        assert_eq!(
            classify_auto_unlock_blob(&dpapi_at_rsa_length),
            AutoUnlockBlobKind::LegacyDpapi
        );

        // An RSA-length blob without the magic is the wrapped form.
        let mut wrapped = vec![0u8; 256];
        wrapped[0] = 1;
        assert_eq!(classify_auto_unlock_blob(&wrapped), AutoUnlockBlobKind::Ksp);

        // Anything else is corrupt and must not be guessed.
        assert_eq!(
            classify_auto_unlock_blob(&[1, 2, 3]),
            AutoUnlockBlobKind::Invalid
        );
    }
}
