// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

//! OS storage for the portable auto-unlock key.
//!
//! Two storage modes protect the derived token: `machine` binds it to one
//! device, `folder` keeps it usable wherever the portable folder moves.
//!
//! The machine form wraps the token with a non-exportable RSA key persisted
//! in the user's CNG key store (Windows) or the native secret store
//! elsewhere; folder mode wraps it with a key file that lives beside the
//! vault. Both wrapped forms are written next to the vault as a JSON
//! envelope. The status path reads that file only: no credential-manager or
//! DPAPI calls, the pattern behavioral antivirus engines flag as credential
//! theft. Legacy DPAPI blobs and credential-manager entries are migrated
//! once on first read; unreleased raw wrapped blobs are treated as stale.

use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, aead::Aead};
use rand::RngCore;
use zeroize::Zeroizing;

use oxideterm_atomic_file::{durable_remove, durable_write};
use oxideterm_secret_store::NativeSecretStore;

#[cfg(target_os = "windows")]
use zeroize::Zeroize;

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

use super::keystore::{PortableAutoUnlockMode, PortableKeystoreError};

const PORTABLE_AUTO_UNLOCK_SERVICE: &str = "com.oxideterm.portable-auto-unlock";

// The auto-unlock file forms next to the vault.
const AUTO_UNLOCK_TOKEN_FILE_SUFFIX: &str = "autounlock";
const AUTO_UNLOCK_KEY_FILE_SUFFIX: &str = "unlockkey";
// Non-sensitive preference beside the vault so re-enabling after a disable
// restores the user's last mode instead of falling back to machine.
const AUTO_UNLOCK_MODE_FILE_SUFFIX: &str = "autounlockmode";

// Folder-mode wrapping key and AEAD nonce lengths.
const FILE_MODE_KEY_LEN: usize = 32;
const FILE_MODE_NONCE_LEN: usize = 12;

// Envelope markers for the JSON form written next to the vault.
const AUTO_UNLOCK_ENVELOPE_FORMAT: &str = "oxideterm.portable.autounlock";
const AUTO_UNLOCK_ENVELOPE_VERSION: u32 = 1;

// CryptProtectData blobs start with this version word and GUID, so a legacy
// blob stays recognizable even when it happens to match any envelope length.
const DPAPI_BLOB_MAGIC: &[u8] = &[
    0x01, 0x00, 0x00, 0x00, 0xd0, 0x8c, 0x9d, 0xdf, 0x01, 0x15, 0xd1, 0x11,
];

// Fixed application entropy for legacy DPAPI blobs. It is not a secret; it
// only prevents unrelated DPAPI consumers from decrypting a blob without
// this exact byte string.
#[cfg(target_os = "windows")]
const AUTO_UNLOCK_DPAPI_ENTROPY: &[u8] = b"OxideTerm.PortableAutoUnlock.v1";

#[cfg(target_os = "windows")]
const NCRYPT_RSA_KEY_LENGTH: u32 = 2048;

// The RSA-2048 ciphertext length of the machine envelope.
#[cfg(target_os = "windows")]
const NCRYPT_RSA_CIPHERTEXT_LEN: usize = 256;

fn legacy_store() -> NativeSecretStore {
    // The legacy entry lives in the OS credential manager; bypass the app
    // vault so reads and deletes target the system store even while the
    // vault is open.
    NativeSecretStore::os_only(PORTABLE_AUTO_UNLOCK_SERVICE)
}

/// The JSON envelope written next to the vault holds one wrapped token. The
/// version stays at one because the form shipped with no released build yet.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct AutoUnlockEnvelope {
    format: String,
    version: u32,
    mode: PortableAutoUnlockMode,
    nonce: String,
    ciphertext: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoUnlockBlobKind {
    LegacyDpapi,
    Envelope,
    Invalid,
}

// Classification is pure byte logic so it stays testable on every host.
fn classify_auto_unlock_blob(bytes: &[u8]) -> AutoUnlockBlobKind {
    if bytes.starts_with(DPAPI_BLOB_MAGIC) {
        AutoUnlockBlobKind::LegacyDpapi
    } else if parse_auto_unlock_envelope(bytes).is_ok() {
        AutoUnlockBlobKind::Envelope
    } else {
        AutoUnlockBlobKind::Invalid
    }
}

fn parse_auto_unlock_envelope(bytes: &[u8]) -> Result<AutoUnlockEnvelope, PortableKeystoreError> {
    let envelope: AutoUnlockEnvelope = serde_json::from_slice(bytes)
        .map_err(|_| PortableKeystoreError::InvalidAutoUnlockCredential)?;
    if envelope.format != AUTO_UNLOCK_ENVELOPE_FORMAT
        || envelope.version != AUTO_UNLOCK_ENVELOPE_VERSION
    {
        return Err(PortableKeystoreError::InvalidAutoUnlockCredential);
    }
    Ok(envelope)
}

