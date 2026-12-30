// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

//! Encrypted secret storage for portable mode.

use std::{collections::BTreeMap, fmt, fs, path::Path, sync::LazyLock};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as BASE64, URL_SAFE as BASE64_URL},
};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, aead::Aead};
use oxideterm_atomic_file::{Published, publish, publish_removal};
use parking_lot::{RwLock, RwLockUpgradableReadGuard};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    PortableBootstrapStatus, PortableError, autounlock_store, portable_keystore_file_path,
};

const PORTABLE_KEYSTORE_FORMAT: &str = "oxideterm.portable.keystore";
const PORTABLE_KEYSTORE_VERSION: u32 = 1;
const PORTABLE_KEYSTORE_NONCE_LEN: usize = 12;
const PORTABLE_KEYSTORE_SALT_LEN: usize = 32;
const PORTABLE_KEYSTORE_KDF_V1: u32 = 0x0001;
const PORTABLE_KEYSTORE_CURRENT_KDF: u32 = PORTABLE_KEYSTORE_KDF_V1;

// An upgradable reader serializes vault transitions against other writers
// without excluding credential readers during password derivation or OS access.
static VAULT: LazyLock<RwLock<Vault>> = LazyLock::new(|| RwLock::new(Vault::Unknown));

enum Vault {
    Unknown,
    Missing,
    Locked,
    Unlocked(PortableKeystoreSession),
}

impl Vault {
    fn session(&self) -> Result<&PortableKeystoreSession, PortableKeystoreError> {
        match self {
            Self::Unlocked(session) => Ok(session),
            _ => Err(PortableKeystoreError::Locked),
        }
    }

    fn session_mut(&mut self) -> Result<&mut PortableKeystoreSession, PortableKeystoreError> {
        match self {
            Self::Unlocked(session) => Ok(session),
            _ => Err(PortableKeystoreError::Locked),
        }
    }

    fn lock(&mut self) {
        if matches!(self, Self::Unlocked(_)) {
            *self = Self::Locked;
        }
    }

    fn status(&self) -> Option<PortableBootstrapStatus> {
        match self {
            Self::Unknown => None,
            Self::Missing => Some(PortableBootstrapStatus::NeedsSetup),
            Self::Locked => Some(PortableBootstrapStatus::Locked),
            Self::Unlocked(_) => Some(PortableBootstrapStatus::Unlocked),
        }
    }
}

