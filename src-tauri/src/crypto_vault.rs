// Crown Browser — Hardware-Backed Hybrid Local Vault (Zero-Knowledge Engine)
// Implements AES-256-GCM authenticated encryption, hardware master key extraction, and Zeroize memory hygiene.
use ring::aead::{
    Aad, BoundKey, Nonce, NonceSequence, OpeningKey, SealingKey, UnboundKey, AES_256_GCM,
    NONCE_LEN,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use zeroize::Zeroize;

const VAULT_AAD: &[u8] = b"crown-vault-v1";
#[cfg(target_os = "windows")]
const DPAPI_KEY_PREFIX: &str = "CROWN-DPAPI-V1:";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const KEYRING_SERVICE: &str = "com.crown.browser";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const KEYRING_SENTINEL: &str = "CROWN-KEYRING-V1";

pub fn keyring_account_for_dir(crown_dir: &Path) -> String {
    let resolved = fs::canonicalize(crown_dir).unwrap_or_else(|_| crown_dir.to_path_buf());
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        resolved.to_string_lossy().as_bytes(),
    );
    format!("vault-master-key-{}", hex::encode(&digest.as_ref()[..8]))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn keyring_store_key(account: &str, raw_key: &[u8]) -> Result<(), String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, account).map_err(|e| e.to_string())?;
    let mut hex_key = hex::encode(raw_key);
    let res = entry.set_password(&hex_key).map_err(|e| e.to_string());
    hex_key.zeroize();
    res
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn keyring_load_key(account: &str) -> Result<Vec<u8>, String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, account).map_err(|e| e.to_string())?;
    let mut hex_key = entry.get_password().map_err(|e| e.to_string())?;
    let res = hex::decode(hex_key.trim()).map_err(|e| e.to_string());
    hex_key.zeroize();
    let key = res?;
    if key.len() == 32 {
        Ok(key)
    } else {
        Err("Invalid OS keyring master key length".to_string())
    }
}

#[cfg(target_os = "windows")]
fn dpapi_protect(raw_key: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let mut in_blob = CRYPT_INTEGER_BLOB {
        cbData: raw_key.len() as u32,
        pbData: raw_key.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &mut in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| format!("DPAPI protect failed: {}", e))?;
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let protected = slice.to_vec();
        let _ = LocalFree(Some(HLOCAL(out_blob.pbData as *mut _)));
        Ok(protected)
    }
}

#[cfg(target_os = "windows")]
fn dpapi_unprotect(protected: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let mut in_blob = CRYPT_INTEGER_BLOB {
        cbData: protected.len() as u32,
        pbData: protected.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &mut in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| format!("DPAPI unprotect failed: {}", e))?;
        let out_slice =
            std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
        let key = out_slice.to_vec();
        out_slice.zeroize();
        let _ = LocalFree(Some(HLOCAL(out_blob.pbData as *mut _)));
        Ok(key)
    }
}

struct SingleNonce(Option<Nonce>);

fn atomic_write_restricted(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let rng = SystemRandom::new();
    let mut suffix = [0u8; 8];
    let _ = rng.fill(&mut suffix);
    let tmp_name = format!(
        "{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("vault"),
        hex::encode(suffix)
    );
    let tmp_path = path.with_file_name(tmp_name);
    if tmp_path.symlink_metadata().is_ok() {
        let _ = fs::remove_file(&tmp_path);
    }
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).map_err(|e| e.to_string())?;
        file.write_all(data).map_err(|e| e.to_string())?;
        file.flush().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        e.to_string()
    })
}