fn auto_unlock_envelope_bytes(
    mode: PortableAutoUnlockMode,
    nonce: &str,
    ciphertext: &str,
) -> Result<Vec<u8>, PortableKeystoreError> {
    let envelope = AutoUnlockEnvelope {
        format: AUTO_UNLOCK_ENVELOPE_FORMAT.to_string(),
        version: AUTO_UNLOCK_ENVELOPE_VERSION,
        mode,
        nonce: nonce.to_string(),
        ciphertext: ciphertext.to_string(),
    };
    serde_json::to_vec(&envelope).map_err(PortableKeystoreError::Json)
}

fn token_file_path(vault_path: &Path) -> PathBuf {
    vault_path.with_extension(AUTO_UNLOCK_TOKEN_FILE_SUFFIX)
}

// The folder-mode wrapping key lives beside the vault so it travels with
// the portable folder; its name is derived from the vault file name.
fn key_file_path(vault_path: &Path) -> PathBuf {
    vault_path.with_extension(AUTO_UNLOCK_KEY_FILE_SUFFIX)
}

fn mode_file_path(vault_path: &Path) -> PathBuf {
    vault_path.with_extension(AUTO_UNLOCK_MODE_FILE_SUFFIX)
}

// Remembers the last mode the user enabled. The envelope normally carries the
// mode, but a disable removes it, so this preference keeps the choice.
fn remember_auto_unlock_mode(vault_path: &Path, mode: PortableAutoUnlockMode) {
    let Ok(bytes) = serde_json::to_vec(&mode) else {
        return;
    };
    let _ = durable_write(&mode_file_path(vault_path), &bytes);
}

