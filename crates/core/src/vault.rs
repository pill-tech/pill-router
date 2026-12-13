//! AES-256-GCM credential vault.
//!
//! Every secret is sealed with a fresh random 96-bit nonce and AAD bound to
//! `(record_id, secret_kind)`, so a ciphertext copied onto another row or
//! reinterpreted as another kind of secret fails authentication.
//!
//! The 256-bit master key is loaded, in order, from:
//! 1. `PILL_ROUTER_MASTER_KEY` (base64 or hex encoded 32 bytes),
//! 2. the OS keychain (`pill-router-master-key`) when enabled,
//! 3. an auto-generated `0600` keyfile (`<data_dir>/private/master.key`; callers
//!    pass the `private/` directory, see [`crate::layout`]).

use aes_gcm::aead::{Aead, KeyInit, OsRng, Payload};
use aes_gcm::{AeadCore, Aes256Gcm, Key, Nonce};
use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::fmt;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

use crate::error::{CoreError, CoreResult};
use crate::secret::SecretString;

pub const MASTER_KEY_ENV: &str = "PILL_ROUTER_MASTER_KEY";
pub const KEYCHAIN_SERVICE: &str = "pill-router-master-key";
const MAGIC: &[u8; 4] = b"PRV1";
/// Label of the diagnostic subkey derived from the master key. The subkey
/// only keys local diagnostic digests; it never seals or opens a secret.
const DIAGNOSTIC_KEY_LABEL: &[u8] = b"pill-router:diagnostics:v1";

type HmacSha256 = Hmac<Sha256>;
const NONCE_LEN: usize = 12;

/// What a sealed secret is. Part of the AAD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretKind {
    AccountCredential,
    ApiProviderKey,
    PortalSessionSecret,
    SigninState,
    /// Known sentinel proving the master key still matches the data directory.
    Canary,
}

impl SecretKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            SecretKind::AccountCredential => "account_credential",
            SecretKind::ApiProviderKey => "api_provider_key",
            SecretKind::PortalSessionSecret => "portal_session_secret",
            SecretKind::SigninState => "signin_state",
            SecretKind::Canary => "vault_canary",
        }
    }
}

/// Where the master key came from (for `doctor` output; never the key itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    Env,
    Keychain,
    Keyfile(PathBuf),
    Provided,
}

/// 256-bit master key. Zeroized on drop, redacted in Debug.
pub struct MasterKey {
    bytes: Zeroizing<[u8; 32]>,
    source: KeySource,
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MasterKey")
            .field("bytes", &crate::secret::REDACTED)
            .field("source", &self.source)
            .finish()
    }
}

/// Result of a keychain lookup. Only a definitive "item not found" may lead to
/// generating a fresh key; every other failure (locked keychain, denied access,
/// missing tool) must fail closed so an existing key is never shadowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeychainLookup {
    Found(String),
    NotFound,
}

/// OS keychain hook. The default implementation uses the macOS `security` CLI.
pub trait KeychainHook: Send + Sync {
    /// `Ok(NotFound)` only for a definitive missing item; any other failure is `Err`.
    fn get(&self, service: &str) -> CoreResult<KeychainLookup>;
    /// Create a *new* item. Must never overwrite an existing one.
    fn create(&self, service: &str, value: &str) -> CoreResult<()>;
}

/// `errSecItemNotFound` exit status of `security find-generic-password`.
pub const SECURITY_ITEM_NOT_FOUND: i32 = 44;

/// Map a `security find-generic-password` exit status + stdout to a lookup.
pub fn interpret_security_lookup(code: Option<i32>, stdout: &[u8]) -> CoreResult<KeychainLookup> {
    match code {
        Some(0) => {
            let v = String::from_utf8_lossy(stdout).trim().to_string();
            if v.is_empty() {
                Err(CoreError::Vault(
                    "keychain returned an empty master key; refusing to continue".into(),
                ))
            } else {
                Ok(KeychainLookup::Found(v))
            }
        }
        Some(SECURITY_ITEM_NOT_FOUND) => Ok(KeychainLookup::NotFound),
        Some(c) => Err(CoreError::Vault(format!(
            "keychain lookup failed (security exit {c}); the keychain may be locked. \
             Refusing to generate a replacement master key"
        ))),
        None => Err(CoreError::Vault(
            "keychain lookup was terminated by a signal; refusing to continue".into(),
        )),
    }
}

/// macOS Keychain via `/usr/bin/security`.
pub struct SystemKeychain;

