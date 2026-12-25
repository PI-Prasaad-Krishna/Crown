// Crown Browser — Cross-Platform Native WebKit Content Blocker (macOS WKContentRuleList & Linux WebKitGTK)
// Compiles Crown's ShieldRuntimeConfig into WebKit's official JSON Content Blocker specification
// so macOS (WKWebView) and Linux (WebKitGTK) block third-party ad/tracker subresources
// (<script>, <img>, <iframe>, CSS, XHR/fetch) at WebKit's native network layer.

use crate::ShieldRuntimeConfig;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

const MAX_WEBKIT_RULE_DOMAINS: usize = 2000;
const MAX_UNLESS_DOMAINS: usize = 256;

// High-volume media CDNs & vetted OAuth IdPs that must NEVER be blocked by content rules
const PROTECTED_DOMAINS: &[&str] = &[
    "googlevideo.com",
    "ytimg.com",
    "ggpht.com",
    "gstatic.com",
    "accounts.google.com",
    "accounts.youtube.com",
    "oauth.googleusercontent.com",
    "login.microsoftonline.com",
    "login.live.com",
    "appleid.apple.com",
    "auth0.com",
];

/// Strictly validates a domain string before embedding into WebKit's ASCII regex `url-filter`
/// or `unless-domain` list. Rejects all regex metacharacters, wildcards, paths, and whitespace.
pub fn is_valid_content_blocker_domain(raw: &str) -> bool {
    let d = raw.trim().trim_end_matches('.');
    if d.len() < 3 || d.len() > 253 {
        return false;
    }
    if !d.contains('.') || d.starts_with('.') || d.starts_with('-') || d.ends_with('-') {
        return false;
    }
    if d.contains("..") {
        return false;
    }
    if !d
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return false;
    }
    for label in d.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
        {
            return false;
        }
    }
    true
}

fn is_protected_domain(domain: &str) -> bool {
    PROTECTED_DOMAINS
        .iter()
        .any(|&p| domain == p || domain.ends_with(&format!(".{}", p)))
}

fn escape_domain_for_webkit_regex(domain: &str) -> String {
    // Domain is already validated to ASCII [a-z0-9.-]; escaping '.' produces a safe, linear-time regex.
    domain.replace('.', "\\.")
}