pub(super) fn bootstrap_status(
    path: &Path,
    refresh: bool,
) -> Result<PortableBootstrapStatus, PortableError> {
    if !refresh && let Some(status) = VAULT.read().status() {
        return Ok(status);
    }
    let mut vault = VAULT.write();
    if matches!(*vault, Vault::Unlocked(_)) {
        return Ok(PortableBootstrapStatus::Unlocked);
    }
    if path.try_exists().map_err(PortableError::KeystoreIo)? {
        *vault = Vault::Locked;
        Ok(PortableBootstrapStatus::Locked)
    } else {
        *vault = Vault::Missing;
        Ok(PortableBootstrapStatus::NeedsSetup)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PortableKeystoreError {
    #[error("Portable keystore is only available in portable mode")]
    NotPortableMode,

    #[error("Portable mode state error: {0}")]
    PortableState(String),

    #[error("Portable keystore is not initialized")]
    Missing,

    #[error("Portable keystore already exists")]
    AlreadyExists,

    #[error("Portable keystore is locked")]
    Locked,

    #[error("Secret not found for ID: {0}")]
    NotFound(String),

    #[error("Multiple legacy secret entries match one portable account")]
    AmbiguousLegacyAccounts,

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("MessagePack encode error: {0}")]
    MsgPackEncode(#[from] rmp_serde::encode::Error),

    #[error("MessagePack decode error: {0}")]
    MsgPackDecode(#[from] rmp_serde::decode::Error),

    #[error("Base64 error: {0}")]
    Base64(#[from] base64::DecodeError),

    #[error("Portable keystore is corrupted")]
    Corrupted,

    #[error("Unsupported portable keystore version {0}")]
    UnsupportedVersion(u32),

    #[error("Portable keystore cryptographic operation failed")]
    Crypto,

    #[error("Portable keystore decryption failed")]
    DecryptionFailed,

    #[error("Portable automatic unlock credential is invalid")]
    InvalidAutoUnlockCredential,

    #[error("Portable automatic unlock storage is unavailable")]
    CredentialStore,
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct PortableKeystorePayload {
    #[serde(default)]
    services: BTreeMap<String, BTreeMap<String, Zeroizing<String>>>,
}

impl fmt::Debug for PortableKeystorePayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secret_count = self.services.values().map(BTreeMap::len).sum::<usize>();
        formatter
            .debug_struct("PortableKeystorePayload")
            .field("services", &self.services.len())
            .field("secrets", &secret_count)
            .field("secret_values", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PortableKeystoreEnvelope {
    format: String,
    version: u32,
    kdf_version: u32,
    salt: String,
    nonce: String,
    ciphertext: String,
}

struct PortableKeystoreSession {
    salt: [u8; PORTABLE_KEYSTORE_SALT_LEN],
    key: Zeroizing<[u8; 32]>,
    payload: PortableKeystorePayload,
}

struct DecodedPortableKeystoreEnvelope {
    kdf_version: u32,
    salt: [u8; PORTABLE_KEYSTORE_SALT_LEN],
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortableAutoUnlockOutcome {
    NotConfigured,
    Unlocked,
    InvalidCredentialRemoved,
}

/// How the auto-unlock token is protected. `machine` keeps it bound to one
/// device (CNG key on Windows, native secret store elsewhere); `folder`
/// wraps it with a key file beside the vault so it travels with the
/// portable data directory. The kebab-case names are the stored form.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PortableAutoUnlockMode {
    Machine,
    Folder,
}

impl fmt::Debug for PortableKeystoreSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PortableKeystoreSession")
            .field("salt_len", &self.salt.len())
            .field("key", &"<redacted>")
            .field("payload", &self.payload)
            .finish()
    }
}

fn portable_keystore_path() -> Result<std::path::PathBuf, PortableKeystoreError> {
    portable_keystore_file_path()
        .map_err(map_portable_error)?
        .ok_or(PortableKeystoreError::NotPortableMode)
}

fn map_portable_error(error: PortableError) -> PortableKeystoreError {
    PortableKeystoreError::PortableState(error.to_string())
}

fn derive_key(
    password: &str,
    salt: &[u8; PORTABLE_KEYSTORE_SALT_LEN],
    kdf_version: u32,
) -> Result<Zeroizing<[u8; 32]>, PortableKeystoreError> {
    if kdf_version != PORTABLE_KEYSTORE_KDF_V1 && kdf_version != 0 {
        return Err(PortableKeystoreError::UnsupportedVersion(kdf_version));
    }

    // Match the .oxide/Tauri portable KDF envelope: Argon2id, 256 MiB memory,
    // 4 iterations, 4 lanes. The derived key is zeroized when replaced/dropped.
    let params = Params::new(262_144, 4, 4, Some(32)).map_err(|_| PortableKeystoreError::Crypto)?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(password.as_bytes(), salt, &mut *key)
        .map_err(|_| PortableKeystoreError::Crypto)?;
    Ok(key)
}

fn load_session_from_path(
    path: &Path,
    password: &str,
) -> Result<PortableKeystoreSession, PortableKeystoreError> {
    let decoded = decode_envelope_from_path(path)?;
    let key = derive_key(password, &decoded.salt, decoded.kdf_version)?;
    decrypt_session(decoded, key)
}

fn decode_envelope_from_path(
    path: &Path,
) -> Result<DecodedPortableKeystoreEnvelope, PortableKeystoreError> {
    let bytes = fs::read(path)?;
    let envelope: PortableKeystoreEnvelope = serde_json::from_slice(&bytes)?;
    if envelope.format != PORTABLE_KEYSTORE_FORMAT {
        return Err(PortableKeystoreError::Corrupted);
    }
    if envelope.version != PORTABLE_KEYSTORE_VERSION {
        return Err(PortableKeystoreError::UnsupportedVersion(envelope.version));
    }

    let salt_vec = BASE64.decode(envelope.salt)?;
    let nonce_vec = BASE64.decode(envelope.nonce)?;
    let ciphertext = BASE64.decode(envelope.ciphertext)?;
    let salt: [u8; PORTABLE_KEYSTORE_SALT_LEN] = salt_vec
        .try_into()
        .map_err(|_| PortableKeystoreError::Corrupted)?;
    if nonce_vec.len() != PORTABLE_KEYSTORE_NONCE_LEN {
        return Err(PortableKeystoreError::Corrupted);
    }

    if envelope.kdf_version != PORTABLE_KEYSTORE_KDF_V1 && envelope.kdf_version != 0 {
        return Err(PortableKeystoreError::UnsupportedVersion(
            envelope.kdf_version,
        ));
    }
    Ok(DecodedPortableKeystoreEnvelope {
        kdf_version: envelope.kdf_version,
        salt,
        nonce: nonce_vec,
        ciphertext,
    })
}

fn decrypt_session(
    decoded: DecodedPortableKeystoreEnvelope,
    key: Zeroizing<[u8; 32]>,
) -> Result<PortableKeystoreSession, PortableKeystoreError> {
    let cipher =
        ChaCha20Poly1305::new_from_slice(&*key).map_err(|_| PortableKeystoreError::Crypto)?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&decoded.nonce),
                decoded.ciphertext.as_ref(),
            )
            .map_err(|_| PortableKeystoreError::DecryptionFailed)?,
    );
    let payload = rmp_serde::from_slice::<PortableKeystorePayload>(&plaintext)?;
    Ok(PortableKeystoreSession {
        salt: decoded.salt,
        key,
        payload,
    })
}

fn persist_session_to_path(
    path: &Path,
    session: &PortableKeystoreSession,
) -> Result<Published, PortableKeystoreError> {
    let plaintext = Zeroizing::new(rmp_serde::to_vec_named(&session.payload)?);
    let cipher = ChaCha20Poly1305::new_from_slice(&*session.key)
        .map_err(|_| PortableKeystoreError::Crypto)?;
    let mut nonce = [0u8; PORTABLE_KEYSTORE_NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext.as_ref())
        .map_err(|_| PortableKeystoreError::Crypto)?;

    let envelope = PortableKeystoreEnvelope {
        format: PORTABLE_KEYSTORE_FORMAT.to_string(),
        version: PORTABLE_KEYSTORE_VERSION,
        kdf_version: PORTABLE_KEYSTORE_CURRENT_KDF,
        salt: BASE64.encode(session.salt),
        nonce: BASE64.encode(nonce),
        ciphertext: BASE64.encode(ciphertext),
    };

    let serialized = Zeroizing::new(serde_json::to_vec_pretty(&envelope)?);
    Ok(publish(path, &serialized)?)
}

pub fn portable_keystore_exists() -> Result<bool, PortableKeystoreError> {
    Ok(portable_keystore_path()?.try_exists()?)
}

pub fn is_portable_keystore_unlocked() -> bool {
    VAULT.read().session().is_ok()
}

fn portable_auto_unlock_account(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    format!("v1:{}", resolved.display())
}

// The CNG key name for one vault. The salt is a per-vault random that
// travels inside the cleartext envelope, so the identity survives folder
// moves on the same Windows account, while a fresh machine has no key
// under it. The URL-safe alphabet is a conservative choice: the CNG key
// name is a store property rather than a file name, but a plain alphabet
// keeps it valid under every store's naming rules.
fn portable_vault_identity(salt: &[u8; PORTABLE_KEYSTORE_SALT_LEN]) -> String {
    format!("v2-{}", BASE64_URL.encode(salt))
}

// The envelope is the identity source; an unreadable vault skips the CNG
// key cleanup instead of blocking the deletion.
fn envelope_identity(path: &Path) -> Option<String> {
    decode_envelope_from_path(path)
        .ok()
        .map(|decoded| portable_vault_identity(&decoded.salt))
}

fn encode_auto_unlock_key(key: &[u8; 32]) -> Zeroizing<String> {
    // The encoded derived key is an unavoidable OS-store handoff owner and is
    // wiped immediately after the credential manager consumes it.
    Zeroizing::new(BASE64.encode(key))
}

fn decode_auto_unlock_key(token: &str) -> Result<Zeroizing<[u8; 32]>, PortableKeystoreError> {
    let decoded = Zeroizing::new(
        BASE64
            .decode(token)
            .map_err(|_| PortableKeystoreError::InvalidAutoUnlockCredential)?,
    );
    let key = decoded
        .as_slice()
        .try_into()
        .map_err(|_| PortableKeystoreError::InvalidAutoUnlockCredential)?;
    Ok(Zeroizing::new(key))
}

fn store_auto_unlock_key(
    path: &Path,
    key: &[u8; 32],
    salt: &[u8; PORTABLE_KEYSTORE_SALT_LEN],
    mode: PortableAutoUnlockMode,
) -> Result<(), PortableKeystoreError> {
    let account = portable_auto_unlock_account(path);
    let token = encode_auto_unlock_key(key);
    autounlock_store::store_auto_unlock_token(
        path,
        &portable_vault_identity(salt),
        mode,
        &account,
        token.as_str(),
    )
}

pub fn portable_auto_unlock_enabled() -> Result<bool, PortableKeystoreError> {
    let path = portable_keystore_path()?;
    if !path.try_exists()? {
        return Ok(false);
    }
    autounlock_store::auto_unlock_token_exists(&path, &portable_auto_unlock_account(&path))
}

/// The mode that protects the stored auto-unlock token, or `None` when
/// automatic unlock is off. Used by the status snapshot so the settings
/// view can show which protection the token currently has.
pub fn portable_auto_unlock_mode() -> Result<Option<PortableAutoUnlockMode>, PortableKeystoreError>
{
    let path = portable_keystore_path()?;
    if !path.try_exists()? {
        return Ok(None);
    }
    autounlock_store::auto_unlock_token_mode(&path, &portable_auto_unlock_account(&path))
}

pub fn enable_portable_auto_unlock(
    mode: PortableAutoUnlockMode,
) -> Result<(), PortableKeystoreError> {
    let path = portable_keystore_path()?;
    let (token, salt) = {
        let guard = VAULT.read();
        let session = guard.session()?;
        (encode_auto_unlock_key(&session.key), session.salt)
    };
    autounlock_store::store_auto_unlock_token(
        &path,
        &portable_vault_identity(&salt),
        mode,
        &portable_auto_unlock_account(&path),
        token.as_str(),
    )
}

/// Enables automatic unlock with the mode the user last chose, falling back to
/// machine mode on a first enable. A stored envelope stays authoritative; the
/// remembered preference fills in after a disable removed the envelope.
pub fn enable_portable_auto_unlock_preferred() -> Result<(), PortableKeystoreError> {
    let path = portable_keystore_path()?;
    let mode = portable_auto_unlock_mode()?
        .or_else(|| autounlock_store::remembered_auto_unlock_mode(&path))
        .unwrap_or(PortableAutoUnlockMode::Machine);
    enable_portable_auto_unlock(mode)
}

pub fn disable_portable_auto_unlock() -> Result<(), PortableKeystoreError> {
    let path = portable_keystore_path()?;
    let identity = envelope_identity(&path);
    autounlock_store::delete_auto_unlock_token(
        &path,
        identity.as_deref(),
        &portable_auto_unlock_account(&path),
    )
}

pub fn try_portable_auto_unlock() -> Result<PortableAutoUnlockOutcome, PortableKeystoreError> {
    let path = portable_keystore_path()?;
    let guard = VAULT.upgradable_read();
    if !path.try_exists()? {
        return Ok(PortableAutoUnlockOutcome::NotConfigured);
    }
    let account = portable_auto_unlock_account(&path);
    // The cleartext envelope salt names the CNG key, so it is read before
    // the token lookup; the token itself still needs no password.
    let decoded = decode_envelope_from_path(&path)?;
    let identity = portable_vault_identity(&decoded.salt);
    let token = match autounlock_store::take_auto_unlock_token(&path, &identity, &account) {
        Ok(Some(token)) => token,
        Ok(None) => return Ok(PortableAutoUnlockOutcome::NotConfigured),
        Err(PortableKeystoreError::InvalidAutoUnlockCredential) => {
            // The stored credential cannot be decrypted on this machine and was
            // already removed, so the password prompt stays the fallback.
            return Ok(PortableAutoUnlockOutcome::InvalidCredentialRemoved);
        }
        Err(error) => return Err(error),
    };
    let key = match decode_auto_unlock_key(token.as_str()) {
        Ok(key) => key,
        Err(PortableKeystoreError::InvalidAutoUnlockCredential) => {
            // A stale token must not block the password fallback.
            autounlock_store::delete_auto_unlock_token(&path, Some(&identity), &account)?;
            return Ok(PortableAutoUnlockOutcome::InvalidCredentialRemoved);
        }
        Err(error) => return Err(error),
    };
    match decrypt_session(decoded, key) {
        Ok(session) => {
            *RwLockUpgradableReadGuard::upgrade(guard) = Vault::Unlocked(session);
            Ok(PortableAutoUnlockOutcome::Unlocked)
        }
        Err(PortableKeystoreError::DecryptionFailed) => {
            // A stale device credential must not block the password fallback or
            // be retried on every subsequent launch.
            autounlock_store::delete_auto_unlock_token(&path, Some(&identity), &account)?;
            Ok(PortableAutoUnlockOutcome::InvalidCredentialRemoved)
        }
        Err(error) => Err(error),
    }
}

pub fn create_portable_keystore(password: &str) -> Result<(), PortableKeystoreError> {
    let path = portable_keystore_path()?;
    let guard = VAULT.upgradable_read();
    if path.try_exists()? {
        return Err(PortableKeystoreError::AlreadyExists);
    }
    let mut salt = [0u8; PORTABLE_KEYSTORE_SALT_LEN];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let key = derive_key(password, &salt, PORTABLE_KEYSTORE_CURRENT_KDF)?;
    let session = PortableKeystoreSession {
        salt,
        key,
        payload: PortableKeystorePayload::default(),
    };
    let published = persist_session_to_path(&path, &session)?;
    *RwLockUpgradableReadGuard::upgrade(guard) = Vault::Unlocked(session);
    published.into_result()?;
    Ok(())
}

pub fn unlock_portable_keystore(password: &str) -> Result<(), PortableKeystoreError> {
    let path = portable_keystore_path()?;
    let guard = VAULT.upgradable_read();
    if !path.try_exists()? {
        tracing::warn!("portable keystore unlock failed: keystore file is missing");
        return Err(PortableKeystoreError::Missing);
    }
    let session = load_session_from_path(&path, password).inspect_err(|error| {
        tracing::warn!(error = %error, "portable keystore unlock failed");
    })?;
    *RwLockUpgradableReadGuard::upgrade(guard) = Vault::Unlocked(session);
    tracing::info!("portable keystore unlocked");
    Ok(())
}

pub fn change_portable_keystore_password(
    current_password: &str,
    new_password: &str,
) -> Result<(), PortableKeystoreError> {
    let path = portable_keystore_path()?;
    let guard = VAULT.upgradable_read();
    if !path.try_exists()? {
        return Err(PortableKeystoreError::Missing);
    }
    let current_session = load_session_from_path(&path, current_password)?;
    let auto_unlock_enabled = portable_auto_unlock_enabled()?;
    // The password change re-derives the key under a fresh salt,
    // so the stored token must be re-wrapped in the mode that protects it
    // today; a missing token defaults to the machine binding.
    let auto_unlock_mode = portable_auto_unlock_mode()?.unwrap_or(PortableAutoUnlockMode::Machine);
    let mut new_salt = [0u8; PORTABLE_KEYSTORE_SALT_LEN];
    rand::rngs::OsRng.fill_bytes(&mut new_salt);
    let new_key = derive_key(new_password, &new_salt, PORTABLE_KEYSTORE_CURRENT_KDF)?;
    let next_session = PortableKeystoreSession {
        salt: new_salt,
        key: new_key,
        payload: current_session.payload,
    };
    if auto_unlock_enabled {
        // Publish the matching device credential first so a successful vault
        // replacement can never leave automatic unlock bound to the old key.
        store_auto_unlock_key(
            &path,
            &next_session.key,
            &next_session.salt,
            auto_unlock_mode,
        )?;
    }
    let published = persist_session_to_path(&path, &next_session).inspect_err(|error| {
        tracing::warn!(error = %error, "failed to persist portable keystore after password change");
        if auto_unlock_enabled {
            // The old vault is still authoritative. Best-effort restoration
            // avoids turning an atomic file-write failure into a stale binding.
            let _ = store_auto_unlock_key(
                &path,
                &current_session.key,
                &current_session.salt,
                auto_unlock_mode,
            );
            // The just-published new identity is now orphaned; drop its CNG
            // key so failed password changes cannot leak one key per attempt.
            let _ = autounlock_store::delete_stale_auto_unlock_key(&portable_vault_identity(
                &next_session.salt,
            ));
        }
    })?;
    *RwLockUpgradableReadGuard::upgrade(guard) = Vault::Unlocked(next_session);
    published.into_result()?;
    if auto_unlock_enabled {
        // The superseded identity's key cannot decrypt anything once the
        // vault carries the new salt, so its key is dropped as inert cleanup.
        let _ = autounlock_store::delete_stale_auto_unlock_key(&portable_vault_identity(
            &current_session.salt,
        ));
    }
    tracing::info!("portable keystore password updated");
    Ok(())
}

pub fn delete_portable_keystore() -> Result<(), PortableKeystoreError> {
    let path = portable_keystore_path()?;
    let mut vault = VAULT.write();
    // The vault identity disappears with the vault file, so it is captured
    // before the deletion.
    let identity = envelope_identity(&path);
    vault.lock();
    let published = publish_removal(&path)?;
    *vault = Vault::Missing;
    // Once the vault is gone, an orphaned derived key cannot reveal data. Do
    // not make a completed reset fail solely because the OS store is offline.
    let _ = autounlock_store::delete_auto_unlock_token(
        &path,
        identity.as_deref(),
        &portable_auto_unlock_account(&path),
    );
    // A reset vault is a fresh start, so the remembered mode preference goes too.
    autounlock_store::forget_auto_unlock_mode(&path);
    published.into_result()?;
    tracing::info!("portable keystore deleted");
    Ok(())
}

pub fn store_secret(
    service: &str,
    account: &str,
    secret: &str,
) -> Result<(), PortableKeystoreError> {
    update_secret(service, account, None, Some(secret))
}

/// Stores the canonical portable account and removes obsolete username-bound aliases.
pub fn store_secret_replacing_legacy_accounts(
    service: &str,
    account: &str,
    legacy_account_suffix: &str,
    secret: &str,
) -> Result<(), PortableKeystoreError> {
    update_secret(service, account, Some(legacy_account_suffix), Some(secret))
}

pub fn delete_secret(service: &str, account: &str) -> Result<(), PortableKeystoreError> {
    update_secret(service, account, None, None)
}

/// Deletes a canonical portable account together with every obsolete legacy alias.
pub fn delete_secret_with_legacy_accounts(
    service: &str,
    account: &str,
    legacy_account_suffix: &str,
) -> Result<(), PortableKeystoreError> {
    update_secret(service, account, Some(legacy_account_suffix), None)
}

fn update_secret(
    service: &str,
    account: &str,
    legacy_suffix: Option<&str>,
    secret: Option<&str>,
) -> Result<(), PortableKeystoreError> {
    let path = portable_keystore_path()?;
    update_secret_at_path(
        &path,
        VAULT.write().session_mut()?,
        service,
        account,
        legacy_suffix,
        secret,
    )
}

fn update_secret_at_path(
    path: &Path,
    session: &mut PortableKeystoreSession,
    service: &str,
    account: &str,
    legacy_suffix: Option<&str>,
    secret: Option<&str>,
) -> Result<(), PortableKeystoreError> {
    let services = &mut session.payload.services;
    let accounts = if secret.is_some() {
        services.entry(service.to_owned()).or_default()
    } else if let Some(accounts) = services.get_mut(service) {
        accounts
    } else {
        return Ok(());
    };

    // Keep only displaced owners until replacement. Never clone the vault for rollback.
    let previous = accounts.remove_entry(account);
    let mut aliases = Vec::new();
    if let Some(suffix) = legacy_suffix {
        aliases.extend(accounts.extract_if(.., |name, _| name.ends_with(suffix)));
    }
    if let Some(value) = secret {
        accounts.insert(account.to_owned(), Zeroizing::new(value.to_owned()));
    } else if previous.is_none() && aliases.is_empty() {
        return Ok(());
    } else if accounts.is_empty() {
        services.remove(service);
    }

    let published = persist_session_to_path(path, session).inspect_err(|_| {
        let services = &mut session.payload.services;
        let accounts = services.entry(service.to_owned()).or_default();
        accounts.remove(account);
        accounts.extend(previous);
        accounts.extend(aliases);
        if accounts.is_empty() {
            services.remove(service);
        }
    })?;
    published.into_result()?;
    Ok(())
}

fn lookup_secret<'a>(
    session: &'a PortableKeystoreSession,
    service: &str,
    account: &str,
) -> Option<&'a Zeroizing<String>> {
    session.payload.services.get(service)?.get(account)
}