impl KeychainHook for SystemKeychain {
    fn get(&self, service: &str) -> CoreResult<KeychainLookup> {
        if !cfg!(target_os = "macos") {
            return Err(CoreError::Vault(
                "vault.use_keychain is only supported on macOS".into(),
            ));
        }
        let out = std::process::Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                service,
                "-a",
                "pill-router",
                "-w",
            ])
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|e| CoreError::Vault(format!("cannot run security: {e}")))?;
        interpret_security_lookup(out.status.code(), &out.stdout)
    }

    fn create(&self, service: &str, value: &str) -> CoreResult<()> {
        if !cfg!(target_os = "macos") {
            return Err(CoreError::Vault(
                "vault.use_keychain is only supported on macOS".into(),
            ));
        }
        // `security -i` reads the command from stdin so the key never sits on argv.
        // No `-U`: creating must never overwrite an existing item.
        use std::io::Write;
        let mut child = std::process::Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| CoreError::Vault(format!("cannot run security: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let cmd = format!("add-generic-password -s {service} -a pill-router -w {value}\n");
            stdin
                .write_all(cmd.as_bytes())
                .map_err(|e| CoreError::Vault(format!("keychain write failed: {e}")))?;
        }
        let status = child
            .wait()
            .map_err(|e| CoreError::Vault(format!("keychain write failed: {e}")))?;
        if !status.success() {
            return Err(CoreError::Vault(
                "keychain refused to store the new master key".into(),
            ));
        }
        // Read back so a silently failed `-i` command cannot leave us with an unsaved key.
        match self.get(service)? {
            KeychainLookup::Found(v) if v == value => Ok(()),
            _ => Err(CoreError::Vault(
                "keychain did not persist the new master key".into(),
            )),
        }
    }
}