/// Compiles `ShieldRuntimeConfig` into `(rule_id, webkit_rules_json)`.
/// Returns `None` when Shields are globally disabled or both ad & tracker blocking are off.
///
/// Built-in core ad/tracker domains are prioritized ahead of custom domains so large custom
/// lists cannot alphabetically evict core protections, and every `url-filter` strictly uses
/// WebKit's supported URLFilterParser subset (no `|` disjunction or mid-group `$`).
pub fn build_webkit_content_rule_list(cfg: &ShieldRuntimeConfig) -> Option<(String, String)> {
    if !cfg.shields_enabled || (!cfg.block_ads && !cfg.block_trackers) {
        return None;
    }

    let defaults = ShieldRuntimeConfig::default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered_domains: Vec<String> = Vec::new();

    let mut push_domain = |raw: &str| {
        if ordered_domains.len() >= MAX_WEBKIT_RULE_DOMAINS {
            return;
        }
        let norm = raw.trim().trim_end_matches('.').to_lowercase();
        if is_valid_content_blocker_domain(&norm)
            && !is_protected_domain(&norm)
            && seen.insert(norm.clone())
        {
            ordered_domains.push(norm);
        }
    };

    // 1. Prioritize built-in core lists first so custom domains can never evict core rules.
    if cfg.block_ads {
        for d in &defaults.ad_domains {
            if cfg.ad_domains.iter().any(|x| x.eq_ignore_ascii_case(d)) {
                push_domain(d);
            }
        }
    }
    if cfg.block_trackers {
        for d in &defaults.tracker_domains {
            if cfg.tracker_domains.iter().any(|x| x.eq_ignore_ascii_case(d)) {
                push_domain(d);
            }
        }
    }

    // 2. Append remaining custom ad/tracker domains in deterministic sorted order.
    let mut custom_domains: BTreeSet<String> = BTreeSet::new();
    if cfg.block_ads {
        for d in &cfg.ad_domains {
            custom_domains.insert(d.trim().trim_end_matches('.').to_lowercase());
        }
    }
    if cfg.block_trackers {
        for d in &cfg.tracker_domains {
            custom_domains.insert(d.trim().trim_end_matches('.').to_lowercase());
        }
    }
    for d in custom_domains {
        push_domain(&d);
    }

    if ordered_domains.is_empty() {
        return None;
    }

    let mut unless_domains: BTreeSet<String> = BTreeSet::new();
    for (site, enabled) in &cfg.per_site_shields {
        if !*enabled {
            let norm = site.trim().trim_end_matches('.').to_lowercase();
            if is_valid_content_blocker_domain(&norm) {
                unless_domains.insert(format!("*{}", norm));
            }
        }
    }
    let unless_vec: Vec<String> = unless_domains.into_iter().take(MAX_UNLESS_DOMAINS).collect();

    let mut rules: Vec<serde_json::Value> = Vec::with_capacity(ordered_domains.len());
    for domain in ordered_domains {
        let escaped = escape_domain_for_webkit_regex(&domain);
        // WebKit's URLFilterParser forbids '|' disjunction and mid-group '$'.
        // WebKit normalizes HTTP(S) URLs to include '/', ':', '?', or '#' after the host.
        let url_filter = format!("^https?://([^:/]+\\.)?{}[:/?#]", escaped);
        let mut trigger = serde_json::json!({
            "url-filter": url_filter,
            "load-type": ["third-party"]
        });
        if !unless_vec.is_empty() {
            if let Some(obj) = trigger.as_object_mut() {
                obj.insert("unless-domain".to_string(), serde_json::json!(unless_vec));
            }
        }
        rules.push(serde_json::json!({
            "trigger": trigger,
            "action": { "type": "block" }
        }));
    }

    if rules.is_empty() {
        return None;
    }

    let json = serde_json::to_string(&rules).ok()?;
    let digest = ring::digest::digest(&ring::digest::SHA256, json.as_bytes());
    let rule_id = format!("crown-shield-{}", hex::encode(&digest.as_ref()[..8]));
    Some((rule_id, json))
}

#[cfg(target_os = "macos")]
extern "C" {
    fn crown_macos_apply_content_rules(
        wk_webview_ptr: *mut std::ffi::c_void,
        rule_id_utf8: *const std::os::raw::c_char,
        rules_json_utf8: *const std::os::raw::c_char,
    );
    fn crown_macos_clear_content_rules(wk_webview_ptr: *mut std::ffi::c_void);
    fn crown_macos_purge_cached_rules();
}

#[cfg(target_os = "macos")]
pub fn apply_to_webview(wv: &tauri::Webview, cfg: &ShieldRuntimeConfig, _cache_dir: Option<&Path>) {
    let compiled = build_webkit_content_rule_list(cfg);
    let _ = wv.with_webview(move |platform_wv| {
        let ptr = platform_wv.inner();
        if ptr.is_null() {
            return;
        }
        unsafe {
            match compiled {
                Some((rule_id, rules_json)) => {
                    if let (Ok(c_id), Ok(c_json)) = (
                        std::ffi::CString::new(rule_id),
                        std::ffi::CString::new(rules_json),
                    ) {
                        crown_macos_apply_content_rules(ptr, c_id.as_ptr(), c_json.as_ptr());
                    }
                }
                None => {
                    crown_macos_clear_content_rules(ptr);
                }
            }
        }
    });
}

#[cfg(target_os = "macos")]
pub fn clear_cached_filters(_cache_dir: Option<&Path>) {
    unsafe {
        crown_macos_purge_cached_rules();
    }
}

#[cfg(target_os = "macos")]
pub fn cleanup_webview_state(_label: &str) {}

#[cfg(target_os = "macos")]
pub fn cleanup_window_webviews(_prefix: &str) {}

#[cfg(target_os = "macos")]
pub fn cleanup_matching_webviews(_substr: &str) {}

#[cfg(target_os = "linux")]
mod linux_webkit {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    use webkit2gtk::glib::translate::ToGlibPtr;
    use webkit2gtk::{ffi, gio, glib, WebViewExt};