pub fn get_secret(
    service: &str,
    account: &str,
) -> Result<Zeroizing<String>, PortableKeystoreError> {
    lookup_secret(VAULT.read().session()?, service, account)
        .cloned()
        .ok_or_else(|| PortableKeystoreError::NotFound(account.to_string()))
}

pub fn secret_exists(service: &str, account: &str) -> Result<bool, PortableKeystoreError> {
    Ok(lookup_secret(VAULT.read().session()?, service, account).is_some())
}

/// Loads a canonical portable account or atomically migrates one legacy alias.
pub fn get_secret_migrating_legacy_account(
    service: &str,
    account: &str,
    legacy_account_suffix: &str,
) -> Result<Zeroizing<String>, PortableKeystoreError> {
    {
        let guard = VAULT.read();
        let session = guard.session()?;
        if let Some(secret) = lookup_secret(session, service, account) {
            return Ok(secret.clone());
        }
        // Most misses do not have an alias. Do not serialize them behind a writer.
        let accounts = session
            .payload
            .services
            .get(service)
            .ok_or_else(|| PortableKeystoreError::NotFound(account.to_owned()))?;
        unique_legacy_account(accounts, account, legacy_account_suffix)?;
    }
    let path = portable_keystore_path()?;
    // Another writer may have migrated or removed the alias since the shared read.
    get_secret_migrating_legacy_account_at_path(
        &path,
        VAULT.write().session_mut()?,
        service,
        account,
        legacy_account_suffix,
    )
}