impl MasterKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self {
            bytes: Zeroizing::new(bytes),
            source: KeySource::Provided,
        }
    }

    pub fn generate() -> Self {
        let key = Aes256Gcm::generate_key(OsRng);
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&key);
        Self::from_bytes(bytes)
    }

    pub fn source(&self) -> &KeySource {
        &self.source
    }

    /// Decode a base64 (standard or url-safe) or hex encoded 32-byte key.
    pub fn decode(encoded: &str) -> CoreResult<[u8; 32]> {
        let s = encoded.trim();
        let candidates = [
            hex::decode(s).ok(),
            base64::engine::general_purpose::STANDARD.decode(s).ok(),
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(s)
                .ok(),
            base64::engine::general_purpose::URL_SAFE.decode(s).ok(),
        ];
        for bytes in candidates.into_iter().flatten() {
            if bytes.len() == 32 {
                let mut out = [0u8; 32];
                out.copy_from_slice(&bytes);
                return Ok(out);
            }
        }
        Err(CoreError::Vault(
            "master key must be 32 bytes encoded as base64 or hex".into(),
        ))
    }

    fn encode(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(*self.bytes)
    }

    /// Load the master key following the documented precedence.
    pub fn load(
        data_dir: &Path,
        env_value: Option<String>,
        keychain: Option<&dyn KeychainHook>,
    ) -> CoreResult<Self> {
        if let Some(v) = env_value.filter(|v| !v.trim().is_empty()) {
            let bytes = Self::decode(&v)?;
            return Ok(Self {
                bytes: Zeroizing::new(bytes),
                source: KeySource::Env,
            });
        }
        if let Some(kc) = keychain {
            return match kc.get(KEYCHAIN_SERVICE)? {
                KeychainLookup::Found(v) => {
                    let bytes = Self::decode(&v)?;
                    Ok(Self {
                        bytes: Zeroizing::new(bytes),
                        source: KeySource::Keychain,
                    })
                }
                KeychainLookup::NotFound => {
                    let fresh = Self::generate();
                    kc.create(KEYCHAIN_SERVICE, &fresh.encode())?;
                    Ok(Self {
                        source: KeySource::Keychain,
                        ..fresh
                    })
                }
            };
        }
        Self::load_or_create_keyfile(&data_dir.join("master.key"))
    }

    /// Convenience: env var from the process environment, keychain only if enabled.
    pub fn load_default(data_dir: &Path, use_keychain: bool) -> CoreResult<Self> {
        let env = std::env::var(MASTER_KEY_ENV).ok();
        let kc = SystemKeychain;
        Self::load(
            data_dir,
            env,
            if use_keychain {
                Some(&kc as &dyn KeychainHook)
            } else {
                None
            },
        )
    }

    fn load_or_create_keyfile(path: &Path) -> CoreResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::read_to_string(path) {
            Ok(text) => {
                check_keyfile_permissions(path)?;
                let bytes = Self::decode(&text)?;
                Ok(Self {
                    bytes: Zeroizing::new(bytes),
                    source: KeySource::Keyfile(path.to_path_buf()),
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let fresh = Self::generate();
                write_new_private_file(path, fresh.encode().as_bytes())?;
                Ok(Self {
                    source: KeySource::Keyfile(path.to_path_buf()),
                    ..fresh
                })
            }
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(unix)]
fn write_new_private_file(path: &Path, contents: &[u8]) -> CoreResult<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(contents)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn write_new_private_file(path: &Path, contents: &[u8]) -> CoreResult<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(contents)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(unix)]
fn check_keyfile_permissions(path: &Path) -> CoreResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(CoreError::Vault(format!(
            "master keyfile {} must be 0600 (found {mode:o})",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_keyfile_permissions(_path: &Path) -> CoreResult<()> {
    Ok(())
}

/// File (in the private dir) holding the sealed master-key canary.
pub const CANARY_FILE: &str = "vault.canary";
const CANARY_ID: &str = "vault";
const CANARY_TEXT: &str = "pill-router vault canary v1";

/// Seals and opens secrets with the master key.
pub struct Vault {
    cipher: Aes256Gcm,
    source: KeySource,
    /// `HMAC-SHA256(master key, DIAGNOSTIC_KEY_LABEL)`: keys diagnostic
    /// digests so they cannot be brute-forced or linked across installs.
    diag_key: Zeroizing<[u8; 32]>,
}

/// Streaming keyed digest for diagnostics (see [`Vault::diagnostic_hasher`]).
///
/// Every part is framed by its big-endian `u64` length, so adjacent parts
/// can never be re-split into a colliding sequence. `Clone` snapshots the
/// running state, which lets one pass over a body read a digest after every
/// part. The key never leaves this type.
#[derive(Clone)]
pub struct DiagnosticHasher {
    mac: HmacSha256,
}

impl fmt::Debug for DiagnosticHasher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DiagnosticHasher(..)")
    }
}

impl DiagnosticHasher {
    /// Absorb one length-framed part.
    pub fn update_part(&mut self, bytes: &[u8]) {
        self.mac.update(&(bytes.len() as u64).to_be_bytes());
        self.mac.update(bytes);
    }

    /// Digest of everything absorbed so far; the hasher keeps running.
    pub fn finalize_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(&self.mac.clone().finalize().into_bytes());
        out
    }

    /// Lowercase hex of the first `n_bytes` (at most 32) of [`Self::finalize_bytes`].
    pub fn finalize_prefix_hex(&self, n_bytes: usize) -> String {
        hex::encode(&self.finalize_bytes()[..n_bytes.min(32)])
    }
}

impl fmt::Debug for Vault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vault")
            .field("source", &self.source)
            .finish()
    }
}