impl NonceSequence for SingleNonce {
    fn advance(&mut self) -> Result<Nonce, ring::error::Unspecified> {
        self.0.take().ok_or(ring::error::Unspecified)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct VaultCredential {
    pub id: String,
    pub origin: String,
    pub username: String,
    pub secret: String,
    pub created_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct VaultCredentialSummary {
    pub id: String,
    pub origin: String,
    pub username: String,
    pub created_at: u64,
}

impl Zeroize for VaultCredential {
    fn zeroize(&mut self) {
        self.secret.zeroize();
        self.username.zeroize();
    }
}

impl Drop for VaultCredential {
    fn drop(&mut self) {
        self.zeroize();
    }
}

pub fn normalize_vault_origin(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err("Origin URL is required".to_string());
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{}", trimmed)
    };
    let parsed = url::Url::parse(&with_scheme).map_err(|_| "Invalid website URL".to_string())?;
    let scheme = parsed.scheme().to_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err("Only http(s) origins are allowed in Crown Vault".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Credential-embedded URLs are not allowed".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "Missing host in origin URL".to_string())?
        .trim_end_matches('.')
        .to_lowercase();
    if host.is_empty() {
        return Err("Missing host in origin URL".to_string());
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    match parsed.port() {
        Some(p) if p != default_port => Ok(format!("{}://{}:{}", scheme, host, p)),
        _ => Ok(format!("{}://{}", scheme, host)),
    }
}

pub fn normalize_https_origin(raw: &str) -> Result<String, String> {
    let norm = normalize_vault_origin(raw)?;
    if !norm.starts_with("https://") {
        return Err("Automatic password capture and autofill require HTTPS".to_string());
    }
    Ok(norm)
}

pub struct PendingCredential {
    pub origin: String,
    pub username: String,
    pub secret: String,
    pub window_label: String,
    pub profile_id: String,
    pub created_at: std::time::Instant,
}

impl Drop for PendingCredential {
    fn drop(&mut self) {
        self.secret.zeroize();
        self.username.zeroize();
    }
}

pub struct PendingCredentialStore {
    entries: Mutex<std::collections::HashMap<String, PendingCredential>>,
}

impl Default for PendingCredentialStore {
    fn default() -> Self {
        Self {
            entries: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl PendingCredentialStore {
    const TTL: std::time::Duration = std::time::Duration::from_secs(90);
    const MAX_ENTRIES: usize = 8;

    fn prune_locked(map: &mut std::collections::HashMap<String, PendingCredential>) {
        let now = std::time::Instant::now();
        map.retain(|_, v| now.saturating_duration_since(v.created_at) < Self::TTL);
    }

    pub fn store(
        &self,
        origin: String,
        username: String,
        secret: String,
        window_label: String,
        profile_id: String,
    ) -> Result<String, String> {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        Self::prune_locked(&mut map);
        while map.len() >= Self::MAX_ENTRIES {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            } else {
                break;
            }
        }
        let rng = SystemRandom::new();
        let mut id_bytes = [0u8; 16];
        rng.fill(&mut id_bytes)
            .map_err(|_| "RNG failure".to_string())?;
        let pending_id = hex::encode(id_bytes);
        map.insert(
            pending_id.clone(),
            PendingCredential {
                origin,
                username,
                secret,
                window_label,
                profile_id,
                created_at: std::time::Instant::now(),
            },
        );
        Ok(pending_id)
    }

    pub fn peek_origin_and_user(
        &self,
        pending_id: &str,
        window_label: &str,
        profile_id: &str,
    ) -> Option<(String, String)> {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        Self::prune_locked(&mut map);
        map.get(pending_id)
            .filter(|p| p.window_label == window_label && p.profile_id == profile_id)
            .map(|p| (p.origin.clone(), p.username.clone()))
    }

    pub fn take_scoped(
        &self,
        pending_id: &str,
        window_label: &str,
        profile_id: &str,
    ) -> Option<PendingCredential> {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        Self::prune_locked(&mut map);
        let matches = map
            .get(pending_id)
            .map(|p| p.window_label == window_label && p.profile_id == profile_id)
            .unwrap_or(false);
        if matches {
            map.remove(pending_id)
        } else {
            None
        }
    }

    pub fn dismiss_scoped(&self, pending_id: &str, window_label: &str) {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        Self::prune_locked(&mut map);
        if map
            .get(pending_id)
            .map(|p| p.window_label == window_label)
            .unwrap_or(false)
        {
            map.remove(pending_id);
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct EncryptedVaultPackage {
    pub nonce_hex: String,
    pub ciphertext_hex: String,
    pub security_level: String,
    pub version: u32,
}

pub struct SystemVault {
    pub security_level: Mutex<String>, // "HARDWARE_ONLY" | "HARDWARE_WITH_BIOMETRIC"
    file_lock: Mutex<()>,
    crown_dir: PathBuf,
    vault_file: PathBuf,
    key_file: PathBuf,
}

pub fn sanitize_vault_profile_id(raw: Option<&str>) -> Result<String, String> {
    let trimmed = raw.unwrap_or("default").trim();
    if trimmed.is_empty() || trimmed == "default" {
        return Ok("default".to_string());
    }
    if trimmed.len() > 64
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err("Invalid profile identifier".to_string());
    }
    Ok(trimmed.to_string())
}

impl SystemVault {
    pub fn new(base_dir: &Path) -> Self {
        let crown_dir = base_dir.join("Crown");
        let _ = fs::create_dir_all(&crown_dir);
        let vault_file = crown_dir.join("vault.enc");
        let key_file = crown_dir.join(".master_hardware_key");

        let mut initial_level = "HARDWARE_ONLY".to_string();
        if vault_file.exists() {
            if let Ok(mut f) = File::open(&vault_file) {
                let mut content = String::new();
                if f.read_to_string(&mut content).is_ok() {
                    if let Ok(pkg) = serde_json::from_str::<EncryptedVaultPackage>(&content) {
                        if !pkg.security_level.is_empty() {
                            initial_level = pkg.security_level;
                        }
                    }
                }
            }
        }

        Self {
            security_level: Mutex::new(initial_level),
            file_lock: Mutex::new(()),
            crown_dir,
            vault_file,
            key_file,
        }
    }

    fn vault_file_for_profile(&self, profile_id: Option<&str>) -> Result<PathBuf, String> {
        let safe_id = sanitize_vault_profile_id(profile_id)?;
        if safe_id == "default" {
            return Ok(self.vault_file.clone());
        }
        let dir = self.crown_dir.join("vaults").join(&safe_id);
        let _ = fs::create_dir_all(&dir);
        Ok(dir.join("vault.enc"))
    }

    // Hardware Master Key extraction
    // Binds key state to OS-protected storage (Windows DPAPI) with stack zeroization
    pub fn fetch_hardware_master_key(&self) -> Result<Vec<u8>, String> {
        if self.key_file.exists() {
            let mut file = File::open(&self.key_file).map_err(|e| e.to_string())?;
            let mut buf = String::new();
            file.read_to_string(&mut buf).map_err(|e| e.to_string())?;
            let trimmed = buf.trim();

            #[cfg(target_os = "windows")]
            if let Some(hex_cipher) = trimmed.strip_prefix(DPAPI_KEY_PREFIX) {
                let mut protected = hex::decode(hex_cipher).map_err(|e| e.to_string())?;
                buf.zeroize();
                let res = dpapi_unprotect(&protected);
                protected.zeroize();
                let key = res?;
                if key.len() == 32 {
                    return Ok(key);
                }
                return Err("Invalid DPAPI master key length".to_string());
            }

            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if trimmed == KEYRING_SENTINEL {
                buf.zeroize();
                let account = keyring_account_for_dir(&self.crown_dir);
                return keyring_load_key(&account);
            }

            // Legacy un-wrapped 64-char hex key (or non-Windows 0o600 key)
            let decoded = hex::decode(trimmed);
            buf.zeroize();
            if let Ok(mut key) = decoded {
                if key.len() == 32 {
                    #[cfg(target_os = "windows")]
                    {
                        if let Ok(mut protected) = dpapi_protect(&key) {
                            let mut payload = format!("{}{}", DPAPI_KEY_PREFIX, hex::encode(&protected));
                            let _ = atomic_write_restricted(&self.key_file, payload.as_bytes());
                            payload.zeroize();
                            protected.zeroize();
                        }
                    }
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    {
                        let account = keyring_account_for_dir(&self.crown_dir);
                        if keyring_store_key(&account, &key).is_ok() {
                            let _ = atomic_write_restricted(&self.key_file, KEYRING_SENTINEL.as_bytes());
                        }
                    }
                    return Ok(key);
                }
                key.zeroize();
            }
        }

        // Initialize high-entropy hardware random key
        let rng = SystemRandom::new();
        let mut raw_key = vec![0u8; 32];
        rng.fill(&mut raw_key).map_err(|_| "Hardware RNG failure".to_string())?;

        #[cfg(target_os = "windows")]
        {
            let mut protected = dpapi_protect(&raw_key)?;
            let mut payload = format!("{}{}", DPAPI_KEY_PREFIX, hex::encode(&protected));
            let write_res = atomic_write_restricted(&self.key_file, payload.as_bytes());
            payload.zeroize();
            protected.zeroize();
            write_res?;
            return Ok(raw_key);
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let account = keyring_account_for_dir(&self.crown_dir);
            if keyring_store_key(&account, &raw_key).is_ok() {
                if atomic_write_restricted(&self.key_file, KEYRING_SENTINEL.as_bytes()).is_ok() {
                    return Ok(raw_key);
                }
            }
            let mut hex_encoded = hex::encode(&raw_key);
            let write_res = atomic_write_restricted(&self.key_file, hex_encoded.as_bytes());
            hex_encoded.zeroize();
            write_res?;
            return Ok(raw_key);
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let mut hex_encoded = hex::encode(&raw_key);
            let write_res = atomic_write_restricted(&self.key_file, hex_encoded.as_bytes());
            hex_encoded.zeroize();
            write_res?;
            Ok(raw_key)
        }
    }

    pub fn set_security_level(&self, level: &str) {
        let clean = if level == "HARDWARE_WITH_BIOMETRIC" {
            "HARDWARE_WITH_BIOMETRIC"
        } else {
            "HARDWARE_ONLY"
        };
        if let Ok(mut l) = self.security_level.lock() {
            *l = clean.to_string();
        }
        // Persist level with existing credentials
        if let Ok(entries) = self.get_entries() {
            let _ = self.save_all_entries(&entries);
        }
    }

    pub fn get_security_level(&self) -> String {
        self.security_level
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    // AES-256-GCM Encrypted storage read (profile-isolated)
    pub fn get_entries(&self) -> Result<Vec<VaultCredential>, String> {
        self.get_entries_for_profile(None)
    }

    pub fn get_entries_for_profile(
        &self,
        profile_id: Option<&str>,
    ) -> Result<Vec<VaultCredential>, String> {
        let safe_id = sanitize_vault_profile_id(profile_id)?;
        let target_file = self.vault_file_for_profile(Some(&safe_id))?;
        if !target_file.exists() {
            return Ok(Vec::new());
        }

        let mut file = File::open(&target_file).map_err(|e| e.to_string())?;
        let mut pkg_str = String::new();
        file.read_to_string(&mut pkg_str).map_err(|e| e.to_string())?;

        let pkg: EncryptedVaultPackage =
            serde_json::from_str(&pkg_str).map_err(|e| e.to_string())?;

        let nonce_bytes = hex::decode(&pkg.nonce_hex).map_err(|e| e.to_string())?;
        if nonce_bytes.len() != NONCE_LEN {
            return Err("Invalid nonce length in vault".to_string());
        }
        let mut nonce_arr = [0u8; NONCE_LEN];
        nonce_arr.copy_from_slice(&nonce_bytes);

        let mut key_bytes = self.fetch_hardware_master_key()?;
        let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
            .map_err(|_| "AES-256-GCM key init failure".to_string())?;
        key_bytes.zeroize();

        let nonce = Nonce::assume_unique_for_key(nonce_arr);
        let mut opening_key = OpeningKey::new(unbound, SingleNonce(Some(nonce)));

        let mut in_out = hex::decode(&pkg.ciphertext_hex).map_err(|e| e.to_string())?;
        let v3_aad_str = format!("crown-vault-v3:{}:{}", safe_id, pkg.security_level);
        let aad = if pkg.version >= 3 {
            Aad::from(v3_aad_str.as_bytes())
        } else if pkg.version >= 2 {
            Aad::from(VAULT_AAD)
        } else {
            Aad::from(&[][..])
        };
        let decrypted = opening_key
            .open_in_place(aad, &mut in_out)
            .map_err(|_| "Vault authentication verification failed (tampered data)".to_string())?;

        let parse_res: Result<Vec<VaultCredential>, String> =
            serde_json::from_slice(decrypted).map_err(|e| e.to_string());

        // Zero out plaintext buffer even on parse failures
        in_out.zeroize();
        parse_res
    }

    pub fn save_entry(&self, entry: VaultCredential) -> Result<(), String> {
        self.save_entry_for_profile(None, entry)
    }

    pub fn save_entry_for_profile(
        &self,
        profile_id: Option<&str>,
        mut entry: VaultCredential,
    ) -> Result<(), String> {
        let _guard = self.file_lock.lock().unwrap_or_else(|p| p.into_inner());
        let safe_id = sanitize_vault_profile_id(profile_id)?;
        let target_file = self.vault_file_for_profile(Some(&safe_id))?;
        entry.origin = normalize_vault_origin(&entry.origin)?;
        entry.username = entry.username.trim().to_string();
        if entry.secret.is_empty() {
            return Err("Password secret cannot be empty".to_string());
        }
        // Fail closed on decryption/tamper errors so transient keyring issues never wipe the vault
        let mut entries = if target_file.exists() {
            self.get_entries_for_profile(Some(&safe_id))?
        } else {
            Vec::new()
        };
        let now_dur = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        if entry.id.is_empty() {
            let rng = SystemRandom::new();
            let mut rnd = [0u8; 8];
            let _ = rng.fill(&mut rnd);
            entry.id = format!("cred-{}-{}", now_dur.as_millis(), hex::encode(rnd));
        }
        if entry.created_at == 0 {
            entry.created_at = now_dur.as_secs();
        }
        entries.retain(|e| {
            let same_id = e.id == entry.id;
            let same_acct = normalize_vault_origin(&e.origin)
                .map(|o| o == entry.origin)
                .unwrap_or(false)
                && e.username.eq_ignore_ascii_case(&entry.username);
            !same_id && !same_acct
        });
        entries.push(entry);
        let res = self.save_all_entries_to_scoped(&target_file, &safe_id, &entries);
        for e in &mut entries {
            e.zeroize();
        }
        res
    }

    pub fn list_entries_for_profile(
        &self,
        profile_id: Option<&str>,
    ) -> Result<Vec<VaultCredentialSummary>, String> {
        let mut entries = self.get_entries_for_profile(profile_id)?;
        let summaries = entries
            .iter()
            .map(|e| VaultCredentialSummary {
                id: e.id.clone(),
                origin: normalize_vault_origin(&e.origin).unwrap_or_else(|_| e.origin.clone()),
                username: e.username.clone(),
                created_at: e.created_at,
            })
            .collect();
        for e in &mut entries {
            e.zeroize();
        }
        Ok(summaries)
    }

    pub fn get_entry_secret_for_profile(
        &self,
        profile_id: Option<&str>,
        id: &str,
    ) -> Result<VaultCredential, String> {
        let mut entries = self.get_entries_for_profile(profile_id)?;
        let mut found: Option<VaultCredential> = None;
        for e in &mut entries {
            if e.id == id && found.is_none() {
                found = Some(e.clone());
            }
            e.zeroize();
        }
        found.ok_or_else(|| "Credential not found in vault".to_string())
    }

    pub fn find_matching_summaries_for_origin(
        &self,
        profile_id: Option<&str>,
        raw_url: &str,
    ) -> Result<Vec<VaultCredentialSummary>, String> {
        let target_origin = match normalize_https_origin(raw_url) {
            Ok(o) => o,
            Err(_) => return Ok(Vec::new()),
        };
        let mut entries = self.get_entries_for_profile(profile_id)?;
        let mut matches = Vec::new();
        for e in &mut entries {
            if let Ok(entry_origin) = normalize_https_origin(&e.origin) {
                if entry_origin == target_origin {
                    matches.push(VaultCredentialSummary {
                        id: e.id.clone(),
                        origin: entry_origin,
                        username: e.username.clone(),
                        created_at: e.created_at,
                    });
                }
            }
            e.zeroize();
        }
        Ok(matches)
    }

    pub fn has_exact_credential(
        &self,
        profile_id: Option<&str>,
        origin: &str,
        username: &str,
        secret: &str,
    ) -> bool {
        let Ok(target_origin) = normalize_vault_origin(origin) else {
            return false;
        };
        let Ok(mut entries) = self.get_entries_for_profile(profile_id) else {
            return false;
        };
        let mut matched = false;
        for e in &mut entries {
            if !matched {
                let same_origin = normalize_vault_origin(&e.origin)
                    .map(|o| o == target_origin)
                    .unwrap_or(false);
                if same_origin
                    && e.username.eq_ignore_ascii_case(username.trim())
                    && e.secret.len() == secret.len()
                    && e.secret
                        .as_bytes()
                        .iter()
                        .zip(secret.as_bytes().iter())
                        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                        == 0
                {
                    matched = true;
                }
            }
            e.zeroize();
        }
        matched
    }

    pub fn find_existing_account_id(
        &self,
        profile_id: Option<&str>,
        origin: &str,
        username: &str,
    ) -> Option<String> {
        let target_origin = normalize_vault_origin(origin).ok()?;
        let mut entries = self.get_entries_for_profile(profile_id).ok()?;
        let mut found = None;
        for e in &mut entries {
            if found.is_none() {
                let same_origin = normalize_vault_origin(&e.origin)
                    .map(|o| o == target_origin)
                    .unwrap_or(false);
                if same_origin && e.username.eq_ignore_ascii_case(username.trim()) {
                    found = Some(e.id.clone());
                }
            }
            e.zeroize();
        }
        found
    }

    pub fn update_entry_for_profile(
        &self,
        profile_id: Option<&str>,
        id: &str,
        origin: &str,
        username: &str,
        new_secret: Option<&str>,
    ) -> Result<(), String> {
        let _guard = self.file_lock.lock().unwrap_or_else(|p| p.into_inner());
        let safe_id = sanitize_vault_profile_id(profile_id)?;
        let target_file = self.vault_file_for_profile(Some(&safe_id))?;
        let norm_origin = normalize_vault_origin(origin)?;
        let clean_user = username.trim().to_string();
        let mut entries = self.get_entries_for_profile(Some(&safe_id))?;
        let mut updated = false;
        for e in &mut entries {
            if e.id == id {
                e.origin = norm_origin.clone();
                e.username = clean_user.clone();
                if let Some(sec) = new_secret {
                    if !sec.is_empty() {
                        e.secret.zeroize();
                        e.secret = sec.to_string();
                    }
                }
                updated = true;
                break;
            }
        }
        if !updated {
            for e in &mut entries {
                e.zeroize();
            }
            return Err("Credential not found in vault".to_string());
        }
        let res = self.save_all_entries_to_scoped(&target_file, &safe_id, &entries);
        for e in &mut entries {
            e.zeroize();
        }
        res
    }

    pub fn delete_entry(&self, id: &str) -> Result<(), String> {
        self.delete_entry_for_profile(None, id)
    }

    pub fn delete_entry_for_profile(
        &self,
        profile_id: Option<&str>,
        id: &str,
    ) -> Result<(), String> {
        let _guard = self.file_lock.lock().unwrap_or_else(|p| p.into_inner());
        let safe_id = sanitize_vault_profile_id(profile_id)?;
        let target_file = self.vault_file_for_profile(Some(&safe_id))?;
        if !target_file.exists() {
            return Ok(());
        }
        let mut entries = self.get_entries_for_profile(Some(&safe_id))?;
        entries.retain(|e| e.id != id);
        let res = self.save_all_entries_to_scoped(&target_file, &safe_id, &entries);
        for e in &mut entries {
            e.zeroize();
        }
        res
    }

    pub fn delete_profile_vault(&self, profile_id: &str) -> Result<(), String> {
        let _guard = self.file_lock.lock().unwrap_or_else(|p| p.into_inner());
        let safe_id = sanitize_vault_profile_id(Some(profile_id))?;
        if safe_id == "default" {
            return Err("Cannot delete default profile vault".to_string());
        }
        let dir = self.crown_dir.join("vaults").join(&safe_id);
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn save_all_entries(&self, entries: &[VaultCredential]) -> Result<(), String> {
        let _guard = self.file_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.save_all_entries_to_scoped(&self.vault_file, "default", entries)
    }

    fn save_all_entries_to_scoped(
        &self,
        target_file: &Path,
        safe_profile_id: &str,
        entries: &[VaultCredential],
    ) -> Result<(), String> {
        let mut plaintext = serde_json::to_vec(entries).map_err(|e| e.to_string())?;

        let rng = SystemRandom::new();
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rng.fill(&mut nonce_bytes)
            .map_err(|_| "Nonce generation failure".to_string())?;

        let mut key_bytes = self.fetch_hardware_master_key()?;
        let unbound_res = UnboundKey::new(&AES_256_GCM, &key_bytes);
        key_bytes.zeroize();
        let unbound = unbound_res.map_err(|_| "AES-256-GCM key init failure".to_string())?;

        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut sealing_key = SealingKey::new(unbound, SingleNonce(Some(nonce)));

        let sec_level = self.get_security_level();
        let aad_str = format!("crown-vault-v3:{}:{}", safe_profile_id, sec_level);

        let mut in_out = plaintext.clone();
        plaintext.zeroize();
        sealing_key
            .seal_in_place_append_tag(Aad::from(aad_str.as_bytes()), &mut in_out)
            .map_err(|_| {
                in_out.zeroize();
                "AES-256-GCM sealing failure".to_string()
            })?;

        let pkg = EncryptedVaultPackage {
            nonce_hex: hex::encode(nonce_bytes),
            ciphertext_hex: hex::encode(in_out),
            security_level: sec_level,
            version: 3,
        };

        let json_data = serde_json::to_string_pretty(&pkg).map_err(|e| e.to_string())?;
        atomic_write_restricted(target_file, json_data.as_bytes())
    }
}