fn unique_legacy_account<'a>(
    accounts: &'a BTreeMap<String, Zeroizing<String>>,
    account: &str,
    suffix: &str,
) -> Result<&'a str, PortableKeystoreError> {
    let mut matches = accounts
        .keys()
        .filter(|key| key.as_str() != account && key.ends_with(suffix));
    let first = matches
        .next()
        .ok_or_else(|| PortableKeystoreError::NotFound(account.to_owned()))?;
    if matches.next().is_some() {
        return Err(PortableKeystoreError::AmbiguousLegacyAccounts);
    }
    Ok(first)
}

fn get_secret_migrating_legacy_account_at_path(
    path: &Path,
    session: &mut PortableKeystoreSession,
    service: &str,
    account: &str,
    legacy_account_suffix: &str,
) -> Result<Zeroizing<String>, PortableKeystoreError> {
    let Some(accounts) = session.payload.services.get_mut(service) else {
        return Err(PortableKeystoreError::NotFound(account.to_string()));
    };
    if let Some(secret) = accounts.get(account) {
        // The returned copy is an unavoidable output owner and remains zeroizing.
        return Ok(secret.clone());
    }

    let legacy_account =
        unique_legacy_account(accounts, account, legacy_account_suffix)?.to_owned();
    let secret = accounts
        .remove(&legacy_account)
        .ok_or_else(|| PortableKeystoreError::NotFound(account.to_string()))?;
    accounts.insert(account.to_string(), secret);

    let published = persist_session_to_path(path, session).inspect_err(|_| {
        // Roll the alias move back without cloning the secret value.
        let accounts = session
            .payload
            .services
            .get_mut(service)
            .expect("portable service disappeared during migration");
        let secret = accounts
            .remove(account)
            .expect("canonical portable account disappeared during migration");
        accounts.insert(legacy_account, secret);
    })?;
    published.into_result()?;

    let secret = session
        .payload
        .services
        .get(service)
        .and_then(|accounts| accounts.get(account))
        .expect("migrated portable account disappeared after persistence");
    // Authentication receives one zeroizing owner; the encrypted session keeps
    // the durable canonical copy until the vault is locked.
    Ok(secret.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PORTABLE_KEYSTORE_FILENAME;

    fn sample_session(password: &str) -> PortableKeystoreSession {
        let salt = [7u8; PORTABLE_KEYSTORE_SALT_LEN];
        PortableKeystoreSession {
            salt,
            key: derive_key(password, &salt, PORTABLE_KEYSTORE_CURRENT_KDF).unwrap(),
            payload: PortableKeystorePayload::default(),
        }
    }

    #[test]
    fn auto_unlock_account_is_bound_to_the_vault_location() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        let second = temp.path().join("other").join(PORTABLE_KEYSTORE_FILENAME);

        // The account identifies one vault, so the same path keeps the same
        // entry while a different vault never shares it. The joined keystore
        // does not exist, so `canonicalize` falls back to the path itself and
        // the expected value is a stable, independently computed form.
        assert_eq!(
            portable_auto_unlock_account(&first),
            format!("v1:{}", first.display())
        );
        assert_ne!(
            portable_auto_unlock_account(&first),
            portable_auto_unlock_account(&second)
        );
        assert!(portable_auto_unlock_account(&first).starts_with("v1:"));
    }

    #[test]
    fn vault_identity_is_stable_per_salt() {
        let salt_a = [7u8; PORTABLE_KEYSTORE_SALT_LEN];
        // 0xFB groups encode to `+`/`/` in the standard base64 alphabet, so
        // this guards the URL-safe encoding the CNG key name depends on.
        let salt_b = [0xfb_u8; PORTABLE_KEYSTORE_SALT_LEN];

        let identity_a = portable_vault_identity(&salt_a);
        assert_eq!(identity_a, portable_vault_identity(&salt_a));
        assert_ne!(identity_a, portable_vault_identity(&salt_b));
        // The version prefix keeps a future identity scheme from silently
        // re-keying existing vaults.
        assert!(identity_a.starts_with("v2-"));
        // CNG key names become file names on disk, so the identity must
        // stay free of path separators and the standard-alphabet symbols.
        let identity_b = portable_vault_identity(&salt_b);
        assert!(!identity_b.contains('+'));
        assert!(!identity_b.contains('/'));
    }

    #[test]
    fn encrypted_vault_preserves_secrets_and_requires_a_valid_unlock_credential() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        let mut session = sample_session("secret123");
        session
            .payload
            .services
            .entry("svc".to_string())
            .or_default()
            .insert(
                "account".to_string(),
                Zeroizing::new("do-not-print".to_string()),
            );

        // An existing directory cannot be replaced by a regular vault file.
        let blocked = temp.path().join("blocked");
        fs::create_dir(&blocked).unwrap();
        for value in [Some("replacement"), None] {
            assert!(matches!(
                update_secret_at_path(&blocked, &mut session, "svc", "account", None, value),
                Err(PortableKeystoreError::Io(_))
            ));
            assert!(
                lookup_secret(&session, "svc", "account")
                    .is_some_and(|v| v.as_str() == "do-not-print")
            );
        }
        update_secret_at_path(&blocked, &mut session, "svc", "absent", None, None).unwrap();
        update_secret_at_path(
            &blocked,
            &mut session,
            "absent",
            "account",
            Some("@account"),
            None,
        )
        .unwrap();
        update_secret_at_path(
            &blocked,
            &mut session,
            "svc",
            "absent",
            Some("@absent"),
            None,
        )
        .unwrap();

        let debug = format!("{session:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("do-not-print"));

        persist_session_to_path(&path, &session)
            .unwrap()
            .into_result()
            .unwrap();
        let restored = load_session_from_path(&path, "secret123").unwrap();

        let restored_secret = restored
            .payload
            .services
            .get("svc")
            .and_then(|accounts| accounts.get("account"));
        assert_eq!(
            restored_secret.map(|secret| secret.as_str()),
            Some("do-not-print")
        );

        assert!(matches!(
            load_session_from_path(&path, "wrong-password"),
            Err(PortableKeystoreError::DecryptionFailed)
        ));

        let token = encode_auto_unlock_key(&session.key);
        let key = decode_auto_unlock_key(token.as_str()).unwrap();
        let auto_unlocked =
            decrypt_session(decode_envelope_from_path(&path).unwrap(), key).unwrap();
        let mut vault = Vault::Unlocked(restored);
        vault.lock();
        assert_eq!(vault.status(), Some(PortableBootstrapStatus::Locked));
        assert!(matches!(
            vault.session(),
            Err(PortableKeystoreError::Locked)
        ));

        assert_eq!(auto_unlocked.salt, [7u8; PORTABLE_KEYSTORE_SALT_LEN]);
        assert_eq!(
            auto_unlocked
                .payload
                .services
                .get("svc")
                .and_then(|accounts| accounts.get("account"))
                .map(|secret| secret.as_str()),
            Some("do-not-print")
        );
    }

    #[test]
    fn portable_state_errors_are_not_reported_as_non_portable_mode() {
        let error = map_portable_error(PortableError::InvalidPortableDataDir(
            "../escape".to_string(),
        ));

        assert!(matches!(error, PortableKeystoreError::PortableState(_)));
    }

    #[test]
    fn malformed_auto_unlock_key_is_rejected() {
        for token in ["not-base64", "c2hvcnQ="] {
            assert!(matches!(
                decode_auto_unlock_key(token),
                Err(PortableKeystoreError::InvalidAutoUnlockCredential)
            ));
        }
    }

    #[test]
    fn legacy_username_account_is_migrated_and_persisted() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        let mut session = sample_session("secret123");
        session
            .payload
            .services
            .entry("svc".to_string())
            .or_default()
            .insert(
                "old-user@managed-key-id".to_string(),
                Zeroizing::new("private-key-material".to_string()),
            );
        persist_session_to_path(&path, &session)
            .unwrap()
            .into_result()
            .unwrap();

        let secret = get_secret_migrating_legacy_account_at_path(
            &path,
            &mut session,
            "svc",
            "portable:v1:managed-key-id",
            "@managed-key-id",
        )
        .unwrap();

        assert_eq!(secret.as_str(), "private-key-material");
        let restored = load_session_from_path(&path, "secret123").unwrap();
        let accounts = restored.payload.services.get("svc").unwrap();
        assert!(accounts.contains_key("portable:v1:managed-key-id"));
        assert!(!accounts.contains_key("old-user@managed-key-id"));
    }

    #[test]
    fn ambiguous_legacy_accounts_are_not_guessed_or_modified() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        let mut session = sample_session("secret123");
        let accounts = session
            .payload
            .services
            .entry("svc".to_string())
            .or_default();
        accounts.insert(
            "alice@credential-id".to_string(),
            Zeroizing::new("alice-secret".to_string()),
        );
        accounts.insert(
            "bob@credential-id".to_string(),
            Zeroizing::new("bob-secret".to_string()),
        );
        persist_session_to_path(&path, &session)
            .unwrap()
            .into_result()
            .unwrap();

        let error = get_secret_migrating_legacy_account_at_path(
            &path,
            &mut session,
            "svc",
            "portable:v1:credential-id",
            "@credential-id",
        )
        .unwrap_err();

        assert!(matches!(
            error,
            PortableKeystoreError::AmbiguousLegacyAccounts
        ));
        let accounts = session.payload.services.get("svc").unwrap();
        assert!(accounts.contains_key("alice@credential-id"));
        assert!(accounts.contains_key("bob@credential-id"));
        assert!(!accounts.contains_key("portable:v1:credential-id"));
    }

    #[test]
    fn canonical_store_replaces_all_legacy_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        let mut session = sample_session("secret123");
        let accounts = session
            .payload
            .services
            .entry("svc".to_string())
            .or_default();
        accounts.insert(
            "alice@credential-id".to_string(),
            Zeroizing::new("old-alice-secret".to_string()),
        );
        accounts.insert(
            "bob@credential-id".to_string(),
            Zeroizing::new("old-bob-secret".to_string()),
        );
        persist_session_to_path(&path, &session)
            .unwrap()
            .into_result()
            .unwrap();

        update_secret_at_path(
            &path,
            &mut session,
            "svc",
            "portable:v1:credential-id",
            Some("@credential-id"),
            Some("new-secret"),
        )
        .unwrap();

        let restored = load_session_from_path(&path, "secret123").unwrap();
        let accounts = restored.payload.services.get("svc").unwrap();
        assert_eq!(
            accounts
                .get("portable:v1:credential-id")
                .map(|secret| secret.as_str()),
            Some("new-secret")
        );
        assert!(!accounts.contains_key("alice@credential-id"));
        assert!(!accounts.contains_key("bob@credential-id"));
    }

    #[test]
    fn canonical_delete_removes_all_legacy_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(PORTABLE_KEYSTORE_FILENAME);
        let mut session = sample_session("secret123");
        let accounts = session
            .payload
            .services
            .entry("svc".to_string())
            .or_default();
        accounts.insert(
            "portable:v1:credential-id".to_string(),
            Zeroizing::new("current-secret".to_string()),
        );
        accounts.insert(
            "old-user@credential-id".to_string(),
            Zeroizing::new("legacy-secret".to_string()),
        );
        persist_session_to_path(&path, &session)
            .unwrap()
            .into_result()
            .unwrap();

        update_secret_at_path(
            &path,
            &mut session,
            "svc",
            "portable:v1:credential-id",
            Some("@credential-id"),
            None,
        )
        .unwrap();

        let restored = load_session_from_path(&path, "secret123").unwrap();
        assert!(!restored.payload.services.contains_key("svc"));
    }
}