impl Vault {
    pub fn new(key: MasterKey) -> Self {
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key.bytes[..]));
        Self {
            cipher,
            source: key.source.clone(),
            diag_key: derive_diagnostic_key(&key.bytes[..]),
        }
    }

    /// A streaming keyed digest for `domain` (see [`DiagnosticHasher`]).
    /// The domain is absorbed first, NUL-terminated, so digests of
    /// different domains never collide.
    pub fn diagnostic_hasher(&self, domain: &str) -> DiagnosticHasher {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.diag_key[..])
            .expect("HMAC accepts any key length");
        mac.update(domain.as_bytes());
        mac.update(&[0]);
        DiagnosticHasher { mac }
    }

    /// Keyed, domain-separated digest of length-framed `parts`:
    /// `HMAC(diag_key, domain || 0x00 || len(p1) || p1 || ...)`.
    pub fn diagnostic_hmac(&self, domain: &str, parts: &[&[u8]]) -> [u8; 32] {
        let mut h = self.diagnostic_hasher(domain);
        for p in parts {
            h.update_part(p);
        }
        h.finalize_bytes()
    }

    pub fn key_source(&self) -> &KeySource {
        &self.source
    }

    /// Check the master key against `<private_dir>/vault.canary`, sealing a
    /// fresh canary on first use. A canary that does not open means the key
    /// source changed (new keychain item, lost keyfile, different env var):
    /// fail closed instead of running with a key that cannot read the vault.
    pub fn verify_canary(&self, private_dir: &Path) -> CoreResult<()> {
        let path = private_dir.join(CANARY_FILE);
        match std::fs::read(&path) {
            Ok(blob) => {
                let ok = self
                    .open(CANARY_ID, SecretKind::Canary, &blob)
                    .is_ok_and(|s| s.expose() == CANARY_TEXT);
                if ok {
                    Ok(())
                } else {
                    Err(CoreError::Vault(format!(
                        "the master key does not match this data directory ({} did not decrypt; key source: {:?}). \
                         Restore the original master key (env var, keychain item or keyfile) instead of starting with a new one",
                        path.display(),
                        self.source
                    )))
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(private_dir)?;
                let blob = self.seal(
                    CANARY_ID,
                    SecretKind::Canary,
                    &SecretString::new(CANARY_TEXT),
                )?;
                write_new_private_file(&path, &blob)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn aad(record_id: &str, kind: SecretKind) -> Vec<u8> {
        format!("pill-router:v1:{}:{}", kind.as_str(), record_id).into_bytes()
    }

    /// Encrypt `secret` for `(record_id, kind)`. Output: `PRV1 || nonce || ciphertext+tag`.
    pub fn seal(
        &self,
        record_id: &str,
        kind: SecretKind,
        secret: &SecretString,
    ) -> CoreResult<Vec<u8>> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let aad = Self::aad(record_id, kind);
        let ct = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: secret.expose().as_bytes(),
                    aad: &aad,
                },
            )
            .map_err(|_| CoreError::Vault("encryption failed".into()))?;
        let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ct.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Decrypt a blob sealed for exactly `(record_id, kind)`.
    pub fn open(&self, record_id: &str, kind: SecretKind, blob: &[u8]) -> CoreResult<SecretString> {
        if blob.len() < MAGIC.len() + NONCE_LEN + 16 || &blob[..MAGIC.len()] != MAGIC {
            return Err(CoreError::Vault("malformed sealed secret".into()));
        }
        let nonce = Nonce::from_slice(&blob[MAGIC.len()..MAGIC.len() + NONCE_LEN]);
        let aad = Self::aad(record_id, kind);
        let pt = Zeroizing::new(
            self.cipher
                .decrypt(
                    nonce,
                    Payload {
                        msg: &blob[MAGIC.len() + NONCE_LEN..],
                        aad: &aad,
                    },
                )
                .map_err(|_| {
                    CoreError::Vault("authentication failed (tampered or wrong binding)".into())
                })?,
        );
        let s = std::str::from_utf8(&pt)
            .map_err(|_| CoreError::Vault("sealed secret is not utf-8".into()))?;
        Ok(SecretString::new(s))
    }
}

/// The diagnostic subkey: `HMAC-SHA256(master, DIAGNOSTIC_KEY_LABEL)`.
fn derive_diagnostic_key(master: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(master).expect("HMAC accepts any key length");
    mac.update(DIAGNOSTIC_KEY_LABEL);
    let mut digest = mac.finalize().into_bytes();
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&digest);
    zeroize::Zeroize::zeroize(digest.as_mut_slice());
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_hmac_is_keyed_domain_separated_and_framed() {
        let k = MasterKey::generate();
        let bytes = *k.bytes;
        let a = Vault::new(k);
        let a2 = Vault::new(MasterKey::from_bytes(bytes));
        let parts: &[&[u8]] = &[b"http_oauth", b"acct:x"];
        // Deterministic for the same master key.
        assert_eq!(
            a.diagnostic_hmac("cache_cohort:v1", parts),
            a2.diagnostic_hmac("cache_cohort:v1", parts)
        );
        // Distinct across domains and master keys.
        assert_ne!(
            a.diagnostic_hmac("cache_cohort:v1", parts),
            a.diagnostic_hmac("prefix:v1", parts)
        );
        let other = Vault::new(MasterKey::generate());
        assert_ne!(
            a.diagnostic_hmac("cache_cohort:v1", parts),
            other.diagnostic_hmac("cache_cohort:v1", parts)
        );
        // Length framing: moving a byte across a part boundary changes it.
        assert_ne!(
            a.diagnostic_hmac("d", &[b"ab", b"c"]),
            a.diagnostic_hmac("d", &[b"a", b"bc"])
        );
        assert_ne!(
            a.diagnostic_hmac("d", &[b"abc"]),
            a.diagnostic_hmac("d", &[b"ab", b"c"])
        );
        // The domain cannot bleed into the first part.
        assert_ne!(
            a.diagnostic_hmac("ab", &[b"c"]),
            a.diagnostic_hmac("a", &[b"bc"])
        );
        // Not the raw master key's HMAC: the subkey is derived.
        let raw = {
            let mut m = <HmacSha256 as Mac>::new_from_slice(&bytes).unwrap();
            m.update(b"d");
            m.update(&[0]);
            m.update(&1u64.to_be_bytes());
            m.update(b"x");
            m.finalize().into_bytes()
        };
        assert_ne!(&a.diagnostic_hmac("d", &[b"x"])[..], &raw[..]);
    }

    #[test]
    fn diagnostic_hasher_snapshots_match_one_shot_digests() {
        let v = Vault::new(MasterKey::generate());
        let mut h = v.diagnostic_hasher("breakpoint:v1");
        h.update_part(b"one");
        let mid = h.clone();
        h.update_part(b"two");
        assert_eq!(
            mid.finalize_bytes(),
            v.diagnostic_hmac("breakpoint:v1", &[b"one"])
        );
        assert_eq!(
            h.finalize_bytes(),
            v.diagnostic_hmac("breakpoint:v1", &[b"one", b"two"])
        );
        // Finalizing does not consume or disturb the running state.
        assert_eq!(h.finalize_bytes(), h.finalize_bytes());
        assert_eq!(h.finalize_prefix_hex(6).len(), 12);
        assert_eq!(h.finalize_prefix_hex(99).len(), 64);
        assert_eq!(format!("{h:?}"), "DiagnosticHasher(..)");
    }

    fn vault() -> Vault {
        Vault::new(MasterKey::generate())
    }

    #[test]
    fn canary_seals_once_and_fails_closed_on_key_drift() {
        let d = tempfile::tempdir().unwrap();
        let k = MasterKey::generate();
        let bytes = *k.bytes;
        Vault::new(k).verify_canary(d.path()).unwrap();
        assert!(d.path().join(CANARY_FILE).exists());
        // Same key: still fine.
        Vault::new(MasterKey::from_bytes(bytes))
            .verify_canary(d.path())
            .unwrap();
        // A different key (e.g. a regenerated keychain item) fails closed.
        let err = Vault::new(MasterKey::generate())
            .verify_canary(d.path())
            .unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
    }

    #[test]
    fn roundtrip() {
        let v = vault();
        let s = SecretString::new("oauth-refresh-token-abc");
        let blob = v.seal("acct-1", SecretKind::AccountCredential, &s).unwrap();
        assert!(!blob.windows(5).any(|w| w == b"oauth"));
        let back = v
            .open("acct-1", SecretKind::AccountCredential, &blob)
            .unwrap();
        assert_eq!(back.expose(), "oauth-refresh-token-abc");
    }

    #[test]
    fn nonces_are_unique() {
        let v = vault();
        let s = SecretString::new("same");
        let a = v.seal("r", SecretKind::ApiProviderKey, &s).unwrap();
        let b = v.seal("r", SecretKind::ApiProviderKey, &s).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn aad_binding_rejects_wrong_record_or_kind() {
        let v = vault();
        let blob = v
            .seal("acct-1", SecretKind::AccountCredential, &"tok".into())
            .unwrap();
        assert!(
            v.open("acct-2", SecretKind::AccountCredential, &blob)
                .is_err()
        );
        assert!(v.open("acct-1", SecretKind::ApiProviderKey, &blob).is_err());
    }

    #[test]
    fn tampered_ciphertext_rejected() {
        let v = vault();
        let mut blob = v
            .seal("acct-1", SecretKind::AccountCredential, &"tok".into())
            .unwrap();
        let last = blob.len() - 1;
        blob[last] ^= 0x01;
        assert!(
            v.open("acct-1", SecretKind::AccountCredential, &blob)
                .is_err()
        );
        let mut blob2 = v
            .seal("acct-1", SecretKind::AccountCredential, &"tok".into())
            .unwrap();
        blob2[6] ^= 0xff; // nonce byte
        assert!(
            v.open("acct-1", SecretKind::AccountCredential, &blob2)
                .is_err()
        );
    }

    #[test]
    fn wrong_key_rejected() {
        let a = vault();
        let b = vault();
        let blob = a
            .seal("x", SecretKind::ApiProviderKey, &"k".into())
            .unwrap();
        assert!(b.open("x", SecretKind::ApiProviderKey, &blob).is_err());
    }

    #[test]
    fn env_key_hex_and_base64() {
        let dir = tempfile::tempdir().unwrap();
        let raw = [7u8; 32];
        let hex_key = hex::encode(raw);
        let k = MasterKey::load(dir.path(), Some(hex_key), None).unwrap();
        assert_eq!(k.source(), &KeySource::Env);
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        let k2 = MasterKey::load(dir.path(), Some(b64), None).unwrap();
        let v1 = Vault::new(k);
        let v2 = Vault::new(k2);
        let blob = v1
            .seal("r", SecretKind::ApiProviderKey, &"z".into())
            .unwrap();
        assert_eq!(
            v2.open("r", SecretKind::ApiProviderKey, &blob)
                .unwrap()
                .expose(),
            "z"
        );
        assert!(MasterKey::load(dir.path(), Some("short".into()), None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn keyfile_created_0600_and_reused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let k1 = MasterKey::load(dir.path(), None, None).unwrap();
        let path = dir.path().join("master.key");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let blob = Vault::new(k1)
            .seal("r", SecretKind::AccountCredential, &"persisted".into())
            .unwrap();
        let k2 = MasterKey::load(dir.path(), None, None).unwrap();
        assert!(matches!(k2.source(), KeySource::Keyfile(_)));
        assert_eq!(
            Vault::new(k2)
                .open("r", SecretKind::AccountCredential, &blob)
                .unwrap()
                .expose(),
            "persisted"
        );
        // loosened permissions are refused
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(MasterKey::load(dir.path(), None, None).is_err());
    }

    #[test]
    fn keychain_hook_used_when_enabled() {
        struct Fake(parking_lot::Mutex<Option<String>>);
        impl KeychainHook for Fake {
            fn get(&self, _s: &str) -> CoreResult<KeychainLookup> {
                Ok(match self.0.lock().clone() {
                    Some(v) => KeychainLookup::Found(v),
                    None => KeychainLookup::NotFound,
                })
            }
            fn create(&self, _s: &str, v: &str) -> CoreResult<()> {
                let mut g = self.0.lock();
                if g.is_some() {
                    return Err(CoreError::Vault("exists".into()));
                }
                *g = Some(v.to_string());
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let kc = Fake(parking_lot::Mutex::new(None));
        let k1 = MasterKey::load(dir.path(), None, Some(&kc)).unwrap();
        assert_eq!(k1.source(), &KeySource::Keychain);
        assert!(!dir.path().join("master.key").exists());
        let blob = Vault::new(k1)
            .seal("r", SecretKind::ApiProviderKey, &"q".into())
            .unwrap();
        let k2 = MasterKey::load(dir.path(), None, Some(&kc)).unwrap();
        assert_eq!(
            Vault::new(k2)
                .open("r", SecretKind::ApiProviderKey, &blob)
                .unwrap()
                .expose(),
            "q"
        );
        assert!(format!("{:?}", MasterKey::generate()).contains(crate::secret::REDACTED));
    }

    #[test]
    fn keychain_lookup_only_44_means_not_found() {
        assert_eq!(
            interpret_security_lookup(Some(44), b"").unwrap(),
            KeychainLookup::NotFound
        );
        assert_eq!(
            interpret_security_lookup(Some(0), b"abc\n").unwrap(),
            KeychainLookup::Found("abc".into())
        );
        // 36 = errSecInteractionNotAllowed / locked keychain, 51 = user cancelled.
        for code in [Some(1), Some(36), Some(51), Some(128), None] {
            assert!(interpret_security_lookup(code, b"").is_err(), "{code:?}");
        }
        assert!(interpret_security_lookup(Some(0), b"  ").is_err());
    }

    #[test]
    fn locked_keychain_fails_closed_without_keyfile_fallback() {
        struct Locked(parking_lot::Mutex<u32>);
        impl KeychainHook for Locked {
            fn get(&self, _s: &str) -> CoreResult<KeychainLookup> {
                interpret_security_lookup(Some(36), b"")
            }
            fn create(&self, _s: &str, _v: &str) -> CoreResult<()> {
                *self.0.lock() += 1;
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let kc = Locked(parking_lot::Mutex::new(0));
        assert!(MasterKey::load(dir.path(), None, Some(&kc)).is_err());
        assert_eq!(
            *kc.0.lock(),
            0,
            "must not create/overwrite on a locked keychain"
        );
        assert!(
            !dir.path().join("master.key").exists(),
            "no silent keyfile fallback"
        );
    }
}