    #[derive(Default)]
    struct LinuxFilterState {
        // Per-webview monotonic generation counter (prevents stale async saves/clears).
        gens: HashMap<String, u64>,
        // Active rule_id per webview so pruning preserves both Normal and Incognito active filters.
        active_rules: HashMap<String, String>,
    }

    static LINUX_FILTER_STATE: OnceLock<Mutex<LinuxFilterState>> = OnceLock::new();

    fn state() -> &'static Mutex<LinuxFilterState> {
        LINUX_FILTER_STATE.get_or_init(|| Mutex::new(LinuxFilterState::default()))
    }

    fn bump_gen(label: &str, rule_id: Option<&str>) -> u64 {
        let mut g = state().lock().unwrap_or_else(|p| p.into_inner());
        let entry = g.gens.entry(label.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        let next = *entry;
        match rule_id {
            Some(rid) => {
                g.active_rules.insert(label.to_string(), rid.to_string());
            }
            None => {
                g.active_rules.remove(label);
            }
        }
        next
    }

    fn is_current_gen(label: &str, expected: u64) -> bool {
        state()
            .lock()
            .map(|g| g.gens.get(label).copied() == Some(expected))
            .unwrap_or(false)
    }

    fn all_active_rule_ids() -> HashSet<String> {
        state()
            .lock()
            .map(|g| g.active_rules.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn cleanup_webview_state(label: &str) {
        if let Ok(mut g) = state().lock() {
            g.gens.remove(label);
            g.active_rules.remove(label);
        }
    }

    pub fn cleanup_window_webviews(prefix: &str) {
        if let Ok(mut g) = state().lock() {
            g.gens.retain(|k, _| !k.starts_with(prefix));
            g.active_rules.retain(|k, _| !k.starts_with(prefix));
        }
    }

    pub fn cleanup_matching_webviews(substr: &str) {
        if let Ok(mut g) = state().lock() {
            g.gens.retain(|k, _| !k.contains(substr));
            g.active_rules.retain(|k, _| !k.contains(substr));
        }
    }

    fn ensure_secure_linux_filter_dir(cache_dir: &Path) -> Option<PathBuf> {
        let filter_dir = cache_dir.join("webkit_filters");
        match std::fs::symlink_metadata(&filter_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    eprintln!("[Crown Shield] Refusing non-directory or symlink webkit_filters path.");
                    return None;
                }
                if std::fs::set_permissions(&filter_dir, std::fs::Permissions::from_mode(0o700)).is_err() {
                    return None;
                }
            }
            Err(_) => {
                if std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&filter_dir)
                    .is_err()
                {
                    return None;
                }
            }
        }
        Some(filter_dir)
    }

    fn prune_stale_linux_filters(filter_dir: &Path, keep_ids: &HashSet<String>) {
        if let Ok(entries) = std::fs::read_dir(filter_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with("crown-shield-") && !keep_ids.contains(name_str.as_ref()) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    struct SaveCallbackCtx {
        ucm: *mut ffi::WebKitUserContentManager,
        store: *mut ffi::WebKitUserContentFilterStore,
        // Keep GBytes alive for the entire duration of the async store_save operation.
        _gbytes: glib::Bytes,
        label: String,
        gen: u64,
        dir_path: PathBuf,
        rule_id: String,
    }

    unsafe extern "C" fn on_filter_save_ready(
        _source: *mut glib::gobject_ffi::GObject,
        res: *mut gio::ffi::GAsyncResult,
        user_data: glib::ffi::gpointer,
    ) {
        if user_data.is_null() {
            return;
        }
        let ctx = Box::from_raw(user_data as *mut SaveCallbackCtx);
        let mut err: *mut glib::ffi::GError = std::ptr::null_mut();
        let filter = ffi::webkit_user_content_filter_store_save_finish(ctx.store, res, &mut err);
        if !filter.is_null() {
            if is_current_gen(&ctx.label, ctx.gen) {
                ffi::webkit_user_content_manager_remove_all_filters(ctx.ucm);
                ffi::webkit_user_content_manager_add_filter(ctx.ucm, filter);
                let mut keep = all_active_rule_ids();
                keep.insert(ctx.rule_id.clone());
                prune_stale_linux_filters(&ctx.dir_path, &keep);
            }
            ffi::webkit_user_content_filter_unref(filter);
        } else if !err.is_null() {
            eprintln!("[Crown Shield] WebKitGTK content filter compile failed.");
            glib::ffi::g_error_free(err);
        }
        glib::gobject_ffi::g_object_unref(ctx.ucm as *mut _);
        glib::gobject_ffi::g_object_unref(ctx.store as *mut _);
    }

    pub fn apply_to_webview(wv: &tauri::Webview, cfg: &ShieldRuntimeConfig, cache_dir: Option<&Path>) {
        let compiled = build_webkit_content_rule_list(cfg);
        let label = wv.label().to_string();
        let gen = bump_gen(&label, compiled.as_ref().map(|(id, _)| id.as_str()));

        let filter_dir = match (&compiled, cache_dir) {
            (Some(_), Some(dir)) => match ensure_secure_linux_filter_dir(dir) {
                Some(p) => Some(p),
                None => return, // Fail closed rather than using an unsafe directory
            },
            (Some(_), None) => return, // Never fall back to CWD
            (None, _) => None,
        };

        let _ = wv.with_webview(move |platform_wv| {
            // Guard against stale async main-thread dispatches before mutating UCM in either branch.
            if !is_current_gen(&label, gen) {
                return;
            }
            let wk_wv = platform_wv.inner();
            let Some(ucm) = wk_wv.user_content_manager() else {
                return;
            };
            let ucm_ptr: *mut ffi::WebKitUserContentManager = ucm.to_glib_none().0;
            if ucm_ptr.is_null() {
                return;
            }
            match (compiled, filter_dir) {
                (None, _) => unsafe {
                    ffi::webkit_user_content_manager_remove_all_filters(ucm_ptr);
                },
                (Some((rule_id, rules_json)), Some(dir_path)) => {
                    let Ok(c_dir) = CString::new(dir_path.to_string_lossy().as_bytes()) else {
                        return;
                    };
                    let Ok(c_id) = CString::new(rule_id.as_bytes()) else {
                        return;
                    };
                    let gbytes = glib::Bytes::from_owned(rules_json.into_bytes());
                    let gbytes_ptr = gbytes.to_glib_none().0;
                    unsafe {
                        let store = ffi::webkit_user_content_filter_store_new(c_dir.as_ptr());
                        if store.is_null() {
                            return;
                        }
                        // Retain both UCM and Store (and keep gbytes in ctx) until callback finishes.
                        glib::gobject_ffi::g_object_ref(ucm_ptr as *mut _);
                        let ctx = Box::new(SaveCallbackCtx {
                            ucm: ucm_ptr,
                            store,
                            _gbytes: gbytes,
                            label,
                            gen,
                            dir_path,
                            rule_id,
                        });
                        ffi::webkit_user_content_filter_store_save(
                            store,
                            c_id.as_ptr(),
                            gbytes_ptr,
                            std::ptr::null_mut(),
                            Some(on_filter_save_ready),
                            Box::into_raw(ctx) as glib::ffi::gpointer,
                        );
                    }
                }
                _ => {}
            }
        });
    }

    pub fn clear_cached_filters(cache_dir: Option<&Path>) {
        if let Some(dir) = cache_dir {
            if let Some(filter_dir) = ensure_secure_linux_filter_dir(dir) {
                let empty = HashSet::new();
                prune_stale_linux_filters(&filter_dir, &empty);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_webkit::{
    apply_to_webview, cleanup_matching_webviews, cleanup_webview_state, cleanup_window_webviews,
    clear_cached_filters,
};

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn apply_to_webview(
    _wv: &tauri::Webview,
    _cfg: &ShieldRuntimeConfig,
    _cache_dir: Option<&Path>,
) {
    // Windows uses WebView2 WebResourceRequested directly; mobile platforms use init-script/navigation shields.
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn clear_cached_filters(_cache_dir: Option<&Path>) {}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn cleanup_webview_state(_label: &str) {}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn cleanup_window_webviews(_prefix: &str) {}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn cleanup_matching_webviews(_substr: &str) {}