/// Returns the mode the user last enabled, even after a disable removed the
/// envelope. While the envelope exists, its own mode stays authoritative.
pub fn remembered_auto_unlock_mode(vault_path: &Path) -> Option<PortableAutoUnlockMode> {
    let bytes = std::fs::read(mode_file_path(vault_path)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Drops the remembered mode when the vault itself is reset.
pub fn forget_auto_unlock_mode(vault_path: &Path) {
    let _ = durable_remove(&mode_file_path(vault_path));
}

// Reports dropping a stale blob. The caller must not claim the removal when
// the blob still exists.
fn discard_stale_token(path: &Path) -> PortableKeystoreError {
    // The folder-mode key file is inert once the envelope is gone, so its
    // cleanup must not block the credential removal.
    let _ = durable_remove(&key_file_path(path));
    match durable_remove(path) {
        Ok(()) => PortableKeystoreError::InvalidAutoUnlockCredential,
        Err(error) => PortableKeystoreError::Io(error),
    }
}

/// Persists the auto-unlock token in the requested mode. Machine mode wraps
/// it on-device (CNG key on Windows, native store elsewhere); folder mode
/// wraps it with the portable folder's key file. The envelope write
/// succeeds before the superseded mode's artifacts are cleaned up.
pub fn store_auto_unlock_token(
    vault_path: &Path,
    vault_identity: &str,
    mode: PortableAutoUnlockMode,
    account: &str,
    token: &str,
) -> Result<(), PortableKeystoreError> {
    match mode {
        PortableAutoUnlockMode::Folder => {
            let key_file = key_file_path(vault_path);
            if !key_file.exists() {
                create_key_file(&key_file)?;
            }
            let (nonce, ciphertext) = wrap_token_file_mode(&key_file, token)?;
            let envelope =
                auto_unlock_envelope_bytes(PortableAutoUnlockMode::Folder, &nonce, &ciphertext)?;
            durable_write(&token_file_path(vault_path), &envelope)
                .map_err(PortableKeystoreError::Io)?;
            remember_auto_unlock_mode(vault_path, mode);
            post_store_cleanup(mode, vault_path, vault_identity, account);
            Ok(())
        }
        PortableAutoUnlockMode::Machine => {
            #[cfg(target_os = "windows")]
            {
                let wrapped = protect_token(vault_identity, token)?;
                let envelope = auto_unlock_envelope_bytes(
                    PortableAutoUnlockMode::Machine,
                    "",
                    &STANDARD.encode(wrapped.as_slice()),
                )?;
                durable_write(&token_file_path(vault_path), &envelope)
                    .map_err(PortableKeystoreError::Io)?;
                remember_auto_unlock_mode(vault_path, mode);
                post_store_cleanup(mode, vault_path, vault_identity, account);
                Ok(())
            }
            #[cfg(not(target_os = "windows"))]
            {
                legacy_store()
                    .store(account, token)
                    .map_err(|_| PortableKeystoreError::CredentialStore)?;
                remember_auto_unlock_mode(vault_path, mode);
                post_store_cleanup(mode, vault_path, vault_identity, account);
                Ok(())
            }
        }
    }
}

// Cleans up the artifacts of the mode that just lost, after the new
// envelope or store entry is durable. A leftover form cannot unlock the
// vault without the matching envelope, so every cleanup is best effort.
fn post_store_cleanup(
    mode: PortableAutoUnlockMode,
    vault_path: &Path,
    vault_identity: &str,
    account: &str,
) {
    match mode {
        PortableAutoUnlockMode::Folder => {
            // The CNG key and the native entry are superseded by the folder
            // envelope; the user-initiated cleanup keeps both stores quiet.
            #[cfg(target_os = "windows")]
            let _ = delete_ksp_key(vault_identity);
            let _ = legacy_store().delete(account);
            let _ = vault_path;
            #[cfg(not(target_os = "windows"))]
            let _ = vault_identity;
        }
        PortableAutoUnlockMode::Machine => {
            let _ = durable_remove(&key_file_path(vault_path));
            // On non-Windows the machine token lives in the native store,
            // so a folder envelope left from a previous session would still
            // be read first; drop it and its inert key file.
            #[cfg(not(target_os = "windows"))]
            let _ = durable_remove(&token_file_path(vault_path));
            let _ = (vault_identity, account);
        }
    }
}

/// Loads the auto-unlock token, returning `None` when automatic unlock is
/// not configured. The envelope declares which form wraps the token;
/// legacy forms are migrated once into the current machine envelope. A
/// stale credential is dropped so it cannot block the password
/// fallback or be retried on every subsequent launch.
pub fn take_auto_unlock_token(
    vault_path: &Path,
    vault_identity: &str,
    account: &str,
) -> Result<Option<Zeroizing<String>>, PortableKeystoreError> {
    let path = token_file_path(vault_path);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let token = match classify_auto_unlock_blob(&bytes) {
                AutoUnlockBlobKind::Envelope => {
                    let envelope = parse_auto_unlock_envelope(&bytes)?;
                    match envelope.mode {
                        PortableAutoUnlockMode::Folder => {
                            match unwrap_token_file_mode(&key_file_path(vault_path), &envelope) {
                                Some(token) => token,
                                None => return Err(discard_stale_token(&path)),
                            }
                        }
                        PortableAutoUnlockMode::Machine => {
                            #[cfg(target_os = "windows")]
                            {
                                match unwrap_token(vault_identity, &envelope.ciphertext) {
                                    Ok(Some(token)) => token,
                                    Ok(None) => return Err(discard_stale_token(&path)),
                                    // The store was unreachable rather than
                                    // the credential stale: keep the blob
                                    // for the next launch.
                                    Err(error) => return Err(error),
                                }
                            }
                            #[cfg(not(target_os = "windows"))]
                            {
                                // A machine envelope only ever ships in
                                // folder form on non-Windows hosts; the
                                // machine token lives in the native store.
                                let _ = vault_identity;
                                return Err(discard_stale_token(&path));
                            }
                        }
                    }
                }
                AutoUnlockBlobKind::LegacyDpapi => {
                    #[cfg(target_os = "windows")]
                    {
                        let token = match legacy_dpapi_token(&bytes) {
                            Some(token) => token,
                            None => return Err(discard_stale_token(&path)),
                        };
                        // Migrate the legacy blob into the machine form in
                        // place; a write failure keeps the blob as the
                        // fallback.
                        let wrapped = protect_token(vault_identity, &token)?;
                        let envelope = auto_unlock_envelope_bytes(
                            PortableAutoUnlockMode::Machine,
                            "",
                            &STANDARD.encode(wrapped.as_slice()),
                        )?;
                        durable_write(&path, &envelope).map_err(PortableKeystoreError::Io)?;
                        // Mirror the credential-manager migration below:
                        // neither legacy form may outlive the envelope.
                        let _ = legacy_store().delete(account);
                        let _ = durable_remove(&key_file_path(vault_path));
                        token
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        // DPAPI cannot run off Windows; a copied blob is
                        // stale wherever it lands.
                        return Err(discard_stale_token(&path));
                    }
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
    #[cfg(target_os = "windows")]
    {
        // The token file is absent, so the legacy credential-manager entry
        // is read once and migrated into the machine envelope. This
        // upgrade path is the only credential-manager reader outside of
        // user-initiated actions.
        let Some(token) = legacy_store()
            .get(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)?
        else {
            return Ok(None);
        };
        let wrapped = protect_token(vault_identity, &token)?;
        let envelope = auto_unlock_envelope_bytes(
            PortableAutoUnlockMode::Machine,
            "",
            &STANDARD.encode(wrapped.as_slice()),
        )?;
        durable_write(&path, &envelope).map_err(PortableKeystoreError::Io)?;
        // Best effort: a leftover entry cannot unlock the vault on its own.
        let _ = legacy_store().delete(account);
        Ok(Some(token))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = vault_identity;
        legacy_store()
            .get(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)
    }
}

/// Reports whether an auto-unlock token exists without loading it. On
/// Windows the token file is the single source of truth; the legacy
/// credential-manager probe stays out of the status path so the common
/// flow makes no credential-manager calls.
pub fn auto_unlock_token_exists(
    vault_path: &Path,
    account: &str,
) -> Result<bool, PortableKeystoreError> {
    #[cfg(target_os = "windows")]
    {
        let _ = account;
        Ok(token_file_path(vault_path).exists())
    }
    #[cfg(not(target_os = "windows"))]
    {
        if token_file_path(vault_path).exists() {
            return Ok(true);
        }
        legacy_store()
            .exists(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)
    }
}

/// The mode that wraps the stored token, for display. Windows reads the
/// token file only: the status path never probes the credential manager.
/// Non-Windows hosts fall back to the native store when no envelope file
/// exists.
pub fn auto_unlock_token_mode(
    vault_path: &Path,
    account: &str,
) -> Result<Option<PortableAutoUnlockMode>, PortableKeystoreError> {
    match std::fs::read(&token_file_path(vault_path)) {
        Ok(bytes) => {
            return Ok(match classify_auto_unlock_blob(&bytes) {
                AutoUnlockBlobKind::Envelope => Some(parse_auto_unlock_envelope(&bytes)?.mode),
                AutoUnlockBlobKind::LegacyDpapi => Some(PortableAutoUnlockMode::Machine),
                AutoUnlockBlobKind::Invalid => None,
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(PortableKeystoreError::Io(error)),
    }
    #[cfg(target_os = "windows")]
    {
        let _ = account;
        Ok(None)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let exists = legacy_store()
            .exists(account)
            .map_err(|_| PortableKeystoreError::CredentialStore)?;
        Ok(exists.then_some(PortableAutoUnlockMode::Machine))
    }
}

/// Removes every stored form of the auto-unlock token. On Windows the
/// legacy credential-manager entry and the CNG key are cleaned up best
/// effort; the file removal is the hard step because a surviving blob
/// would re-enable auto-unlock on the next start. If the credential-manager
/// cleanup itself fails, the startup migration can restore that entry into
/// the token file on a later start, re-enabling auto-unlock.
pub fn delete_auto_unlock_token(
    vault_path: &Path,
    vault_identity: Option<&str>,
    account: &str,
) -> Result<(), PortableKeystoreError> {
    #[cfg(target_os = "windows")]
    {
        // Best effort: an offline credential store must not block a disable
        // whose authoritative form is the file.
        let _ = legacy_store().delete(account);
        if let Some(vault_identity) = vault_identity {
            let _ = delete_ksp_key(vault_identity);
        }
        // The folder-mode key file is inert without the envelope.
        let _ = durable_remove(&key_file_path(vault_path));
        durable_remove(&token_file_path(vault_path)).map_err(PortableKeystoreError::Io)?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = vault_identity;
        // Best effort, mirroring the Windows branch: in folder mode the
        // token file is the authoritative form, so an unavailable native
        // store must not block disabling auto-unlock.
        let _ = legacy_store().delete(account);
        let _ = durable_remove(&key_file_path(vault_path));
        durable_remove(&token_file_path(vault_path)).map_err(PortableKeystoreError::Io)?;
        Ok(())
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

// ---------------- folder-mode wrapping, all platforms ----------------

// Creates the random per-folder key. The key persists on disk by design
// (that is the folder mode's trade-off), so the owner is a zeroizing
// container and the on-disk bytes are wiped from memory at drop.
fn create_key_file(key_file: &Path) -> Result<(), PortableKeystoreError> {
    let mut key = Zeroizing::new([0u8; FILE_MODE_KEY_LEN]);
    rand::rngs::OsRng.fill_bytes(&mut *key);
    durable_write(key_file, key.as_slice()).map_err(PortableKeystoreError::Io)?;
    Ok(())
}

// Loads the folder wrapping key, regenerating a damaged one. A key file
// of the wrong length can never wrap again, and folder-mode keys are
// disposable (an envelope wrapped with the damaged key is already
// unreadable), so regeneration beats failing the save.
fn folder_wrapping_key(key_file: &Path) -> Result<Zeroizing<Vec<u8>>, PortableKeystoreError> {
    // The read key file is a temporary secret owner and is wiped at drop.
    let key_bytes = Zeroizing::new(std::fs::read(key_file).map_err(PortableKeystoreError::Io)?);
    if key_bytes.len() == FILE_MODE_KEY_LEN {
        return Ok(key_bytes);
    }
    create_key_file(key_file)?;
    let key_bytes = Zeroizing::new(std::fs::read(key_file).map_err(PortableKeystoreError::Io)?);
    if key_bytes.len() != FILE_MODE_KEY_LEN {
        return Err(PortableKeystoreError::InvalidAutoUnlockCredential);
    }
    Ok(key_bytes)
}

fn wrap_token_file_mode(
    key_file: &Path,
    token: &str,
) -> Result<(String, String), PortableKeystoreError> {
    let key_bytes = folder_wrapping_key(key_file)?;
    let cipher = ChaCha20Poly1305::new_from_slice(key_bytes.as_slice())
        .map_err(|_| PortableKeystoreError::Crypto)?;
    let mut nonce = [0u8; FILE_MODE_NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), token.as_bytes())
        .map_err(|_| PortableKeystoreError::Crypto)?;
    Ok((STANDARD.encode(nonce), STANDARD.encode(ciphertext)))
}

fn unwrap_token_file_mode(
    key_file: &Path,
    envelope: &AutoUnlockEnvelope,
) -> Option<Zeroizing<String>> {
    // The read key file is a temporary secret owner and is wiped at drop.
    let key_bytes = Zeroizing::new(std::fs::read(key_file).ok()?);
    if key_bytes.len() != FILE_MODE_KEY_LEN {
        return None;
    }
    let nonce = STANDARD.decode(&envelope.nonce).ok()?;
    if nonce.len() != FILE_MODE_NONCE_LEN {
        return None;
    }
    let ciphertext = STANDARD.decode(&envelope.ciphertext).ok()?;
    let cipher = ChaCha20Poly1305::new_from_slice(key_bytes.as_slice()).ok()?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref())
            .ok()?,
    );
    std::str::from_utf8(plaintext.as_slice())
        .ok()
        .map(|text| Zeroizing::new(text.to_owned()))
}

// ---------------- Windows CNG machine-mode wrapping ----------------

// How opening the persisted key failed. The distinction matters only to
// the unwrap path: a genuinely missing key means the stored credential is
// stale, while an unreachable store is transient and must keep it.
#[cfg(target_os = "windows")]
enum KspKeyOpenError {
    Missing,
    Unavailable,
}

// Opens the user's CNG key store and returns the vault's persisted key.
// The provider handle is released on every path before returning.
#[cfg(target_os = "windows")]
fn ksp_key(vault_identity: &str, create: bool) -> Result<NCRYPT_KEY_HANDLE, KspKeyOpenError> {
    use windows::Win32::Foundation::{NTE_BAD_KEY, NTE_BAD_KEYSET, NTE_EXISTS};

    let mut provider = NCRYPT_PROV_HANDLE::default();
    if unsafe { NCryptOpenStorageProvider(&mut provider, MS_KEY_STORAGE_PROVIDER, 0) }.is_err() {
        return Err(KspKeyOpenError::Unavailable);
    }
    // The key name is a KSP property, not a file name, but it must be a
    // valid wide string; HSTRING is the string type that implements
    // Param<PCWSTR> alongside the PCWSTR constants.
    let key_name = HSTRING::from(ksp_key_name(vault_identity));
    let outcome = (|| -> Result<NCRYPT_KEY_HANDLE, KspKeyOpenError> {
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
            .map_err(|error| {
                if error.code() == NTE_BAD_KEYSET || error.code() == NTE_BAD_KEY {
                    KspKeyOpenError::Missing
                } else {
                    KspKeyOpenError::Unavailable
                }
            })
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
                .map_err(|_| KspKeyOpenError::Unavailable);
                // A key that failed setup is ours to release; a finalized
                // key is handed back to the caller, which releases it.
                if result.is_err() {
                    // Delete the unfinalized key so a later open cannot
                    // resurrect a half-configured key under this identity.
                    // NCryptDeleteKey releases the handle on success; only a
                    // failed delete still needs NCryptFreeObject.
                    unsafe {
                        if NCryptDeleteKey(key, 0).is_err() {
                            key.free();
                        }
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
            .map_err(|_| KspKeyOpenError::Unavailable)
            .map(|()| key),
            Err(_) => Err(KspKeyOpenError::Unavailable),
        }
    })();
    unsafe {
        provider.free();
    }
    outcome
}

// CNG key names are per account, so a short stable prefix keeps the vault's
// keys away from unrelated applications.
#[cfg(target_os = "windows")]
fn ksp_key_name(vault_identity: &str) -> String {
    format!("OxideTerm.AutoUnlock.{vault_identity}")
}

/// Wraps the token with the vault's CNG key. The caller owns the key and
/// releases it through `Free` after use.
#[cfg(target_os = "windows")]
fn protect_token(
    vault_identity: &str,
    token: &str,
) -> Result<Zeroizing<Vec<u8>>, PortableKeystoreError> {
    let mut key =
        ksp_key(vault_identity, true).map_err(|_| PortableKeystoreError::CredentialStore)?;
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

/// Unwraps a token with the vault's CNG key. A missing key, a malformed
/// ciphertext, or a decryption failure under a present key means the
/// stored credential is stale (`Ok(None)`), so the caller can drop the
/// blob and keep the password fallback. An unreachable store is transient:
/// it surfaces as `CredentialStore` (retried once first) so the caller
/// keeps the blob for the next launch instead of deleting it.
#[cfg(target_os = "windows")]
fn unwrap_token(
    vault_identity: &str,
    ciphertext_b64: &str,
) -> Result<Option<Zeroizing<String>>, PortableKeystoreError> {
    let Some(ciphertext) = STANDARD.decode(ciphertext_b64).ok() else {
        return Ok(None);
    };
    if ciphertext.len() != NCRYPT_RSA_CIPHERTEXT_LEN {
        return Ok(None);
    }
    let attempt = || -> Result<Option<Zeroizing<String>>, PortableKeystoreError> {
        let mut key = match ksp_key(vault_identity, false) {
            Ok(key) => key,
            Err(KspKeyOpenError::Missing) => return Ok(None),
            Err(KspKeyOpenError::Unavailable) => {
                return Err(PortableKeystoreError::CredentialStore);
            }
        };
        let padding = BCRYPT_PKCS1_PADDING_INFO {
            pszAlgId: BCRYPT_SHA256_ALGORITHM,
        };
        let mut plaintext = [0u8; NCRYPT_RSA_CIPHERTEXT_LEN];
        let mut read = 0u32;
        let outcome = unsafe {
            NCryptDecrypt(
                key,
                Some(ciphertext.as_slice()),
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
        // Wipe the stack buffer before any early exit path leaves scope;
        // the Zeroizing owner keeps the returned copy wiped at drop. With
        // `read` at zero the utf8 slice is empty, so decrypt failure can
        // zeroize too instead of skipping the wipe.
        let token = outcome.ok().and_then(|()| {
            std::str::from_utf8(&plaintext[..read as usize])
                .ok()
                .map(|text| Zeroizing::new(text.to_owned()))
        });
        plaintext.zeroize();
        Ok(token)
    };
    attempt().or_else(|_| attempt())
}

// Decrypts one legacy DPAPI blob. `None` means the blob cannot be read on
// this machine and must be treated as a stale credential.
#[cfg(target_os = "windows")]
fn legacy_dpapi_token(bytes: &[u8]) -> Option<Zeroizing<String>> {
    let mut input = bytes.to_vec();
    let mut entropy = AUTO_UNLOCK_DPAPI_ENTROPY.to_vec();
    let output = unprotect_blob(&mut input, &mut entropy)?;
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
    let mut key =
        ksp_key(vault_identity, false).map_err(|_| PortableKeystoreError::CredentialStore)?;
    // NCryptDeleteKey releases the handle on success; NCryptFreeObject is
    // only needed when the delete itself failed.
    match unsafe { NCryptDeleteKey(key, 0) } {
        Ok(()) => Ok(()),
        Err(_) => {
            unsafe {
                key.free();
            }
            Err(PortableKeystoreError::CredentialStore)
        }
    }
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

// ---------------- tests ----------------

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
        // The directory is preserved and only the extension is swapped.
        assert_eq!(
            token_file_path(&vault),
            std::path::Path::new("C:\\OxideTerm\\keystore.autounlock")
        );
        // The folder-mode key file sits beside the vault under its own
        // suffix, so it travels with the portable folder.
        assert_eq!(
            key_file_path(&vault),
            std::path::Path::new("C:\\OxideTerm\\keystore.unlockkey")
        );
    }

    fn temp_vault() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let vault = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        (temp, vault)
    }

    #[test]
    fn machine_wrap_round_trip_preserves_the_token() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-round-trip";
        store_auto_unlock_token(
            &vault,
            identity,
            PortableAutoUnlockMode::Machine,
            "acct",
            TOKEN,
        )
        .unwrap();
        let taken = take_auto_unlock_token(&vault, identity, "acct")
            .unwrap()
            .expect("stored token");
        assert_eq!(taken.as_str(), TOKEN);
        // The file now holds the machine envelope, not a legacy form.
        assert_eq!(
            classify_auto_unlock_blob(&std::fs::read(token_file_path(&vault)).unwrap()),
            AutoUnlockBlobKind::Envelope
        );
        assert_eq!(
            parse_auto_unlock_envelope(&std::fs::read(token_file_path(&vault)).unwrap())
                .unwrap()
                .mode,
            PortableAutoUnlockMode::Machine
        );
        delete_auto_unlock_token(&vault, Some(identity), "acct").unwrap();
        assert!(!token_file_path(&vault).exists());
    }

    #[test]
    fn re_store_reuses_the_leftover_key() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-leftover-key";
        store_auto_unlock_token(
            &vault,
            identity,
            PortableAutoUnlockMode::Machine,
            "acct",
            TOKEN,
        )
        .unwrap();
        // Simulate an interrupted store: the key exists, the blob is gone.
        durable_remove(&token_file_path(&vault)).unwrap();
        store_auto_unlock_token(
            &vault,
            identity,
            PortableAutoUnlockMode::Machine,
            "acct",
            TOKEN,
        )
        .unwrap();
        let taken = take_auto_unlock_token(&vault, identity, "acct")
            .unwrap()
            .expect("stored token");
        assert_eq!(taken.as_str(), TOKEN);
        delete_auto_unlock_token(&vault, Some(identity), "acct").unwrap();
    }

    #[test]
    fn legacy_dpapi_blob_is_migrated_to_the_machine_envelope() {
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
        // The machine envelope replaced the legacy blob in place.
        assert_eq!(
            classify_auto_unlock_blob(&std::fs::read(token_file_path(&vault)).unwrap()),
            AutoUnlockBlobKind::Envelope
        );
        delete_auto_unlock_token(&vault, Some(identity), "acct").unwrap();
    }

    #[test]
    fn stale_machine_blob_falls_back_to_the_password_prompt() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-stale-blob";
        store_auto_unlock_token(
            &vault,
            identity,
            PortableAutoUnlockMode::Machine,
            "acct",
            TOKEN,
        )
        .unwrap();
        // Simulate the envelope outliving its key, as after a lost profile
        // or a move to another machine.
        delete_stale_auto_unlock_key(identity);
        assert!(matches!(
            take_auto_unlock_token(&vault, identity, "acct"),
            Err(PortableKeystoreError::InvalidAutoUnlockCredential)
        ));
        assert!(!token_file_path(&vault).exists());
    }

    #[test]
    fn machine_store_cleans_up_the_folder_key_file() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-mode-switch";
        store_auto_unlock_token(
            &vault,
            identity,
            PortableAutoUnlockMode::Folder,
            "acct",
            TOKEN,
        )
        .unwrap();
        assert!(key_file_path(&vault).exists());
        store_auto_unlock_token(
            &vault,
            identity,
            PortableAutoUnlockMode::Machine,
            "acct",
            TOKEN,
        )
        .unwrap();
        // The CNG key now owns the token, so the superseded folder key is
        // dropped instead of outliving its envelope.
        assert!(!key_file_path(&vault).exists());
        let taken = take_auto_unlock_token(&vault, identity, "acct")
            .unwrap()
            .expect("stored token");
        assert_eq!(taken.as_str(), TOKEN);
        delete_auto_unlock_token(&vault, Some(identity), "acct").unwrap();
    }

    #[test]
    fn delete_leaves_no_unlockable_form() {
        let (_temp, vault) = temp_vault();
        let identity = "v2-test-delete";
        store_auto_unlock_token(
            &vault,
            identity,
            PortableAutoUnlockMode::Machine,
            "acct",
            TOKEN,
        )
        .unwrap();
        delete_auto_unlock_token(&vault, Some(identity), "acct").unwrap();
        // No surviving file, key, or credential-manager form can re-enable
        // automatic unlock after a disable.
        assert!(
            take_auto_unlock_token(&vault, identity, "acct")
                .unwrap()
                .is_none()
        );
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

// The classifier and the folder-mode wrap are platform-independent, so
// they run on every CI host, not only where the CNG store exists.
#[cfg(test)]
mod blob_tests {
    use super::{
        AUTO_UNLOCK_ENVELOPE_FORMAT, AUTO_UNLOCK_ENVELOPE_VERSION, AutoUnlockBlobKind,
        DPAPI_BLOB_MAGIC, FILE_MODE_KEY_LEN, PortableAutoUnlockMode, PortableKeystoreError,
        auto_unlock_envelope_bytes, classify_auto_unlock_blob, delete_auto_unlock_token,
        forget_auto_unlock_mode, key_file_path, remembered_auto_unlock_mode,
        store_auto_unlock_token, take_auto_unlock_token, token_file_path,
    };
    use crate::PORTABLE_KEYSTORE_FILENAME;

    // The base64 shape every real token takes: the encoded 32-byte
    // derived key.
    const TOKEN: &str = "YWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFh";

    fn envelope_bytes(mode: PortableAutoUnlockMode, nonce: &str, ciphertext: &str) -> Vec<u8> {
        auto_unlock_envelope_bytes(mode, nonce, ciphertext).unwrap()
    }

    #[test]
    fn blob_classifier_dispatches_on_envelope_and_magic() {
        // A valid JSON envelope in either mode is the wrapped form.
        for mode in [
            PortableAutoUnlockMode::Machine,
            PortableAutoUnlockMode::Folder,
        ] {
            assert_eq!(
                classify_auto_unlock_blob(&envelope_bytes(mode, "nonce", "ct")),
                AutoUnlockBlobKind::Envelope
            );
        }
        // An envelope claiming an unknown mode is corrupt, not a new
        // format: it must classify as invalid, not be guessed.
        let unknown_mode = serde_json::to_vec(&serde_json::json!({
            "format": AUTO_UNLOCK_ENVELOPE_FORMAT,
            "version": AUTO_UNLOCK_ENVELOPE_VERSION,
            "mode": "portable",
            "nonce": "",
            "ciphertext": ""
        }))
        .unwrap();
        assert_eq!(
            classify_auto_unlock_blob(&unknown_mode),
            AutoUnlockBlobKind::Invalid
        );
        // The DPAPI form is recognized by its magic even at arbitrary
        // lengths, where it would otherwise be indistinguishable.
        let mut dpapi = DPAPI_BLOB_MAGIC.to_vec();
        dpapi.resize(512, 0);
        assert_eq!(
            classify_auto_unlock_blob(&dpapi),
            AutoUnlockBlobKind::LegacyDpapi
        );
        // Anything else is corrupt and must not be guessed.
        assert_eq!(
            classify_auto_unlock_blob(&[1, 2, 3]),
            AutoUnlockBlobKind::Invalid
        );
    }

    #[test]
    fn folder_mode_wrap_round_trip_preserves_the_token() {
        let temp = tempfile::tempdir().unwrap();
        let vault = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        store_auto_unlock_token(
            &vault,
            "v2-test-folder",
            PortableAutoUnlockMode::Folder,
            "acct",
            TOKEN,
        )
        .unwrap();
        // The key file that makes the token travel lives beside the vault.
        assert_eq!(
            std::fs::read(key_file_path(&vault)).unwrap().len(),
            FILE_MODE_KEY_LEN
        );
        let taken = take_auto_unlock_token(&vault, "v2-test-folder", "acct")
            .unwrap()
            .expect("stored token");
        assert_eq!(taken.as_str(), TOKEN);
        assert_eq!(
            classify_auto_unlock_blob(&std::fs::read(token_file_path(&vault)).unwrap()),
            AutoUnlockBlobKind::Envelope
        );
        assert_eq!(
            super::parse_auto_unlock_envelope(&std::fs::read(token_file_path(&vault)).unwrap())
                .unwrap()
                .mode,
            PortableAutoUnlockMode::Folder
        );
        // The disable sweep touches the native secret store on non-Windows
        // hosts, where a headless CI runner has none; only the Windows CI
        // host exercises the full cleanup.
        #[cfg(target_os = "windows")]
        {
            super::delete_auto_unlock_token(&vault, Some("v2-test-folder"), "acct").unwrap();
            // Both the envelope and its key file are gone after a disable.
            assert!(!token_file_path(&vault).exists());
            assert!(!key_file_path(&vault).exists());
        }
    }

    #[test]
    fn folder_mode_falls_back_when_the_key_file_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        let vault = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        store_auto_unlock_token(
            &vault,
            "v2-test-stale-folder",
            PortableAutoUnlockMode::Folder,
            "acct",
            TOKEN,
        )
        .unwrap();
        // The key file was lost (or the folder was copied to a host where
        // it never existed): the envelope must be dropped, not retried on
        // every launch.
        std::fs::remove_file(key_file_path(&vault)).unwrap();
        assert!(matches!(
            take_auto_unlock_token(&vault, "v2-test-stale-folder", "acct"),
            Err(PortableKeystoreError::InvalidAutoUnlockCredential)
        ));
        assert!(!token_file_path(&vault).exists());
    }

    #[test]
    fn remembered_mode_survives_disable_and_forgets_with_the_vault() {
        let temp = tempfile::tempdir().unwrap();
        let vault = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        assert_eq!(remembered_auto_unlock_mode(&vault), None);

        store_auto_unlock_token(
            &vault,
            "v2-test-mode",
            PortableAutoUnlockMode::Folder,
            "acct",
            TOKEN,
        )
        .unwrap();
        assert_eq!(
            remembered_auto_unlock_mode(&vault),
            Some(PortableAutoUnlockMode::Folder)
        );
        // A disable removes the envelope, but the preference must remain so
        // re-enabling the toggle restores the folder mode.
        delete_auto_unlock_token(&vault, Some("v2-test-mode"), "acct").unwrap();
        assert!(!token_file_path(&vault).exists());
        assert_eq!(
            remembered_auto_unlock_mode(&vault),
            Some(PortableAutoUnlockMode::Folder)
        );

        // The last successful store wins; the machine store needs the native
        // secret store, which headless non-Windows CI hosts do not have.
        #[cfg(target_os = "windows")]
        {
            store_auto_unlock_token(
                &vault,
                "v2-test-mode",
                PortableAutoUnlockMode::Machine,
                "acct",
                TOKEN,
            )
            .unwrap();
            assert_eq!(
                remembered_auto_unlock_mode(&vault),
                Some(PortableAutoUnlockMode::Machine)
            );
            delete_auto_unlock_token(&vault, Some("v2-test-mode"), "acct").unwrap();
        }

        forget_auto_unlock_mode(&vault);
        assert_eq!(remembered_auto_unlock_mode(&vault), None);
    }
}
