// Crown Browser — Native Rust Core (Ultra-Low RAM Engine, Shield Gateway & Native Downloader)
pub mod content_blocker;
pub mod cookie_jar;
pub mod crypto_vault;
pub mod os_auth;
pub mod window_state;
pub mod windows_shell;

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tauri::webview::{NewWindowResponse, PageLoadEvent, WebviewBuilder};
use tauri::window::{Color, WindowBuilder};
use tauri::{LogicalPosition, LogicalSize, Manager, Rect, WebviewUrl};
#[cfg(not(desktop))]
use tauri::WebviewWindowBuilder;
use url::Url;

static INCOGNITO_WINDOW_COUNTER: AtomicUsize = AtomicUsize::new(1);

// High-performance shared HTTP clients (avoids re-initializing TLS & DNS pools on every request)
static SHIELD_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static SUGGEST_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static DOWNLOAD_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

const MAX_HTML_BYTES: usize = 5 * 1024 * 1024; // 5 MB cap for HTML documents
const MAX_DOWNLOAD_BYTES: usize = 250 * 1024 * 1024; // 250 MB cap for direct downloads

const AD_DOMAINS: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "adservice.google.com",
    "ads.youtube.com",
    "pagead2.googlesyndication.com",
    "adnxs.com",
    "criteo.com",
    "outbrain.com",
    "taboola.com",
    "rubiconproject.com",
    "pubmatic.com",
    "openx.net",
    "advertising.com",
    "adcolony.com",
    "applovin.com",
    "unityads.unity3d.com",
    "amazon-adsystem.com",
    "casale-media.com",
    "media.net",
    "smartadserver.com",
    "adroll.com",
    "bidswitch.net",
    "popads.net",
    "propellerads.com",
    "adblade.com",
    "inmobi.com",
    "revcontent.com",
    "mgid.com",
    "adsterra.com",
    "teads.tv",
    "zergnet.com",
];

const TRACKER_DOMAINS: &[&str] = &[
    "google-analytics.com",
    "analytics.google.com",
    "googletagmanager.com",
    "segment.io",
    "segment.com",
    "hotjar.com",
    "mixpanel.com",
    "amplitude.com",
    "quantserve.com",
    "scorecardresearch.com",
    "chartbeat.com",
    "newrelic.com",
    "nr-data.net",
    "mouseflow.com",
    "crazyegg.com",
    "fullstory.com",
    "heapanalytics.com",
    "clarity.ms",
    "inspectlet.com",
    "loggly.com",
    "branch.io",
    "appsflyer.com",
    "adjust.com",
    "kochava.com",
    "singular.net",
    "optimizely.com",
    "vwo.com",
    "kissmetrics.com",
    "facebook.net",
    "connect.facebook.net",
    "pixel.wp.com",
    "stats.wp.com",
];

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ShieldEvalResult {
    pub blocked: bool,
    pub reason: Option<String>,
    pub clean_url: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProxiedPageResponse {
    pub html: String,
    pub final_url: String,
    pub status: u16,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DownloadResult {
    pub download_id: String,
    pub filename: String,
    pub file_path: String,
    pub received_bytes: usize,
    pub total_bytes: usize,
    pub status: String, // "completed" | "paused" | "interrupted" | "cancelled"
    pub resumable: bool,
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{}", domain))
}

fn is_allowed_shell_navigation(parsed: &Url) -> bool {
    let scheme = parsed.scheme();
    if scheme == "tauri" || scheme == "about" {
        return true;
    }
    if scheme == "http" || scheme == "https" {
        if let Some(host) = parsed.host_str() {
            let h = host.to_lowercase();
            #[cfg(debug_assertions)]
            {
                return h == "localhost" || h == "127.0.0.1" || h == "tauri.localhost";
            }
            #[cfg(not(debug_assertions))]
            {
                return h == "tauri.localhost";
            }
        }
    }
    false
}

fn is_restricted_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || v4.is_multicast()
        // "This network" RFC 1122 / RFC 6890 (0.0.0.0/8)
        || octets[0] == 0
        // Shared address space (RFC 6598: 100.64.0.0/10)
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000)
        // Benchmarking (RFC 2544: 198.18.0.0/15), IETF Protocol Assignments (192.0.0.0/24), Reserved/Class E (240.0.0.0/4)
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || octets[0] >= 240
        // Cloud metadata endpoint (169.254.169.254)
        || (octets[0] == 169 && octets[1] == 254)
}

pub fn is_restricted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_restricted_ipv4(v4),
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            // Check IPv4-mapped IPv6 addresses (e.g. ::ffff:127.0.0.1 or ::ffff:169.254.169.254)
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                if is_restricted_ipv4(mapped_v4) {
                    return true;
                }
            }
            let segs = v6.segments();
            // Deprecated IPv4-compatible IPv6 addresses (::a.b.c.d)
            if segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0 {
                let compat = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    segs[6] as u8,
                    (segs[7] >> 8) as u8,
                    segs[7] as u8,
                );
                if is_restricted_ipv4(compat) {
                    return true;
                }
            }
            // NAT64 well-known / local-use prefixes (64:ff9b::/96 & 64:ff9b:1::/48)
            let is_nat64 = (segs[0] == 0x0064
                && segs[1] == 0xff9b
                && segs[2] == 0
                && segs[3] == 0
                && segs[4] == 0
                && segs[5] == 0)
                || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001);
            // 6to4 addresses encoding a restricted IPv4 (2002::<v4>::/48)
            let is_6to4_restricted = segs[0] == 0x2002
                && is_restricted_ipv4(std::net::Ipv4Addr::new(
                    (segs[1] >> 8) as u8,
                    segs[1] as u8,
                    (segs[2] >> 8) as u8,
                    segs[2] as u8,
                ));
            // Teredo tunneling (2001::/32)
            let is_teredo = segs[0] == 0x2001 && segs[1] == 0;
            // Unique Local Addresses (fc00::/7) and Link-Local (fe80::/10)
            let is_ula = (segs[0] & 0xfe00) == 0xfc00;
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            is_nat64 || is_6to4_restricted || is_teredo || is_ula || is_link_local
        }
    }
}

// Guard against SSRF to loopback, link-local, cloud metadata, or private IPv4/IPv6 network addresses
pub fn is_restricted_network_host(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_lowercase();
    if lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".arpa")
    {
        return true;
    }
    let clean_ip = lower
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split('%')
        .next()
        .unwrap_or("");
    if let Ok(ip) = clean_ip.parse::<IpAddr>() {
        return is_restricted_ip(ip);
    }
    false
}

// Cloudflare-grade port filter: blocks dangerous non-HTTP ports to prevent SSRF port scanning and protocol smuggling (SMTP, Redis, SSH, etc.)
pub fn is_unsafe_network_port(port: u16) -> bool {
    matches!(
        port,
        0 | 1 | 7 | 9 | 11 | 13 | 15 | 17 | 19 | 20 | 21 // FTP
        | 22 // SSH
        | 23 // Telnet
        | 25 // SMTP
        | 37 | 42 | 43 | 53 // DNS
        | 69 | 77 | 79 | 87 | 95
        | 101 | 102 | 103 | 104 | 109 | 110 // POP3
        | 111 | 113 | 115 | 117 | 119 | 123 | 135 | 137 | 139 // NetBIOS
        | 143 // IMAP
        | 179 | 389 | 445 | 465 | 512 | 513 | 514 | 515 | 526 | 530 | 531 | 532 | 540 | 556 | 563 | 587 | 601 | 636
        | 993 // IMAPS
        | 995 // POP3S
        | 1080 // SOCKS
        | 2049 // NFS
        | 2375 | 2376 // Docker daemon
        | 3306 // MySQL
        | 5432 // PostgreSQL
        | 5900 | 5985 | 5986 // VNC / WinRM
        | 6000..=6063 // X11
        | 6379 // Redis
        | 9222 | 9229 // CDP / Node Inspector
        | 11211 // Memcached
        | 27017 // MongoDB
    )
}

const DNS_VERIFY_TTL: Duration = Duration::from_secs(5);
static VERIFIED_PUBLIC_HOSTS: OnceLock<RwLock<HashMap<String, Instant>>> = OnceLock::new();

fn get_verified_public_hosts() -> &'static RwLock<HashMap<String, Instant>> {
    VERIFIED_PUBLIC_HOSTS.get_or_init(|| RwLock::new(HashMap::new()))
}

// Cloudflare-grade DNS-resolving SSRF & DNS rebinding guard: fails closed on DNS errors & uses short TTL
async fn is_restricted_network_host_async(host: &str) -> bool {
    if is_restricted_network_host(host) {
        return true;
    }
    let lower = host.trim().trim_end_matches('.').to_lowercase();
    let clean_host = lower.trim_start_matches('[').trim_end_matches(']').to_string();
    let now = Instant::now();
    if let Ok(guard) = get_verified_public_hosts().read() {
        if let Some(verified_at) = guard.get(&clean_host) {
            if now.duration_since(*verified_at) < DNS_VERIFY_TTL {
                return false;
            }
        }
    }
    let host_for_lookup = clean_host.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let target = format!("{}:80", host_for_lookup);
        std::net::ToSocketAddrs::to_socket_addrs(&target).map(|iter| iter.collect::<Vec<_>>())
    })
    .await;

    match res {
        Ok(Ok(addrs)) if !addrs.is_empty() => {
            for addr in &addrs {
                if is_restricted_ip(addr.ip()) {
                    return true;
                }
            }
            if let Ok(mut guard) = get_verified_public_hosts().write() {
                if guard.len() >= 2048 {
                    guard.retain(|_, ts| now.duration_since(*ts) < DNS_VERIFY_TTL);
                }
                if guard.len() < 2048 {
                    guard.insert(clean_host, now);
                }
            }
            false
        }
        _ => true,
    }
}

fn build_ssrf_safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 8 {
            return attempt.error("Too many redirects");
        }
        let url = attempt.url();
        let scheme = url.scheme().to_lowercase();
        if scheme != "http" && scheme != "https" {
            return attempt.error("Redirected to unsupported scheme");
        }
        if !url.username().is_empty() || url.password().is_some() {
            return attempt.error("Redirected URL contains embedded credentials");
        }
        if let Some(port) = url.port() {
            if is_unsafe_network_port(port) {
                return attempt.error("Redirected to unsafe network port");
            }
        }
        if let Some(host) = url.host_str() {
            if is_restricted_network_host(host) {
                return attempt.error("Redirected to restricted local or private network host");
            }
            let lower = host.trim().trim_end_matches('.').to_lowercase();
            let clean_host = lower.trim_start_matches('[').trim_end_matches(']');
            let port = url.port_or_known_default().unwrap_or(80);
            match std::net::ToSocketAddrs::to_socket_addrs(&(clean_host, port)) {
                Ok(addrs) => {
                    let mut saw_any = false;
                    for addr in addrs {
                        saw_any = true;
                        if is_restricted_ip(addr.ip()) {
                            return attempt.error("Redirected host resolved to restricted IP address");
                        }
                    }
                    if !saw_any {
                        return attempt.error("Redirected host failed DNS resolution");
                    }
                }
                Err(_) => return attempt.error("Redirected host failed DNS resolution"),
            }
        } else {
            return attempt.error("Redirected URL missing host");
        }
        attempt.follow()
    })
}

fn get_shield_client() -> &'static reqwest::Client {
    SHIELD_HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .tcp_nodelay(true)
            .redirect(build_ssrf_safe_redirect_policy())
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36")
            .build()
            .expect("Failed to initialize Crown Shield HTTP client")
    })
}

fn get_suggest_client() -> &'static reqwest::Client {
    SUGGEST_HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_millis(1200))
            .tcp_nodelay(true)
            .redirect(build_ssrf_safe_redirect_policy())
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:128.0) Gecko/20100101 Firefox/128.0")
            .build()
            .expect("Failed to initialize Crown Suggest HTTP client")
    })
}

/// Pinning DNS resolver for native downloads: resolves DNS once asynchronously via Tokio,
/// rejects ANY restricted/private/loopback/metadata IP (fail-closed), and hands only verified
/// SocketAddrs directly to Hyper — eliminating TOCTOU DNS rebinding on initial & redirect hops.
struct SsrfSafeDnsResolver;

impl reqwest::dns::Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            if is_restricted_network_host(&host) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Blocked restricted network host",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let mut safe_addrs: Vec<std::net::SocketAddr> = Vec::new();
            for addr in addrs {
                if is_restricted_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "Blocked DNS resolution to restricted IP",
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
                safe_addrs.push(addr);
            }
            if safe_addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "No safe IP addresses resolved for host",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: reqwest::dns::Addrs = Box::new(safe_addrs.into_iter());
            Ok(iter)
        })
    }
}

fn get_download_client() -> &'static reqwest::Client {
    DOWNLOAD_HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(SsrfSafeDnsResolver))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .tcp_nodelay(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("Failed to initialize Crown Download HTTP client")
    })
}

pub fn evaluate_url_internal(url_str: &str) -> ShieldEvalResult {
    let clean_url = url_str.to_string();
    let trimmed = url_str.trim();

    let parsed = match Url::parse(trimmed) {
        Ok(u) => u,
        Err(_) => {
            return ShieldEvalResult {
                blocked: true,
                reason: Some("invalid_url".to_string()),
                clean_url,
            };
        }
    };

    let scheme = parsed.scheme().to_lowercase();
    if scheme != "https" && scheme != "http" && scheme != "tauri" && scheme != "about" {
        return ShieldEvalResult {
            blocked: true,
            reason: Some("unsafe_scheme".to_string()),
            clean_url,
        };
    }

    // Block credential-embedded phishing URLs (e.g., https://google.com@attacker.com)
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return ShieldEvalResult {
            blocked: true,
            reason: Some("embedded_credentials".to_string()),
            clean_url,
        };
    }

    let host = parsed.host_str().unwrap_or("").to_lowercase();
    let path_lower = parsed.path().to_lowercase();

    let is_ad = AD_DOMAINS.iter().any(|d| host_matches(&host, d));
    let is_tracker = TRACKER_DOMAINS.iter().any(|d| host_matches(&host, d))
        || (host_matches(&host, "facebook.net") && path_lower.contains("/fbevents.js"));

    if is_ad {
        ShieldEvalResult {
            blocked: true,
            reason: Some("ad".to_string()),
            clean_url,
        }
    } else if is_tracker {
        ShieldEvalResult {
            blocked: true,
            reason: Some("tracker".to_string()),
            clean_url,
        }
    } else {
        ShieldEvalResult {
            blocked: false,
            reason: None,
            clean_url,
        }
    }
}

fn escape_html_rawtext_closing_tag(input: &str, needle_lower: &str, replacement: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains(needle_lower) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 16);
    let mut cursor = 0usize;
    while let Some(rel_idx) = lower[cursor..].find(needle_lower) {
        let abs_idx = cursor + rel_idx;
        out.push_str(&input[cursor..abs_idx]);
        out.push_str(replacement);
        cursor = abs_idx + needle_lower.len();
    }
    out.push_str(&input[cursor..]);
    out
}

pub fn build_shield_injection(base_url: &str, shield_enabled: bool, cosmetic_css: &str, extension_js: &str, tab_id: &str) -> String {
    let safe_base_attr = base_url
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let safe_base_js = serde_json::to_string(base_url)
        .unwrap_or_else(|_| "\"\"".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    let safe_tab_id_js = serde_json::to_string(tab_id)
        .unwrap_or_else(|_| "\"\"".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    let ad_json = serde_json::to_string(AD_DOMAINS)
        .unwrap_or_else(|_| "[]".to_string())
        .replace('<', "\\u003c");
    let tracker_json = serde_json::to_string(TRACKER_DOMAINS)
        .unwrap_or_else(|_| "[]".to_string())
        .replace('<', "\\u003c");
    let safe_css = escape_html_rawtext_closing_tag(cosmetic_css, "</style", "\\3c /style");
    let ext_no_close = escape_html_rawtext_closing_tag(extension_js, "</script", "<\\/script");
    let safe_ext_js = ext_no_close.replace("<!--", "<\\!--");

    format!(
        r#"<base href="{safe_base_attr}">
<style id="crown-shield-cosmetic">{safe_css}</style>
<script>
(function() {{
  const CROWN_TAB_ID = {safe_tab_id_js};
  const SHIELD_ON = {shield_enabled};
  const AD_LIST = {ad_json};
  const TRACKER_LIST = {tracker_json};

  function matchHost(urlStr, list) {{
    try {{
      const h = new URL(urlStr, document.baseURI).hostname.toLowerCase();
      return list.some(d => h === d || h.endsWith('.' + d)) ? h : null;
    }} catch (e) {{
      return null;
    }}
  }}

  function checkBlock(urlStr, method) {{
    const m = method || 'GET';
    if (!SHIELD_ON || !urlStr) {{
      try {{ window.parent.postMessage({{ type: 'crown:devtools-net', tabId: CROWN_TAB_ID, method: m, url: String(urlStr || ''), status: 'ALLOW', kind: 'request' }}, '*'); }} catch(e){{}}
      return false;
    }}
    const adHost = matchHost(urlStr, AD_LIST);
    if (adHost) {{
      try {{
        window.parent.postMessage({{ type: 'crown:shield-block', tabId: CROWN_TAB_ID, kind: 'ad', target: adHost }}, '*');
        window.parent.postMessage({{ type: 'crown:devtools-net', tabId: CROWN_TAB_ID, method: m, url: String(urlStr), status: 'BLOCKED (Ad)', kind: 'ad' }}, '*');
      }} catch(e){{}}
      return true;
    }}
    const trkHost = matchHost(urlStr, TRACKER_LIST);
    if (trkHost) {{
      try {{
        window.parent.postMessage({{ type: 'crown:shield-block', tabId: CROWN_TAB_ID, kind: 'tracker', target: trkHost }}, '*');
        window.parent.postMessage({{ type: 'crown:devtools-net', tabId: CROWN_TAB_ID, method: m, url: String(urlStr), status: 'BLOCKED (Tracker)', kind: 'tracker' }}, '*');
      }} catch(e){{}}
      return true;
    }}
    try {{ window.parent.postMessage({{ type: 'crown:devtools-net', tabId: CROWN_TAB_ID, method: m, url: String(urlStr), status: 'ALLOW', kind: 'request' }}, '*'); }} catch(e){{}}
    return false;
  }}

  const origFetch = window.fetch;
  if (origFetch) {{
    window.fetch = function(input, init) {{
      const u = typeof input === 'string' ? input : (input && input.url ? input.url : '');
      const m = (init && init.method) ? init.method : 'FETCH';
      if (checkBlock(u, m)) return Promise.reject(new Error('Blocked by Crown Shield'));
      return origFetch.apply(this, arguments);
    }};
  }}

  const origOpen = XMLHttpRequest.prototype.open;
  XMLHttpRequest.prototype.open = function(method, url) {{
    if (checkBlock(String(url || ''), String(method || 'XHR'))) {{
      this._crownBlocked = true;
    }}
    return origOpen.apply(this, arguments);
  }};
  const origSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.send = function() {{
    if (this._crownBlocked) return;
    return origSend.apply(this, arguments);
  }};

  // DevTools Console Forwarding Bridge
  ['log', 'info', 'warn', 'error'].forEach(function(level) {{
    const orig = console[level];
    if (typeof orig === 'function') {{
      console[level] = function() {{
        try {{
          const args = Array.prototype.slice.call(arguments).map(function(a) {{
            if (typeof a === 'object' && a !== null) {{
              try {{ return JSON.stringify(a); }} catch(e) {{ return String(a); }}
            }}
            return String(a);
          }}).join(' ');
          window.parent.postMessage({{ type: 'crown:devtools-log', tabId: CROWN_TAB_ID, level: level, text: args }}, '*');
        }} catch(e) {{}}
        return orig.apply(console, arguments);
      }};
    }}
  }});

  // DevTools DOM Inspector & Sandboxed Eval Bridge
  function serializeDomNode(el, depth) {{
    if (!el || depth > 5) return null;
    const tag = (el.tagName || '').toLowerCase();
    if (!tag) return null;
    const id = el.id || '';
    const cls = typeof el.className === 'string' ? el.className.trim() : '';
    const attrs = [];
    if (el.attributes) {{
      for (let i = 0; i < Math.min(el.attributes.length, 5); i++) {{
        const at = el.attributes[i];
        if (at.name !== 'id' && at.name !== 'class' && at.name !== 'style') {{
          attrs.push({{ name: at.name, value: String(at.value || '').slice(0, 60) }});
        }}
      }}
    }}
    let textSnippet = '';
    for (let i = 0; i < el.childNodes.length; i++) {{
      if (el.childNodes[i].nodeType === 3) {{
        const t = el.childNodes[i].textContent.trim();
        if (t) {{ textSnippet = t.slice(0, 80); break; }}
      }}
    }}
    const children = [];
    if (depth < 5 && el.children) {{
      const maxChildren = depth < 2 ? 25 : 12;
      for (let i = 0; i < Math.min(el.children.length, maxChildren); i++) {{
        const childObj = serializeDomNode(el.children[i], depth + 1);
        if (childObj) children.push(childObj);
      }}
    }}
    return {{
      tag: tag,
      id: id,
      cls: cls,
      attrs: attrs,
      text: textSnippet,
      totalChildren: el.children ? el.children.length : 0,
      children: children
    }};
  }}

  let crownTabMuted = false;
  function applyMediaMuteState(muted) {{
    crownTabMuted = Boolean(muted);
    document.querySelectorAll('video, audio').forEach(function(m) {{
      try {{ m.muted = crownTabMuted; }} catch(err) {{}}
    }});
  }}

  document.addEventListener('play', function(e) {{
    if (e.target && (e.target.tagName === 'VIDEO' || e.target.tagName === 'AUDIO')) {{
      if (crownTabMuted) {{
        try {{ e.target.muted = true; }} catch(err) {{}}
      }}
      try {{ window.parent.postMessage({{ type: 'crown:media-state', tabId: CROWN_TAB_ID, playing: true }}, '*'); }} catch(err) {{}}
    }}
  }}, true);

  document.addEventListener('pause', function(e) {{
    if (e.target && (e.target.tagName === 'VIDEO' || e.target.tagName === 'AUDIO')) {{
      const anyPlaying = Array.from(document.querySelectorAll('video, audio')).some(function(m) {{ return !m.paused && !m.ended; }});
      try {{ window.parent.postMessage({{ type: 'crown:media-state', tabId: CROWN_TAB_ID, playing: anyPlaying }}, '*'); }} catch(err) {{}}
    }}
  }}, true);

  window.addEventListener('message', function(e) {{
    if (!e.isTrusted || e.source !== window.parent || !e.data || typeof e.data !== 'object') return;
    if (e.data.type === 'crown:devtools-request-dom') {{
      try {{
        const tree = serializeDomNode(document.documentElement, 0);
        const totalNodes = document.getElementsByTagName('*').length;
        const scriptsCount = document.scripts ? document.scripts.length : 0;
        const stylesCount = document.styleSheets ? document.styleSheets.length : 0;
        window.parent.postMessage({{
          type: 'crown:devtools-dom',
          tabId: CROWN_TAB_ID,
          tree: tree,
          metrics: {{
            url: document.baseURI,
            title: document.title || '',
            totalNodes: totalNodes,
            scriptsCount: scriptsCount,
            stylesCount: stylesCount
          }}
        }}, '*');
      }} catch (err) {{}}
    }} else if (e.data.type === 'crown:devtools-eval') {{
      try {{
        const code = String(e.data.code || '');
        const res = (0, eval)(code);
        let formatted = '';
        if (typeof res === 'object' && res !== null) {{
          try {{ formatted = JSON.stringify(res, null, 2); }} catch(err) {{ formatted = String(res); }}
        }} else {{
          formatted = String(res);
        }}
        window.parent.postMessage({{ type: 'crown:devtools-log', tabId: CROWN_TAB_ID, level: 'result', text: formatted }}, '*');
      }} catch (err) {{
        window.parent.postMessage({{ type: 'crown:devtools-log', tabId: CROWN_TAB_ID, level: 'error', text: String(err) }}, '*');
      }}
    }} else if (e.data.type === 'crown:apply-page-settings') {{
      try {{
        const styleEl = document.getElementById('crown-shield-cosmetic');
        if (styleEl && typeof e.data.css === 'string') {{
          styleEl.textContent = e.data.css;
        }}
        if (document.body && typeof e.data.spellcheck === 'boolean') {{
          document.body.spellcheck = e.data.spellcheck;
        }}
        const extScript = typeof e.data.js === 'string' ? e.data.js : (typeof e.data.extJs === 'string' ? e.data.extJs : '');
        if (extScript.trim()) {{
          (0, eval)(extScript);
        }}
      }} catch (err) {{}}
    }} else if (e.data.type === 'crown:set-muted') {{
      applyMediaMuteState(e.data.muted);
    }} else if (e.data.type === 'crown:extract-article') {{
      extractArticleContent();
    }}
  }});

  function escapeHtml(str) {{
    return String(str || '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }}

  function extractArticleContent() {{
    try {{
      const title = document.title || '';
      let articleTitle = title;
      const h1 = document.querySelector('article h1, main h1, h1, .mw-first-heading');
      if (h1 && h1.textContent.trim()) {{
        articleTitle = h1.textContent.trim();
      }}
      const contentRoot = document.querySelector('article, [itemprop="articleBody"], .mw-parser-output, .article-content, .article-body, .post-content, .entry-content, #content, main, [role="main"]') || document.body;
      const parserDoc = contentRoot ? contentRoot.cloneNode(true) : document.createElement('div');
      parserDoc.querySelectorAll('script, style, nav, footer, header, aside, iframe, noscript, svg, form, .mw-editsection, .navbox, .sidebar, .reference, .reflist, .catlinks, .thumbcaption .magnify, [role="navigation"], [role="banner"], [role="contentinfo"]').forEach(function(el) {{ el.remove(); }});

      const blocks = [];
      let wordCount = 0;
      parserDoc.querySelectorAll('h2, h3, h4, p, blockquote, pre, ul, ol, figure').forEach(function(node) {{
        const tag = node.tagName.toLowerCase();
        if (tag === 'p') {{
          const text = (node.textContent || '').replace(/\\s+/g, ' ').trim();
          if (text.length >= 20) {{
            wordCount += text.split(/\\s+/).length;
            blocks.push('<p>' + escapeHtml(text) + '</p>');
          }}
        }} else if (tag === 'h2' || tag === 'h3' || tag === 'h4') {{
          const text = (node.textContent || '').replace(/\\s+/g, ' ').trim();
          if (text && text.length < 140) {{
            blocks.push('<' + tag + '>' + escapeHtml(text) + '</' + tag + '>');
          }}
        }} else if (tag === 'blockquote') {{
          const text = (node.textContent || '').replace(/\\s+/g, ' ').trim();
          if (text) {{
            wordCount += text.split(/\\s+/).length;
            blocks.push('<blockquote>' + escapeHtml(text) + '</blockquote>');
          }}
        }} else if (tag === 'pre') {{
          const text = node.textContent || '';
          if (text.trim()) {{
            blocks.push('<pre><code>' + escapeHtml(text) + '</code></pre>');
          }}
        }} else if (tag === 'ul' || tag === 'ol') {{
          const items = [];
          node.querySelectorAll(':scope > li').forEach(function(li) {{
            const liText = (li.textContent || '').replace(/\\s+/g, ' ').trim();
            if (liText) {{
              wordCount += liText.split(/\\s+/).length;
              items.push('<li>' + escapeHtml(liText) + '</li>');
            }}
          }});
          if (items.length > 0 && items.length <= 30) {{
            blocks.push('<' + tag + '>' + items.join('') + '</' + tag + '>');
          }}
        }} else if (tag === 'figure') {{
          const img = node.querySelector('img[src]');
          if (img) {{
            const src = img.getAttribute('src');
            const alt = img.getAttribute('alt') || '';
            if (src && (/^https?:\\/\\//i.test(src) || /^data:image\\//i.test(src))) {{
              const capEl = node.querySelector('figcaption');
              const caption = capEl ? capEl.textContent.trim() : alt;
              blocks.push('<figure class="reader-figure"><img src="' + escapeHtml(src) + '" alt="' + escapeHtml(alt) + '" loading="lazy" />' + (caption ? '<figcaption>' + escapeHtml(caption) + '</figcaption>' : '') + '</figure>');
            }}
          }}
        }}
      }});

      const activeUrl = (document.baseURI && /^https?:\\/\\//i.test(document.baseURI)) ? document.baseURI : (window.location.href || {safe_base_js});
      window.parent.postMessage({{
        type: 'crown:article-extracted',
        tabId: CROWN_TAB_ID,
        title: articleTitle,
        blocks: blocks,
        wordCount: wordCount,
        url: activeUrl
      }}, '*');
    }} catch(err) {{
      window.parent.postMessage({{
        type: 'crown:article-extracted',
        tabId: CROWN_TAB_ID,
        error: String(err),
        url: window.location.href || document.baseURI
      }}, '*');
    }}
  }}

  let virtualCurrentUrl = {safe_base_js};
  let pendingCandidateUrl = null;
  let pendingCandidateTimer = null;

  function setPendingCandidate(urlStr) {{
    if (!urlStr) return;
    pendingCandidateUrl = urlStr;
    if (pendingCandidateTimer) clearTimeout(pendingCandidateTimer);
    pendingCandidateTimer = setTimeout(function() {{
      pendingCandidateUrl = null;
    }}, 2500);
  }}

  function resolveVirtualUrl(nextUrlArg) {{
    if (nextUrlArg && typeof nextUrlArg === 'string') {{
      try {{
        const resolved = new URL(nextUrlArg, virtualCurrentUrl || document.baseURI || {safe_base_js});
        if (resolved.protocol === 'http:' || resolved.protocol === 'https:') {{
          virtualCurrentUrl = resolved.toString();
        }}
      }} catch (e) {{}}
    }}
  }}

  function notifyUrlChange() {{
    try {{
      let currentUrl = window.location.href;
      if (!currentUrl || currentUrl.startsWith('about:srcdoc') || currentUrl === 'about:blank') {{
        currentUrl = virtualCurrentUrl || document.baseURI || {safe_base_js};
      }} else {{
        virtualCurrentUrl = currentUrl;
      }}
      if (currentUrl && currentUrl !== 'about:blank' && !currentUrl.startsWith('about:srcdoc')) {{
        window.parent.postMessage({{
          type: 'crown:page-url-change',
          tabId: CROWN_TAB_ID,
          url: currentUrl,
          title: document.title || ''
        }}, '*');
      }}
    }} catch (e) {{}}
  }}

  const origPushState = history.pushState;
  if (origPushState) {{
    history.pushState = function() {{
      const ret = origPushState.apply(this, arguments);
      if (arguments.length >= 3 && arguments[2] !== undefined && arguments[2] !== null) {{
        resolveVirtualUrl(String(arguments[2]));
      }}
      notifyUrlChange();
      return ret;
    }};
  }}
  const origReplaceState = history.replaceState;
  if (origReplaceState) {{
    history.replaceState = function() {{
      const ret = origReplaceState.apply(this, arguments);
      if (arguments.length >= 3 && arguments[2] !== undefined && arguments[2] !== null) {{
        resolveVirtualUrl(String(arguments[2]));
      }}
      notifyUrlChange();
      return ret;
    }};
  }}
  window.addEventListener('popstate', notifyUrlChange, {{ passive: true }});
  window.addEventListener('hashchange', notifyUrlChange, {{ passive: true }});

  function normalizeCandidateUrl(rawTarget) {{
    if (!rawTarget || typeof rawTarget !== 'string') return null;
    let target = rawTarget.trim();
    if (!target || target.startsWith('#') || target.startsWith('javascript:') || target.startsWith('mailto:') || target.startsWith('tel:')) return null;
    if (target.startsWith('//')) {{
      target = 'https:' + target;
    }}
    const base = (document.baseURI && /^https?:\\/\\//i.test(document.baseURI))
      ? document.baseURI
      : {safe_base_js};
    try {{
      const resolved = new URL(target, base);
      if (resolved.protocol === 'http:' || resolved.protocol === 'https:') {{
        return resolved;
      }}
    }} catch (err) {{}}
    return null;
  }}

  function dispatchCrownNav(urlObj, isNewTab) {{
    if (!urlObj) return;
    const urlStr = urlObj.toString();
    if (isNewTab) {{
      window.parent.postMessage({{ type: 'crown:page-open-new-tab', tabId: CROWN_TAB_ID, url: urlStr }}, '*');
    }} else {{
      window.parent.postMessage({{ type: 'crown:page-nav', tabId: CROWN_TAB_ID, url: urlStr, title: document.title || urlObj.hostname }}, '*');
    }}
  }}

  function resolveSafeLink(el) {{
    if (!el || !el.closest) return null;
    const a = el.closest('a[href], area[href]');
    if (a) {{
      const rawHref = a.getAttribute('href') || '';
      return normalizeCandidateUrl(rawHref);
    }}
    const dataLink = el.closest('[data-href], [data-url]');
    if (dataLink) {{
      const rawData = dataLink.getAttribute('data-href') || dataLink.getAttribute('data-url') || '';
      return normalizeCandidateUrl(rawData);
    }}
    return null;
  }}

  function handleFormSubmission(form) {{
    if (!form || (form.method && form.method.toLowerCase() === 'post')) return false;
    try {{
      const rawAction = form.getAttribute('action') || '';
      const actionUrl = normalizeCandidateUrl(rawAction) || normalizeCandidateUrl(window.location.href) || normalizeCandidateUrl({safe_base_js});
      if (!actionUrl) return false;

      const elements = form.elements || [];
      for (let i = 0; i < elements.length; i++) {{
        const el = elements[i];
        if (!el || !el.name || el.disabled) continue;
        const type = (el.type || '').toLowerCase();
        if ((type === 'radio' || type === 'checkbox') && !el.checked) continue;
        if (type === 'submit' || type === 'button' || type === 'reset' || type === 'file' || type === 'image') continue;
        if (el.value !== undefined && el.value !== null) {{
          actionUrl.searchParams.set(el.name, el.value);
        }}
      }}
      const targetAttr = (form.getAttribute('target') || '').toLowerCase();
      dispatchCrownNav(actionUrl, targetAttr === '_blank');
      return true;
    }} catch (err) {{
      return false;
    }}
  }}

  document.addEventListener('submit', function(e) {{
    const form = e.target;
    if (handleFormSubmission(form)) {{
      e.preventDefault();
      e.stopPropagation();
    }}
  }}, true);

  try {{
    const origFormSubmit = HTMLFormElement.prototype.submit;
    if (origFormSubmit) {{
      HTMLFormElement.prototype.submit = function() {{
        if (handleFormSubmission(this)) {{
          return;
        }}
        return origFormSubmit.apply(this, arguments);
      }};
    }}
  }} catch(e) {{}}

  try {{
    const origAnchorClick = HTMLAnchorElement.prototype.click;
    if (origAnchorClick) {{
      HTMLAnchorElement.prototype.click = function() {{
        const resolved = resolveSafeLink(this);
        if (resolved) {{
          const targetAttr = (this.getAttribute('target') || '').toLowerCase();
          dispatchCrownNav(resolved, targetAttr === '_blank');
          return;
        }}
        return origAnchorClick.apply(this, arguments);
      }};
    }}
  }} catch(e) {{}}

  const origWindowOpen = window.open;
  window.open = function(url, target) {{
    const normalized = normalizeCandidateUrl(String(url || ''));
    if (normalized) {{
      const isNewTab = target !== '_self' && target !== '_top' && target !== '_parent' && Boolean(target);
      dispatchCrownNav(normalized, isNewTab);
      return null;
    }}
    if (origWindowOpen) {{
      return origWindowOpen.apply(this, arguments);
    }}
    return null;
  }};

  const origAssign = window.location.assign;
  if (origAssign) {{
    try {{
      window.location.assign = function(url) {{
        const normalized = normalizeCandidateUrl(String(url || ''));
        if (normalized) {{
          dispatchCrownNav(normalized, false);
        }}
      }};
    }} catch(e) {{}}
  }}
  const origReplace = window.location.replace;
  if (origReplace) {{
    try {{
      window.location.replace = function(url) {{
        const normalized = normalizeCandidateUrl(String(url || ''));
        if (normalized) {{
          dispatchCrownNav(normalized, false);
        }}
      }};
    }} catch(e) {{}}
  }}

  document.addEventListener('click', function(e) {{
    if (autoScrollActive) {{
      stopAutoScroll();
      e.preventDefault();
      return;
    }}
    const resolved = resolveSafeLink(e.target);
    if (!resolved) return;
    const a = e.target.closest('a[href], area[href]');
    const targetAttr = (a && a.getAttribute('target') || '').toLowerCase();
    const isNewTab = Boolean(e.ctrlKey || e.metaKey || e.shiftKey || targetAttr === '_blank');
    e.preventDefault();
    e.stopPropagation();
    dispatchCrownNav(resolved, isNewTab);
  }}, true);

  document.addEventListener('auxclick', function(e) {{
    if (e.button !== 1) return;
    const resolved = resolveSafeLink(e.target);
    if (resolved) {{
      e.preventDefault();
      e.stopPropagation();
      dispatchCrownNav(resolved, true);
    }}
  }}, true);

  // Middle-Click (Scroll-Click) Mouse-Movement Auto-Scroll Engine
  let autoScrollActive = false;
  let autoOriginX = 0;
  let autoOriginY = 0;
  let autoCurX = 0;
  let autoCurY = 0;
  let autoRafId = null;
  let autoMarker = null;

  function stopAutoScroll() {{
    autoScrollActive = false;
    if (autoRafId) {{
      cancelAnimationFrame(autoRafId);
      autoRafId = null;
    }}
    if (autoMarker && autoMarker.parentNode) {{
      autoMarker.parentNode.removeChild(autoMarker);
    }}
    autoMarker = null;
  }}

  function stepAutoScroll() {{
    if (!autoScrollActive) return;
    const dx = autoCurX - autoOriginX;
    const dy = autoCurY - autoOriginY;
    const vx = Math.abs(dx) > 8 ? (dx - Math.sign(dx) * 8) * 0.14 : 0;
    const vy = Math.abs(dy) > 8 ? (dy - Math.sign(dy) * 8) * 0.16 : 0;
    if (vx !== 0 || vy !== 0) {{
      window.scrollBy(vx, vy);
    }}
    autoRafId = requestAnimationFrame(stepAutoScroll);
  }}

  document.addEventListener('mousedown', function(e) {{
    try {{ window.parent.postMessage({{ type: 'crown:frame-focus', tabId: CROWN_TAB_ID }}, '*'); }} catch(err) {{}}
    if (e.button === 0) {{
      const cand = resolveSafeLink(e.target);
      if (cand) {{
        setPendingCandidate(cand.toString());
        const isSuggestion = e.target && e.target.closest && e.target.closest('.suggestion-link, .suggestions-dropdown a, [role="option"], [role="listbox"] a');
        if (isSuggestion) {{
          const a = e.target.closest('a[href], area[href]');
          const targetAttr = (a && a.getAttribute('target') || '').toLowerCase();
          const isNewTab = Boolean(e.ctrlKey || e.metaKey || e.shiftKey || targetAttr === '_blank');
          e.preventDefault();
          e.stopPropagation();
          dispatchCrownNav(cand, isNewTab);
          return;
        }}
      }}
    }}
    if (e.button === 1) {{
      if (resolveSafeLink(e.target)) {{
        e.preventDefault();
        return;
      }}
      if (e.target && e.target.closest && e.target.closest('input, textarea, select, button, [contenteditable]')) {{
        return;
      }}
      e.preventDefault();
      if (autoScrollActive) {{
        stopAutoScroll();
        return;
      }}
      autoScrollActive = true;
      autoOriginX = e.clientX;
      autoOriginY = e.clientY;
      autoCurX = e.clientX;
      autoCurY = e.clientY;

      autoMarker = document.createElement('div');
      autoMarker.style.cssText = 'position:fixed;z-index:2147483647;width:26px;height:26px;border-radius:50%;background:#141519;color:#e6ca85;border:1.5px solid #e6ca85;box-shadow:0 4px 12px rgba(0,0,0,0.55);display:flex;align-items:center;justify-content:center;pointer-events:none;transform:translate(-50%,-50%);left:' + autoOriginX + 'px;top:' + autoOriginY + 'px;';
      autoMarker.innerHTML = '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="m7 9 5-5 5 5"/><path d="m7 15 5 5 5-5"/><circle cx="12" cy="12" r="1.5" fill="currentColor"/></svg>';
      document.documentElement.appendChild(autoMarker);
      autoRafId = requestAnimationFrame(stepAutoScroll);
    }} else if (autoScrollActive) {{
      stopAutoScroll();
    }}
  }}, true);

  window.addEventListener('mousemove', function(e) {{
    if (!autoScrollActive) return;
    autoCurX = e.clientX;
    autoCurY = e.clientY;
  }}, true);

  window.addEventListener('wheel', function() {{
    if (autoScrollActive) stopAutoScroll();
  }}, {{ passive: true }});

  window.addEventListener('keydown', function(e) {{
    if (autoScrollActive && e.key === 'Escape') stopAutoScroll();
    if (e.key === 'F12' || ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === 'i')) {{
      e.preventDefault();
      try {{ window.parent.postMessage({{ type: 'crown:toggle-devtools', tabId: CROWN_TAB_ID }}, '*'); }} catch(err) {{}}
      return;
    }}
    if (e.key === 'Enter' && !e.shiftKey && !e.altKey) {{
      const tgt = e.target;
      if (tgt && tgt.tagName === 'INPUT') {{
        const inputType = (tgt.type || 'text').toLowerCase();
        if (inputType === 'text' || inputType === 'search' || inputType === 'url' || tgt.getAttribute('role') === 'combobox' || tgt.getAttribute('role') === 'searchbox') {{
          const activeSugg = document.querySelector('.suggestion-link.active, .suggestions-dropdown a.active, [aria-selected="true"] a[href], [role="option"][aria-selected="true"]');
          if (activeSugg) {{
            const resolvedSugg = resolveSafeLink(activeSugg);
            if (resolvedSugg) {{
              e.preventDefault();
              e.stopPropagation();
              dispatchCrownNav(resolvedSugg, Boolean(e.ctrlKey || e.metaKey));
              return;
            }}
          }}
          const form = tgt.form || (tgt.closest ? tgt.closest('form') : null);
          if (form && handleFormSubmission(form)) {{
            e.preventDefault();
            e.stopPropagation();
            return;
          }}
        }}
      }}
    }}
  }}, true);

  function flushPendingNavOnUnload() {{
    if (pendingCandidateUrl) {{
      const targetUrl = pendingCandidateUrl;
      pendingCandidateUrl = null;
      try {{
        window.parent.postMessage({{
          type: 'crown:page-nav',
          tabId: CROWN_TAB_ID,
          url: targetUrl,
          title: document.title || ''
        }}, '*');
      }} catch (err) {{}}
    }}
  }}
  window.addEventListener('beforeunload', flushPendingNavOnUnload, {{ passive: true }});
  window.addEventListener('pagehide', flushPendingNavOnUnload, {{ passive: true }});

  window.addEventListener('DOMContentLoaded', function() {{
    notifyUrlChange();
    try {{
      if (document.title) {{
        const titleUrl = virtualCurrentUrl || ((document.baseURI && /^https?:\\/\\//i.test(document.baseURI)) ? document.baseURI : {safe_base_js});
        window.parent.postMessage({{ type: 'crown:page-title', tabId: CROWN_TAB_ID, title: document.title, url: titleUrl }}, '*');
      }}
    }} catch (e) {{}}
    try {{
      {safe_ext_js}
    }} catch (extErr) {{
      console.warn('[Crown Extension Sandbox]', extErr);
    }}
  }});
  window.addEventListener('load', notifyUrlChange, {{ passive: true }});
}})();
</script>"#
    )
}

fn is_valid_cookie_domain(specified_domain: &str, origin_host: &str) -> bool {
    let clean_spec = specified_domain.trim().trim_start_matches('.').to_lowercase();
    let clean_origin = origin_host.trim().trim_start_matches('.').to_lowercase();

    if clean_spec.is_empty() || clean_origin.is_empty() {
        return false;
    }

    if clean_spec.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }

    if clean_origin.parse::<std::net::IpAddr>().is_ok() {
        return clean_spec == clean_origin;
    }

    if !clean_spec.contains('.') {
        return false;
    }

    clean_origin == clean_spec || clean_origin.ends_with(&format!(".{}", clean_spec))
}

pub fn parse_and_commit_cookies(
    headers: &reqwest::header::HeaderMap,
    origin_host: &str,
    is_https: bool,
    cookie_jar: &cookie_jar::SystemCookieJar,
) {
    let origin_clean = origin_host.trim().trim_end_matches('.').to_lowercase();
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(cookie_str) = val.to_str() {
            let parts: Vec<&str> = cookie_str.split(';').map(|s| s.trim()).collect();
            if let Some(first) = parts.first() {
                if let Some((name, value)) = first.split_once('=') {
                    let trimmed_name = name.trim();
                    if trimmed_name.is_empty() {
                        continue;
                    }
                    let mut domain = origin_clean.clone();
                    let mut has_domain_attr = false;
                    let mut path = "/".to_string();
                    let mut secure = false;
                    let mut http_only = false;

                    for part in &parts[1..] {
                        let lower = part.to_ascii_lowercase();
                        if let Some((k, v)) = part.split_once('=') {
                            let kl = k.trim().to_ascii_lowercase();
                            if kl == "domain" {
                                has_domain_attr = true;
                                let candidate = v.trim().trim_start_matches('.').to_string();
                                if is_valid_cookie_domain(&candidate, &origin_clean) {
                                    domain = candidate.to_lowercase();
                                } else {
                                    domain = origin_clean.clone();
                                }
                            } else if kl == "path" {
                                path = v.trim().to_string();
                            }
                        } else if lower == "secure" {
                            secure = true;
                        } else if lower == "httponly" {
                            http_only = true;
                        }
                    }

                    // RFC 6265bis security invariants:
                    // 1) Non-HTTPS origins cannot set Secure cookies.
                    if !is_https && secure {
                        continue;
                    }
                    // 2) __Secure- prefix requires Secure + HTTPS origin.
                    if trimmed_name.starts_with("__Secure-") && (!is_https || !secure) {
                        continue;
                    }
                    // 3) __Host- prefix requires Secure + HTTPS origin, Path=/, and no Domain attribute.
                    if trimmed_name.starts_with("__Host-")
                        && (!is_https || !secure || has_domain_attr || path != "/")
                    {
                        continue;
                    }

                    let cookie_domain = domain.clone();
                    cookie_jar.commit_cookie(
                        &domain,
                        cookie_jar::CookieInfo {
                            name: trimmed_name.to_string(),
                            value: value.trim().to_string(),
                            domain: cookie_domain,
                            path,
                            secure,
                            http_only,
                        },
                    );
                }
            }
        }
    }
}

// Fetch a webpage through Rust reqwest, stripping X-Frame-Options & CSP frame-ancestors and injecting Crown Shield
#[tauri::command]
async fn fetch_page_with_shield(
    webview: tauri::Webview,
    url: String,
    shield_enabled: bool,
    cosmetic_css: String,
    accept_language: Option<String>,
    send_gpc: Option<bool>,
    extension_js: Option<String>,
    tab_id: Option<String>,
    cookie_jar: tauri::State<'_, cookie_jar::SystemCookieJar>,
) -> Result<ProxiedPageResponse, String> {
    require_shell_webview(&webview)?;
    let parsed = Url::parse(url.trim()).map_err(|e| format!("Invalid URL: {}", e))?;
    let scheme = parsed.scheme().to_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err("Only http:// and https:// URLs are supported".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Embedded credentials are not allowed".to_string());
    }
    let host = parsed.host_str().unwrap_or("");
    if is_restricted_network_host_async(host).await {
        return Err("Restricted local/private network address".to_string());
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    if is_unsafe_network_port(port) {
        return Err("Target port is blocked for security reasons".to_string());
    }

    let eval = evaluate_url_internal(parsed.as_str());
    if shield_enabled && eval.blocked {
        return Err(format!("Blocked by Crown Shield ({})", eval.reason.unwrap_or_default()));
    }

    let mut req = get_shield_client()
        .get(parsed.as_str())
        .header(
            reqwest::header::ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
        )
        .header("Sec-Ch-Ua", "\"Chromium\";v=\"130\", \"Google Chrome\";v=\"130\", \"Not?A_Brand\";v=\"99\"")
        .header("Sec-Ch-Ua-Mobile", "?0")
        .header("Sec-Ch-Ua-Platform", "\"Windows\"")
        .header("Sec-Fetch-Dest", "document")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Site", "none")
        .header("Sec-Fetch-User", "?1")
        .header("Upgrade-Insecure-Requests", "1");

    // Strict ASCII validation for custom Accept-Language header to prevent CRLF / header injection
    let mut lang_set = false;
    if let Some(raw_lang) = accept_language {
        let trimmed = raw_lang.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= 48
            && trimmed.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ',' | ';' | '=' | '.'))
        {
            req = req.header(reqwest::header::ACCEPT_LANGUAGE, trimmed);
            lang_set = true;
        }
    }
    if !lang_set {
        req = req.header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9");
    }

    if send_gpc.unwrap_or(true) {
        req = req.header("DNT", "1").header("Sec-GPC", "1");
    }

    let mut resp = req
        .send()
        .await
        .map_err(|e| e.to_string())?;

    // VULN-03 Anti-DNS Rebinding Guard: verify actual connected socket IP & port
    if let Some(remote_addr) = resp.remote_addr() {
        if is_restricted_ip(remote_addr.ip()) || is_unsafe_network_port(remote_addr.port()) {
            return Err("Blocked DNS rebinding to restricted network socket".to_string());
        }
    }

    // SEC-02: Post-redirect scheme & host verification
    let final_scheme = resp.url().scheme().to_lowercase();
    if final_scheme != "https" && final_scheme != "http" {
        return Err("Redirected to unsupported URL scheme".to_string());
    }
    if let Some(final_host) = resp.url().host_str() {
        if is_restricted_network_host_async(final_host).await {
            return Err("Redirected to restricted network address".to_string());
        }
    }

    let status = resp.status().as_u16();
    let final_url = resp.url().to_string();

    if let Some(final_host) = resp.url().host_str() {
        parse_and_commit_cookies(resp.headers(), final_host, final_scheme == "https", &cookie_jar);
    }

    // Fast O(1) Content-Type check: reject binary/media streams so only HTML/XHTML documents are buffered
    if let Some(ct) = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
        let ct_lower = ct.to_ascii_lowercase();
        if !ct_lower.contains("text/html") && !ct_lower.contains("application/xhtml+xml") && !ct_lower.starts_with("text/plain") {
            return Err(format!("Non-HTML content-type ({})", ct_lower));
        }
    }

    // Fast O(1) Content-Length check before streaming
    if let Some(len) = resp.content_length() {
        if len > MAX_HTML_BYTES as u64 {
            return Err("HTML response exceeds 5 MB limit".to_string());
        }
    }

    let init_cap = resp
        .content_length()
        .map(|l| (l as usize).min(MAX_HTML_BYTES))
        .unwrap_or(64 * 1024);
    let mut body_bytes = Vec::with_capacity(init_cap);

    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if body_bytes.len() + chunk.len() > MAX_HTML_BYTES {
            return Err("HTML stream exceeded 5 MB safety limit".to_string());
        }
        body_bytes.extend_from_slice(&chunk);
    }

    let raw_html = String::from_utf8_lossy(&body_bytes).into_owned();
    let injection = build_shield_injection(
        &final_url,
        shield_enabled,
        &cosmetic_css,
        extension_js.as_deref().unwrap_or(""),
        tab_id.as_deref().unwrap_or(""),
    );

    // Zero-allocation, UTF-8 safe ASCII byte-window search for <head> or <head ...>
    let head_insert_at = raw_html
        .as_bytes()
        .windows(5)
        .position(|w| w.eq_ignore_ascii_case(b"<head"))
        .and_then(|start| {
            let after_tag = raw_html.as_bytes().get(start + 5)?;
            if *after_tag == b'>' {
                Some(start + 6)
            } else if after_tag.is_ascii_whitespace() {
                raw_html[start + 5..]
                    .find('>')
                    .map(|rel_end| start + 5 + rel_end + 1)
            } else {
                None
            }
        });

    let html = if let Some(insert_at) = head_insert_at {
        let mut combined = String::with_capacity(raw_html.len() + injection.len());
        combined.push_str(&raw_html[..insert_at]);
        combined.push_str(&injection);
        combined.push_str(&raw_html[insert_at..]);
        combined
    } else {
        let mut combined = String::with_capacity(raw_html.len() + injection.len());
        combined.push_str(&injection);
        combined.push_str(&raw_html);
        combined
    };

    Ok(ProxiedPageResponse {
        html,
        final_url,
        status,
    })
}

fn is_forbidden_filename_char(c: char) -> bool {
    matches!(
        c,
        '/' | '\\'
            | ':'
            | '*'
            | '?'
            | '"'
            | '<'
            | '>'
            | '|'
            | '\0'..='\x1f'
            | '\x7f'
            | '\u{061C}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

pub fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !is_forbidden_filename_char(*c))
        .collect();
    let trim_edges = |s: &str| -> String {
        s.trim_matches(|c: char| c.is_whitespace() || c == '.')
            .to_string()
    };
    let mut trimmed = trim_edges(&cleaned);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "crown-download.bin".to_string();
    }

    // Windows reserved DOS device names (including CONIN$, CONOUT$, COM0..9, LPT0..9, with whitespace before dot)
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let is_reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" |
        "COM0" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9" |
        "LPT0" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    );
    if is_reserved {
        trimmed = format!("crown-{}", trimmed);
    }

    // Truncate to <= 180 chars while preserving short extension and re-trimming trailing dots/spaces
    if trimmed.chars().count() > 180 {
        if let Some(dot_idx) = trimmed.rfind('.') {
            let ext = &trimmed[dot_idx..];
            let ext_len = ext.chars().count();
            if ext_len > 1 && ext_len <= 16 {
                let keep_stem: String = trimmed[..dot_idx]
                    .chars()
                    .take(180 - ext_len)
                    .collect();
                let clean_stem = keep_stem.trim_end_matches(|c: char| c.is_whitespace() || c == '.');
                trimmed = if clean_stem.is_empty() {
                    format!("crown-download{}", ext)
                } else {
                    format!("{}{}", clean_stem, ext)
                };
            } else {
                trimmed = trimmed.chars().take(180).collect();
            }
        } else {
            trimmed = trimmed.chars().take(180).collect();
        }
    }

    trimmed = trim_edges(&trimmed);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "crown-download.bin".to_string();
    }
    trimmed
}

fn resolve_downloads_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    if let Ok(user_profile) = std::env::var("USERPROFILE") {
        let home_dir = PathBuf::from(&user_profile);
        if home_dir.is_dir() {
            let p = home_dir.join("Downloads");
            if p.is_dir() || std::fs::create_dir_all(&p).is_ok() {
                return Ok(p);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home_dir = PathBuf::from(&home);
        if home_dir.is_dir() {
            let p = home_dir.join("Downloads");
            if p.is_dir() || std::fs::create_dir_all(&p).is_ok() {
                return Ok(p);
            }
        }
    }
    // Never fall back to world-writable /tmp; use a private owner-only folder under app_data_dir.
    let base = app
        .path()
        .app_data_dir()
        .map_err(|_| "Could not resolve a private Downloads directory".to_string())?;
    let private_dl = base.join("downloads");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if let Ok(meta) = std::fs::symlink_metadata(&private_dl) {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err("Refusing unsafe private Downloads directory".to_string());
            }
            let _ = std::fs::set_permissions(&private_dl, std::fs::Permissions::from_mode(0o700));
        } else {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&private_dl)
                .map_err(|e| format!("Failed to create private Downloads directory: {}", e))?;
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(&private_dl)
            .map_err(|e| format!("Failed to create private Downloads directory: {}", e))?;
    }
    Ok(private_dl)
}

fn path_slot_occupied(path: &Path) -> bool {
    // symlink_metadata detects dangling symlinks as occupied (unlike Path::exists()).
    std::fs::symlink_metadata(path).is_ok()
}

// Prevent overwriting existing files or symlinks in Downloads by appending " (1)", " (2)", etc.
fn resolve_unique_download_path(dir: &Path, filename: &str) -> (String, PathBuf) {
    let part_for = |p: &Path| {
        let mut os = p.as_os_str().to_os_string();
        os.push(".crownpart");
        PathBuf::from(os)
    };
    let initial = dir.join(filename);
    if !path_slot_occupied(&initial) && !path_slot_occupied(&part_for(&initial)) {
        return (filename.to_string(), initial);
    }

    let path_obj = Path::new(filename);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("crown-download");
    let ext = path_obj.extension().and_then(|e| e.to_str()).unwrap_or("");

    for i in 1..=999 {
        let candidate_name = if ext.is_empty() {
            format!("{} ({})", stem, i)
        } else {
            format!("{} ({}).{}", stem, i, ext)
        };
        let candidate_path = dir.join(&candidate_name);
        if !path_slot_occupied(&candidate_path) && !path_slot_occupied(&part_for(&candidate_path)) {
            return (candidate_name, candidate_path);
        }
    }

    let mut rand_bytes = [0u8; 6];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut rand_bytes);
    let suffix = hex::encode(rand_bytes);
    let fallback_name = if ext.is_empty() {
        format!("{}-{}", stem, suffix)
    } else {
        format!("{}-{}.{}", stem, suffix, ext)
    };
    let fallback_path = dir.join(&fallback_name);
    (fallback_name, fallback_path)
}

/// Strictly parses RFC 9110 `Content-Range: bytes <start>-<end>/<total|*>` headers (case-insensitive unit).
/// Returns `Some((start, end, total_opt))` only if well-formed, `start <= end`, and `end < total`.
pub fn parse_content_range_header(header_val: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = header_val.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes ") {
        return None;
    }
    let rest = trimmed[6..].trim();
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_str, end_str) = range_part.split_once('-')?;
    let start: u64 = start_str.trim().parse().ok()?;
    let end: u64 = end_str.trim().parse().ok()?;
    if start > end {
        return None;
    }
    let total_opt = if total_part.trim() == "*" {
        None
    } else {
        let t: u64 = total_part.trim().parse().ok()?;
        if end >= t {
            return None;
        }
        Some(t)
    };
    Some((start, end, total_opt))
}

fn generate_random_download_id() -> String {
    let mut bytes = [0u8; 16];
    if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).is_ok() {
        return format!("dl-{}", hex::encode(bytes));
    }
    format!(
        "dl-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(1)
    )
}

fn sanitize_download_id(raw: Option<&str>) -> String {
    if let Some(id) = raw {
        let trimmed = id.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= 64
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return trimmed.to_string();
        }
    }
    generate_random_download_id()
}

const MAX_ACTIVE_DOWNLOADS: usize = 16;
const MAX_DOWNLOAD_REDIRECTS: usize = 8;

struct ActiveDownloadEntry {
    owner_window_label: String,
    url: String,
    final_filename: String,
    final_path: PathBuf,
    part_path: PathBuf,
    etag: Option<String>,
    last_modified: Option<String>,
    received_bytes: u64,
    total_bytes: Option<u64>,
    pause_flag: Arc<std::sync::atomic::AtomicBool>,
    cancel_flag: Arc<std::sync::atomic::AtomicBool>,
    wake_notify: Arc<tokio::sync::Notify>,
    active: bool,
}

#[derive(Default)]
struct DownloadRegistry(std::sync::Mutex<HashMap<String, ActiveDownloadEntry>>);

impl DownloadRegistry {
    /// Cancels all active downloads owned by a closing window and removes inactive entries
    /// owned by that window (deleting `.crownpart` files outside the mutex lock for Incognito
    /// or non-reusable secondary windows so no transfers or files leak).
    fn cleanup_for_window(&self, owner_window_label: &str, remove_inactive_parts: bool) {
        let mut files_to_delete: Vec<PathBuf> = Vec::new();
        {
            let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
            let mut to_remove: Vec<String> = Vec::new();
            for (id, entry) in guard.iter() {
                if entry.owner_window_label == owner_window_label {
                    if entry.active {
                        entry.cancel_flag.store(true, Ordering::SeqCst);
                        entry.wake_notify.notify_waiters();
                    } else {
                        to_remove.push(id.clone());
                    }
                }
            }
            for id in to_remove {
                if let Some(removed) = guard.remove(&id) {
                    if remove_inactive_parts || owner_window_label != "main" {
                        files_to_delete.push(removed.part_path);
                    }
                }
            }
        }
        for path in files_to_delete {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn is_symlink_path(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn open_part_file_secure(path: &Path, create_new: bool, append: bool) -> Result<std::fs::File, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    if create_new {
        opts.create_new(true);
    } else if append {
        opts.append(true);
    } else {
        opts.create(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(libc_o_nofollow());
    }
    if is_symlink_path(path) {
        return Err("Refusing to open symbolic link as download target".to_string());
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("Failed to open partial download file: {}", e))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Failed to inspect partial download file: {}", e))?;
    if !meta.file_type().is_file() {
        return Err("Partial download target is not a regular file".to_string());
    }
    Ok(file)
}

#[cfg(unix)]
fn libc_o_nofollow() -> i32 {
    #[cfg(target_os = "macos")]
    {
        0x0100 // O_NOFOLLOW on macOS
    }
    #[cfg(target_os = "linux")]
    {
        0o400000 // O_NOFOLLOW on Linux (x86_64/aarch64)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        0
    }
}

/// RAII safety guard ensuring every exit path from `run_resumable_download` marks the entry
/// inactive (or removes it + deletes `.crownpart` if cancelled) — preventing stuck `active=true`.
struct DownloadExitGuard<'a> {
    registry: &'a DownloadRegistry,
    download_id: String,
    part_path: PathBuf,
    cancel_flag: Arc<std::sync::atomic::AtomicBool>,
    completed_or_handled: bool,
}

impl<'a> Drop for DownloadExitGuard<'a> {
    fn drop(&mut self) {
        if self.completed_or_handled {
            return;
        }
        if self.cancel_flag.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&self.part_path);
            if let Ok(mut g) = self.registry.0.lock() {
                g.remove(&self.download_id);
            }
        } else if let Ok(mut g) = self.registry.0.lock() {
            if let Some(entry) = g.get_mut(&self.download_id) {
                entry.active = false;
            }
        }
    }
}

enum ControlOrResult<T> {
    Signaled,
    Ready(T),
}

/// Races an async download I/O future against `pause_flag`/`cancel_flag` + `wake_notify`
/// without requiring `tokio/macros`. Registers the waiter before re-checking flags to avoid lost wakeups.
async fn race_download_control<F: std::future::Future>(
    fut: F,
    wake_notify: &tokio::sync::Notify,
    pause_flag: &std::sync::atomic::AtomicBool,
    cancel_flag: &std::sync::atomic::AtomicBool,
) -> ControlOrResult<F::Output> {
    use std::future::Future;
    let mut fut = std::pin::pin!(fut);
    let mut notified = std::pin::pin!(wake_notify.notified());
    std::future::poll_fn(|cx| {
        // Register waiter first, then check flags to guarantee no lost wakeup
        let woke = notified.as_mut().poll(cx).is_ready();
        if cancel_flag.load(Ordering::SeqCst) || pause_flag.load(Ordering::SeqCst) {
            return std::task::Poll::Ready(ControlOrResult::Signaled);
        }
        if woke {
            notified.set(wake_notify.notified());
            let _ = notified.as_mut().poll(cx);
            if cancel_flag.load(Ordering::SeqCst) || pause_flag.load(Ordering::SeqCst) {
                return std::task::Poll::Ready(ControlOrResult::Signaled);
            }
        }
        if let std::task::Poll::Ready(val) = fut.as_mut().poll(cx) {
            return std::task::Poll::Ready(ControlOrResult::Ready(val));
        }
        std::task::Poll::Pending
    })
    .await
}

async fn validate_download_url(raw: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw.trim()).map_err(|e| format!("Invalid download URL: {}", e))?;
    let scheme = parsed.scheme().to_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err("Only http:// and https:// downloads are allowed".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Embedded credentials are not allowed".to_string());
    }
    if let Some(host) = parsed.host_str() {
        if is_restricted_network_host_async(host).await {
            return Err("Restricted network host".to_string());
        }
    } else {
        return Err("Download URL missing host".to_string());
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    if is_unsafe_network_port(port) {
        return Err("Target port is blocked for security reasons".to_string());
    }
    Ok(parsed)
}

async fn run_resumable_download(
    webview: &tauri::Webview,
    registry: &DownloadRegistry,
    download_id: String,
    url: String,
    final_filename: String,
    final_path: PathBuf,
    part_path: PathBuf,
    resume_offset: u64,
    if_range_validator: Option<String>,
    pause_flag: Arc<std::sync::atomic::AtomicBool>,
    cancel_flag: Arc<std::sync::atomic::AtomicBool>,
    wake_notify: Arc<tokio::sync::Notify>,
) -> Result<DownloadResult, String> {
    let mut exit_guard = DownloadExitGuard {
        registry,
        download_id: download_id.clone(),
        part_path: part_path.clone(),
        cancel_flag: Arc::clone(&cancel_flag),
        completed_or_handled: false,
    };

    let mark_inactive = |received: u64, total: Option<u64>, etag: Option<String>, lm: Option<String>| {
        if cancel_flag.load(Ordering::SeqCst) {
            let _ = std::fs::remove_file(&part_path);
            if let Ok(mut g) = registry.0.lock() {
                g.remove(&download_id);
            }
            return;
        }
        if let Ok(mut g) = registry.0.lock() {
            if let Some(entry) = g.get_mut(&download_id) {
                entry.active = false;
                entry.received_bytes = received;
                if total.is_some() {
                    entry.total_bytes = total;
                }
                if etag.is_some() {
                    entry.etag = etag;
                }
                if lm.is_some() {
                    entry.last_modified = lm;
                }
            }
        }
    };

    let finalize_cancelled = |guard: &mut DownloadExitGuard<'_>, received: u64, total: Option<u64>| {
        let _ = std::fs::remove_file(&part_path);
        if let Ok(mut g) = registry.0.lock() {
            g.remove(&download_id);
        }
        guard.completed_or_handled = true;
        emit_shell_webview_event(
            webview,
            serde_json::json!({
                "type": "download-progress",
                "downloadId": download_id,
                "receivedBytes": received,
                "totalBytes": total,
                "state": "cancelled"
            }),
        );
        Ok(DownloadResult {
            download_id: download_id.clone(),
            filename: final_filename.clone(),
            file_path: String::new(),
            received_bytes: received as usize,
            total_bytes: total.unwrap_or(received) as usize,
            status: "cancelled".to_string(),
            resumable: false,
        })
    };

    let initial_url = validate_download_url(&url).await?;
    let initial_origin = initial_url.origin();

    if is_symlink_path(&part_path) || is_symlink_path(&final_path) {
        return Err("Refusing to write download through a symbolic link".to_string());
    }

    let disk_offset: u64 = if resume_offset > 0 && !is_symlink_path(&part_path) {
        std::fs::symlink_metadata(&part_path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| m.len().min(MAX_DOWNLOAD_BYTES as u64))
            .unwrap_or(0)
    } else {
        0
    };

    // Manual async redirect loop (max 8 hops): every hop is SSRF-validated + DNS-pinned + socket-checked
    let mut current_url = initial_url;
    let mut resp_opt: Option<reqwest::Response> = None;
    for hop in 0..=MAX_DOWNLOAD_REDIRECTS {
        if cancel_flag.load(Ordering::Relaxed) {
            return finalize_cancelled(&mut exit_guard, disk_offset, None);
        }
        if pause_flag.load(Ordering::Relaxed) {
            mark_inactive(disk_offset, None, None, None);
            exit_guard.completed_or_handled = true;
            emit_shell_webview_event(
                webview,
                serde_json::json!({
                    "type": "download-progress",
                    "downloadId": download_id,
                    "receivedBytes": disk_offset,
                    "totalBytes": serde_json::Value::Null,
                    "state": "paused"
                }),
            );
            return Ok(DownloadResult {
                download_id,
                filename: final_filename,
                file_path: String::new(),
                received_bytes: disk_offset as usize,
                total_bytes: disk_offset as usize,
                status: "paused".to_string(),
                resumable: true,
            });
        }

        let mut req = get_download_client().get(current_url.as_str());
        if disk_offset > 0 {
            req = req.header("Range", format!("bytes={}-", disk_offset));
            if current_url.origin() == initial_origin {
                if let Some(ref validator) = if_range_validator {
                    if !validator.is_empty() && !validator.contains('\r') && !validator.contains('\n') {
                        req = req.header("If-Range", validator.as_str());
                    }
                }
            }
        }

        let send_res = match race_download_control(
            req.send(),
            &wake_notify,
            &pause_flag,
            &cancel_flag,
        )
        .await
        {
            ControlOrResult::Signaled => {
                if cancel_flag.load(Ordering::SeqCst) {
                    return finalize_cancelled(&mut exit_guard, disk_offset, None);
                }
                mark_inactive(disk_offset, None, None, None);
                exit_guard.completed_or_handled = true;
                emit_shell_webview_event(
                    webview,
                    serde_json::json!({
                        "type": "download-progress",
                        "downloadId": download_id,
                        "receivedBytes": disk_offset,
                        "totalBytes": serde_json::Value::Null,
                        "state": "paused"
                    }),
                );
                return Ok(DownloadResult {
                    download_id,
                    filename: final_filename,
                    file_path: String::new(),
                    received_bytes: disk_offset as usize,
                    total_bytes: disk_offset as usize,
                    status: "paused".to_string(),
                    resumable: true,
                });
            }
            ControlOrResult::Ready(r) => r,
        };

        let r = match send_res {
            Ok(r) => r,
            Err(e) => {
                if cancel_flag.load(Ordering::Relaxed) {
                    return finalize_cancelled(&mut exit_guard, disk_offset, None);
                }
                if pause_flag.load(Ordering::Relaxed) {
                    mark_inactive(disk_offset, None, None, None);
                    exit_guard.completed_or_handled = true;
                    return Ok(DownloadResult {
                        download_id,
                        filename: final_filename,
                        file_path: String::new(),
                        received_bytes: disk_offset as usize,
                        total_bytes: disk_offset as usize,
                        status: "paused".to_string(),
                        resumable: true,
                    });
                }
                mark_inactive(disk_offset, None, None, None);
                exit_guard.completed_or_handled = true;
                if disk_offset > 0 {
                    emit_shell_webview_event(
                        webview,
                        serde_json::json!({
                            "type": "download-progress",
                            "downloadId": download_id,
                            "receivedBytes": disk_offset,
                            "totalBytes": serde_json::Value::Null,
                            "state": "interrupted",
                            "error": e.to_string()
                        }),
                    );
                    return Ok(DownloadResult {
                        download_id,
                        filename: final_filename,
                        file_path: String::new(),
                        received_bytes: disk_offset as usize,
                        total_bytes: disk_offset as usize,
                        status: "interrupted".to_string(),
                        resumable: true,
                    });
                }
                let _ = std::fs::remove_file(&part_path);
                if let Ok(mut g) = registry.0.lock() {
                    g.remove(&download_id);
                }
                return Err(e.to_string());
            }
        };

        // Verify actual connected socket IP & port on EVERY hop (defense-in-depth over SsrfSafeDnsResolver)
        if let Some(remote_addr) = r.remote_addr() {
            if is_restricted_ip(remote_addr.ip()) || is_unsafe_network_port(remote_addr.port()) {
                return Err("Blocked DNS rebinding to restricted network socket".to_string());
            }
        }

        if r.status().is_redirection() {
            if hop >= MAX_DOWNLOAD_REDIRECTS {
                return Err("Too many download redirects".to_string());
            }
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Redirect response missing Location header".to_string())?;
            let next_url = current_url
                .join(loc)
                .map_err(|e| format!("Invalid redirect URL: {}", e))?;
            current_url = validate_download_url(next_url.as_str()).await?;
            continue;
        }

        resp_opt = Some(r);
        break;
    }

    let mut resp = resp_opt.ok_or_else(|| "Download redirect loop did not terminate".to_string())?;

    if cancel_flag.load(Ordering::Relaxed) {
        return finalize_cancelled(&mut exit_guard, disk_offset, None);
    }

    let status = resp.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && disk_offset > 0 {
        let _ = std::fs::remove_file(&part_path);
        if let Ok(mut g) = registry.0.lock() {
            g.remove(&download_id);
        }
        exit_guard.completed_or_handled = true;
        return Err("Remote file range no longer satisfiable; please restart download".to_string());
    }
    if disk_offset == 0 && status != reqwest::StatusCode::OK {
        let _ = std::fs::remove_file(&part_path);
        if let Ok(mut g) = registry.0.lock() {
            g.remove(&download_id);
        }
        exit_guard.completed_or_handled = true;
        return Err(format!("Download failed with HTTP {}", status));
    }
    if disk_offset > 0 && status != reqwest::StatusCode::PARTIAL_CONTENT && status != reqwest::StatusCode::OK {
        mark_inactive(disk_offset, None, None, None);
        exit_guard.completed_or_handled = true;
        return Err(format!("Download resume failed with HTTP {}", status));
    }

    let resp_etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.len() <= 256);
    let resp_lm = resp
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.len() <= 256);

    let (append_mode, mut received_bytes, expected_total, expected_range_end) =
        if disk_offset > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT {
            let cr = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range_header);
            match cr {
                Some((start, end, total_opt)) if start == disk_offset => {
                    let computed_total = total_opt
                        .or_else(|| resp.content_length().map(|rem| disk_offset.saturating_add(rem)));
                    if let Some(t) = computed_total {
                        if t > MAX_DOWNLOAD_BYTES as u64 {
                            mark_inactive(disk_offset, computed_total, resp_etag, resp_lm);
                            exit_guard.completed_or_handled = true;
                            return Err("Download exceeds 250 MB safety limit".to_string());
                        }
                    }
                    (true, disk_offset, computed_total, Some(end))
                }
                _ => {
                    mark_inactive(disk_offset, None, resp_etag, resp_lm);
                    exit_guard.completed_or_handled = true;
                    return Err("Server returned mismatched Content-Range on resume".to_string());
                }
            }
        } else {
            let total_opt = resp.content_length();
            if let Some(t) = total_opt {
                if t > MAX_DOWNLOAD_BYTES as u64 {
                    let _ = std::fs::remove_file(&part_path);
                    if let Ok(mut g) = registry.0.lock() {
                        g.remove(&download_id);
                    }
                    exit_guard.completed_or_handled = true;
                    return Err("Download exceeds 250 MB safety limit".to_string());
                }
            }
            (false, 0u64, total_opt, None)
        };

    let mut file = open_part_file_secure(&part_path, false, append_mode)?;

    let mut last_emit = Instant::now();
    let mut bytes_since_emit: u64 = 0;

    emit_shell_webview_event(
        webview,
        serde_json::json!({
            "type": "download-progress",
            "downloadId": download_id,
            "receivedBytes": received_bytes,
            "totalBytes": expected_total,
            "state": "downloading"
        }),
    );

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            drop(file);
            return finalize_cancelled(&mut exit_guard, received_bytes, expected_total);
        }

        if pause_flag.load(Ordering::Relaxed) {
            let _ = file.flush();
            drop(file);
            mark_inactive(received_bytes, expected_total, resp_etag, resp_lm);
            exit_guard.completed_or_handled = true;
            emit_shell_webview_event(
                webview,
                serde_json::json!({
                    "type": "download-progress",
                    "downloadId": download_id,
                    "receivedBytes": received_bytes,
                    "totalBytes": expected_total,
                    "state": "paused"
                }),
            );
            return Ok(DownloadResult {
                download_id,
                filename: final_filename,
                file_path: String::new(),
                received_bytes: received_bytes as usize,
                total_bytes: expected_total.unwrap_or(received_bytes) as usize,
                status: "paused".to_string(),
                resumable: true,
            });
        }

        let next_chunk = match race_download_control(
            resp.chunk(),
            &wake_notify,
            &pause_flag,
            &cancel_flag,
        )
        .await
        {
            ControlOrResult::Signaled => continue,
            ControlOrResult::Ready(c) => c,
        };

        match next_chunk {
            Ok(Some(chunk)) => {
                received_bytes = received_bytes.saturating_add(chunk.len() as u64);
                if received_bytes > MAX_DOWNLOAD_BYTES as u64 {
                    drop(file);
                    let _ = std::fs::remove_file(&part_path);
                    if let Ok(mut g) = registry.0.lock() {
                        g.remove(&download_id);
                    }
                    exit_guard.completed_or_handled = true;
                    return Err("Download exceeded 250 MB safety limit".to_string());
                }
                if let Err(e) = file.write_all(&chunk) {
                    drop(file);
                    mark_inactive(received_bytes, expected_total, resp_etag, resp_lm);
                    exit_guard.completed_or_handled = true;
                    return Err(format!("Failed while writing download: {}", e));
                }
                bytes_since_emit = bytes_since_emit.saturating_add(chunk.len() as u64);
                if bytes_since_emit >= 128 * 1024 || last_emit.elapsed() >= Duration::from_millis(120) {
                    bytes_since_emit = 0;
                    last_emit = Instant::now();
                    emit_shell_webview_event(
                        webview,
                        serde_json::json!({
                            "type": "download-progress",
                            "downloadId": download_id,
                            "receivedBytes": received_bytes,
                            "totalBytes": expected_total,
                            "state": "downloading"
                        }),
                    );
                }
            }
            Ok(None) => break,
            Err(net_err) => {
                let _ = file.flush();
                drop(file);
                if cancel_flag.load(Ordering::Relaxed) {
                    return finalize_cancelled(&mut exit_guard, received_bytes, expected_total);
                }
                if pause_flag.load(Ordering::Relaxed) {
                    mark_inactive(received_bytes, expected_total, resp_etag, resp_lm);
                    exit_guard.completed_or_handled = true;
                    emit_shell_webview_event(
                        webview,
                        serde_json::json!({
                            "type": "download-progress",
                            "downloadId": download_id,
                            "receivedBytes": received_bytes,
                            "totalBytes": expected_total,
                            "state": "paused"
                        }),
                    );
                    return Ok(DownloadResult {
                        download_id,
                        filename: final_filename,
                        file_path: String::new(),
                        received_bytes: received_bytes as usize,
                        total_bytes: expected_total.unwrap_or(received_bytes) as usize,
                        status: "paused".to_string(),
                        resumable: true,
                    });
                }
                // Network dropped mid-stream: preserve .crownpart on disk for seamless HTTP Range resume!
                mark_inactive(received_bytes, expected_total, resp_etag, resp_lm);
                exit_guard.completed_or_handled = true;
                emit_shell_webview_event(
                    webview,
                    serde_json::json!({
                        "type": "download-progress",
                        "downloadId": download_id,
                        "receivedBytes": received_bytes,
                        "totalBytes": expected_total,
                        "state": "interrupted",
                        "error": net_err.to_string()
                    }),
                );
                return Ok(DownloadResult {
                    download_id,
                    filename: final_filename,
                    file_path: String::new(),
                    received_bytes: received_bytes as usize,
                    total_bytes: expected_total.unwrap_or(received_bytes) as usize,
                    status: "interrupted".to_string(),
                    resumable: true,
                });
            }
        }
    }

    let _ = file.flush();
    drop(file);

    // Check cancellation one final time before committing the file to disk
    if cancel_flag.load(Ordering::Relaxed) {
        return finalize_cancelled(&mut exit_guard, received_bytes, expected_total);
    }

    // Verify transfer completeness (prevent truncated 206 sub-range or premature EOF from finalizing as completed)
    let is_truncated = expected_total.map_or(false, |t| received_bytes < t)
        || expected_range_end.map_or(false, |end| received_bytes < end.saturating_add(1));
    if is_truncated {
        mark_inactive(received_bytes, expected_total, resp_etag, resp_lm);
        exit_guard.completed_or_handled = true;
        emit_shell_webview_event(
            webview,
            serde_json::json!({
                "type": "download-progress",
                "downloadId": download_id,
                "receivedBytes": received_bytes,
                "totalBytes": expected_total,
                "state": "interrupted",
                "error": "Transfer ended early before reaching expected file size"
            }),
        );
        return Ok(DownloadResult {
            download_id,
            filename: final_filename,
            file_path: String::new(),
            received_bytes: received_bytes as usize,
            total_bytes: expected_total.unwrap_or(received_bytes) as usize,
            status: "interrupted".to_string(),
            resumable: true,
        });
    }

    if is_symlink_path(&part_path) || is_symlink_path(&final_path) {
        let _ = std::fs::remove_file(&part_path);
        if let Ok(mut g) = registry.0.lock() {
            g.remove(&download_id);
        }
        exit_guard.completed_or_handled = true;
        return Err("Refusing to finalize download through a symbolic link".to_string());
    }

    let (resolved_name, resolved_final_path) = if path_slot_occupied(&final_path) {
        resolve_unique_download_path(
            final_path.parent().unwrap_or_else(|| Path::new(".")),
            &final_filename,
        )
    } else {
        (final_filename.clone(), final_path.clone())
    };

    if is_symlink_path(&resolved_final_path) {
        let _ = std::fs::remove_file(&part_path);
        if let Ok(mut g) = registry.0.lock() {
            g.remove(&download_id);
        }
        exit_guard.completed_or_handled = true;
        return Err("Refusing to finalize download over a symbolic link".to_string());
    }

    std::fs::rename(&part_path, &resolved_final_path).map_err(|e| {
        mark_inactive(received_bytes, expected_total, resp_etag.clone(), resp_lm.clone());
        exit_guard.completed_or_handled = true;
        format!("Failed to finalize downloaded file: {}", e)
    })?;

    if let Ok(mut g) = registry.0.lock() {
        g.remove(&download_id);
    }
    exit_guard.completed_or_handled = true;

    emit_shell_webview_event(
        webview,
        serde_json::json!({
            "type": "download-progress",
            "downloadId": download_id,
            "receivedBytes": received_bytes,
            "totalBytes": received_bytes,
            "state": "completed"
        }),
    );

    Ok(DownloadResult {
        download_id,
        filename: resolved_name,
        file_path: resolved_final_path.to_string_lossy().to_string(),
        received_bytes: received_bytes as usize,
        total_bytes: received_bytes as usize,
        status: "completed".to_string(),
        resumable: false,
    })
}

#[tauri::command]
async fn download_file_native(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    url: String,
    suggested_name: String,
    download_id: Option<String>,
    registry: tauri::State<'_, DownloadRegistry>,
) -> Result<DownloadResult, String> {
    require_shell_webview(&webview)?;
    let owner_window_label = webview.window().label().to_string();
    let dl_id = sanitize_download_id(download_id.as_deref());
    let base_filename = sanitize_filename(&suggested_name);
    let target_dir = resolve_downloads_dir(&app)?;

    let pause_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wake_notify = Arc::new(tokio::sync::Notify::new());

    // Atomically check concurrency cap, reject duplicate IDs, and reserve .crownpart on disk under mutex
    let (final_filename, dest_path, part_path) = {
        let mut guard = registry.0.lock().unwrap_or_else(|p| p.into_inner());
        if guard.contains_key(&dl_id) {
            return Err("Download ID already exists".to_string());
        }
        let active_count = guard.values().filter(|v| v.active).count();
        if active_count >= MAX_ACTIVE_DOWNLOADS {
            return Err("Too many concurrent downloads active".to_string());
        }
        if guard.len() >= 64 {
            let stale_ids: Vec<String> = guard
                .iter()
                .filter(|(_, v)| !v.active)
                .map(|(k, _)| k.clone())
                .collect();
            for stale_id in stale_ids {
                if let Some(removed) = guard.remove(&stale_id) {
                    let _ = std::fs::remove_file(removed.part_path);
                }
            }
        }

        let (fname, dpath) = resolve_unique_download_path(&target_dir, &base_filename);
        let mut part_os = dpath.as_os_str().to_os_string();
        part_os.push(".crownpart");
        let ppath = PathBuf::from(part_os);

        // Atomic create_new(true) reservation eliminates concurrent same-filename & TOCTOU symlink races
        let _reserved = open_part_file_secure(&ppath, true, false)?;

        guard.insert(
            dl_id.clone(),
            ActiveDownloadEntry {
                owner_window_label,
                url: url.clone(),
                final_filename: fname.clone(),
                final_path: dpath.clone(),
                part_path: ppath.clone(),
                etag: None,
                last_modified: None,
                received_bytes: 0,
                total_bytes: None,
                pause_flag: Arc::clone(&pause_flag),
                cancel_flag: Arc::clone(&cancel_flag),
                wake_notify: Arc::clone(&wake_notify),
                active: true,
            },
        );
        (fname, dpath, ppath)
    };

    run_resumable_download(
        &webview,
        &registry,
        dl_id,
        url,
        final_filename,
        dest_path,
        part_path,
        0,
        None,
        pause_flag,
        cancel_flag,
        wake_notify,
    )
    .await
}

#[tauri::command]
fn pause_download_native(
    webview: tauri::Webview,
    download_id: String,
    registry: tauri::State<'_, DownloadRegistry>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let caller_win = webview.window().label().to_string();
    let guard = registry.0.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(entry) = guard.get(download_id.trim()) {
        if entry.owner_window_label != caller_win {
            return Err("Download belongs to another window".to_string());
        }
        entry.pause_flag.store(true, Ordering::SeqCst);
        entry.wake_notify.notify_waiters();
    }
    Ok(())
}

#[tauri::command]
async fn resume_download_native(
    webview: tauri::Webview,
    download_id: String,
    registry: tauri::State<'_, DownloadRegistry>,
) -> Result<DownloadResult, String> {
    require_shell_webview(&webview)?;
    let caller_win = webview.window().label().to_string();
    let dl_id = sanitize_download_id(Some(&download_id));

    let (
        url,
        final_filename,
        final_path,
        part_path,
        resume_offset,
        validator,
        pause_flag,
        cancel_flag,
        wake_notify,
    ) = {
        let mut guard = registry.0.lock().unwrap_or_else(|p| p.into_inner());
        let active_count = guard.values().filter(|v| v.active).count();
        if active_count >= MAX_ACTIVE_DOWNLOADS {
            return Err("Too many concurrent downloads active".to_string());
        }
        let entry = guard
            .get_mut(&dl_id)
            .ok_or_else(|| "Download cannot be resumed (entry not found)".to_string())?;
        if entry.owner_window_label != caller_win {
            return Err("Download belongs to another window".to_string());
        }
        if entry.active {
            return Err("Download is already active".to_string());
        }
        entry.pause_flag.store(false, Ordering::Relaxed);
        entry.cancel_flag.store(false, Ordering::Relaxed);
        entry.active = true;
        let validator = entry.etag.clone().or_else(|| entry.last_modified.clone());
        (
            entry.url.clone(),
            entry.final_filename.clone(),
            entry.final_path.clone(),
            entry.part_path.clone(),
            entry.received_bytes,
            validator,
            Arc::clone(&entry.pause_flag),
            Arc::clone(&entry.cancel_flag),
            Arc::clone(&entry.wake_notify),
        )
    };

    run_resumable_download(
        &webview,
        &registry,
        dl_id,
        url,
        final_filename,
        final_path,
        part_path,
        resume_offset,
        validator,
        pause_flag,
        cancel_flag,
        wake_notify,
    )
    .await
}

#[tauri::command]
fn cancel_download_native(
    webview: tauri::Webview,
    download_id: String,
    registry: tauri::State<'_, DownloadRegistry>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let caller_win = webview.window().label().to_string();
    let mut guard = registry.0.lock().unwrap_or_else(|p| p.into_inner());
    let key = download_id.trim().to_string();
    if let Some(entry) = guard.get(&key) {
        if entry.owner_window_label != caller_win {
            return Err("Download belongs to another window".to_string());
        }
        entry.cancel_flag.store(true, Ordering::SeqCst);
        entry.wake_notify.notify_waiters();
        if !entry.active {
            let part = entry.part_path.clone();
            guard.remove(&key);
            let _ = std::fs::remove_file(part);
        }
    }
    Ok(())
}

#[cfg(desktop)]
fn collect_physical_monitors(app: &tauri::AppHandle) -> Vec<window_state::PhysicalMonitorRect> {
    let mut out = Vec::new();
    let to_rect = |m: &tauri::Monitor| -> window_state::PhysicalMonitorRect {
        let pos = m.position();
        let size = m.size();
        window_state::PhysicalMonitorRect {
            x: pos.x,
            y: pos.y,
            width: size.width as i32,
            height: size.height as i32,
            scale_factor: m.scale_factor().max(0.5),
        }
    };
    let primary_rect = app.primary_monitor().ok().flatten().map(|m| to_rect(&m));
    if let Some(p) = primary_rect {
        out.push(p);
    }
    if let Ok(list) = app.available_monitors() {
        for m in list {
            let r = to_rect(&m);
            if Some(r) != primary_rect {
                out.push(r);
            }
        }
    }
    out
}

#[cfg(desktop)]
fn create_browser_window(
    app: &tauri::AppHandle,
    win_label: &str,
    title: &str,
    app_url: WebviewUrl,
    geom: &window_state::LaunchWindowGeometry,
    incognito: bool,
) -> Result<(), String> {
    let bg_color = if incognito {
        Color(9, 10, 13, 255)
    } else {
        Color(19, 20, 23, 255)
    };

    // Register before build() so initial OS Resized events stay synchronized with monotonic seq.
    if let Some(ws_mgr) = app.try_state::<window_state::WindowStateManager>() {
        ws_mgr.register_window(win_label, geom);
    }

    let window = WindowBuilder::new(app, win_label)
        .title(title)
        .decorations(false)
        .visible(false)
        .background_color(bg_color)
        .inner_size(geom.width, geom.height)
        .min_inner_size(window_state::MIN_WINDOW_WIDTH, window_state::MIN_WINDOW_HEIGHT)
        .resizable(true)
        .build()
        .map_err(|e| {
            if let Some(ws_mgr) = app.try_state::<window_state::WindowStateManager>() {
                ws_mgr.persist_on_close(win_label, true, true);
            }
            e.to_string()
        })?;

    // Apply physical virtual-desktop coordinates directly (preserves mixed-DPI & negative left/top monitors).
    if let Some((px, py)) = geom.physical_position {
        let _ = window.set_position(tauri::PhysicalPosition::new(px, py));
    }

    let shell_label = if win_label == "main" {
        "shell".to_string()
    } else {
        format!("{}-shell", win_label)
    };

    let shell_builder = WebviewBuilder::new(shell_label, app_url)
        .auto_resize()
        .disable_drag_drop_handler()
        .background_color(bg_color)
        .incognito(incognito)
        .on_navigation(|url| {
            if !is_allowed_shell_navigation(url) {
                eprintln!("[Crown Native Shield] Blocked top-level shell navigation: {}", url);
                return false;
            }
            let eval = evaluate_url_internal(url.as_str());
            if eval.blocked {
                eprintln!("[Crown Native Shield] Blocked OS navigation: {}", url.as_str());
                return false;
            }
            true
        });

    // Pass the window's actual built inner_size so wry's auto_resize locks an exact 1.0 x 1.0 ratio.
    let actual_inner = window
        .inner_size()
        .map(|s| tauri::Size::Physical(s))
        .unwrap_or_else(|_| tauri::Size::Logical(LogicalSize::new(geom.width, geom.height)));

    window
        .add_child(shell_builder, LogicalPosition::new(0.0, 0.0), actual_inner)
        .map_err(|e| e.to_string())?;

    if geom.maximized {
        #[cfg(target_os = "windows")]
        {
            let _ = window.maximize();
            let _ = window.show();
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = window.show();
            let _ = window.maximize();
        }
    } else {
        let _ = window.show();
    }
    let _ = window.set_focus();
    Ok(())
}

#[cfg(desktop)]
fn spawn_browser_window_with_state(
    app: &tauri::AppHandle,
    win_label: &str,
    title: &str,
    app_url: WebviewUrl,
    caller_window_label: Option<&str>,
    explicit_phys_pos: Option<(i32, i32)>,
    cascade_if_restored: bool,
    incognito: bool,
) -> Result<(), String> {
    let monitors = collect_physical_monitors(app);
    let geom = if let Some(ws_mgr) = app.try_state::<window_state::WindowStateManager>() {
        ws_mgr.resolve_launch_geometry(
            caller_window_label,
            &monitors,
            explicit_phys_pos,
            cascade_if_restored,
        )
    } else {
        window_state::LaunchWindowGeometry {
            width: window_state::DEFAULT_WINDOW_WIDTH,
            height: window_state::DEFAULT_WINDOW_HEIGHT,
            physical_position: explicit_phys_pos,
            maximized: false,
        }
    };
    create_browser_window(app, win_label, title, app_url, &geom, incognito)
}

const MAX_OPEN_WINDOWS: usize = 32;

#[cfg(desktop)]
fn spawn_window_for_intent(
    app: &tauri::AppHandle,
    intent: windows_shell::LaunchIntent,
    is_initial_startup: bool,
) -> Result<(), String> {
    let open_count = app.windows().len();
    if open_count >= MAX_OPEN_WINDOWS {
        return Err("Maximum open window limit reached".to_string());
    }
    let has_existing_windows = open_count > 0;
    match intent {
        windows_shell::LaunchIntent::NewIncognito => {
            let id = INCOGNITO_WINDOW_COUNTER.fetch_add(1, Ordering::Relaxed);
            let label = format!("incognito-{}", id);
            spawn_browser_window_with_state(
                app,
                &label,
                "Crown Browser (Incognito)",
                WebviewUrl::App("index.html?incognito=1".into()),
                None,
                None,
                has_existing_windows,
                true,
            )
        }
        windows_shell::LaunchIntent::Default | windows_shell::LaunchIntent::NewWindow => {
            let label = if is_initial_startup && app.get_window("main").is_none() {
                "main".to_string()
            } else {
                let id = INCOGNITO_WINDOW_COUNTER.fetch_add(1, Ordering::Relaxed);
                format!("crown-win-{}", id)
            };
            spawn_browser_window_with_state(
                app,
                &label,
                "Crown Browser",
                WebviewUrl::default(),
                None,
                None,
                has_existing_windows,
                false,
            )
        }
    }
}

#[tauri::command]
async fn open_incognito_window(
    webview: tauri::Webview,
    app: tauri::AppHandle,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let caller_win = webview.window().label().to_string();
    let id = INCOGNITO_WINDOW_COUNTER.fetch_add(1, Ordering::Relaxed);
    let label = format!("incognito-{}", id);

    #[cfg(desktop)]
    {
        return spawn_browser_window_with_state(
            &app,
            &label,
            "Crown Browser (Incognito)",
            WebviewUrl::App("index.html?incognito=1".into()),
            Some(&caller_win),
            None,
            true,
            true,
        );
    }

    #[cfg(not(desktop))]
    {
        let _ = caller_win;
        let win_builder = WebviewWindowBuilder::new(
            &app,
            label,
            WebviewUrl::App("index.html?incognito=1".into()),
        )
        .title("Crown Browser (Incognito)")
        .incognito(true);
        win_builder.build().map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[tauri::command]
async fn open_new_window(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    initial_url: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let caller_win_obj = webview.window();
    let caller_win = caller_win_obj.label().to_string();
    let id = INCOGNITO_WINDOW_COUNTER.fetch_add(1, Ordering::Relaxed);
    let label = format!("crown-win-{}", id);

    let mut app_path = "index.html".to_string();
    if let Some(raw_url) = initial_url {
        let trimmed = raw_url.trim();
        // SEC-03: Validate length and ensure only safe schemes (crown://, http://, https://) with no control characters
        if !trimmed.is_empty() && trimmed.len() <= 2048 && !trimmed.chars().any(|c| c.is_control()) {
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("crown://") || lower.starts_with("https://") || lower.starts_with("http://") {
                if let Ok(mut u) = Url::parse("http://localhost/index.html") {
                    u.query_pairs_mut().append_pair("initialUrl", trimmed);
                    if let Some(q) = u.query() {
                        app_path = format!("index.html?{}", q);
                    }
                }
            }
        }
    }

    // Preserve negative coordinates for left/top secondary monitors (convert screen CSS px using caller scale).
    #[cfg(desktop)]
    let scale = caller_win_obj.scale_factor().unwrap_or(1.0).max(0.5);
    #[cfg(not(desktop))]
    let scale = 1.0_f64;

    let pos = match (x, y) {
        (Some(px), Some(py))
            if px.is_finite()
                && py.is_finite()
                && px.abs() <= 32768.0
                && py.abs() <= 32768.0 =>
        {
            Some(((px * scale).round() as i32, (py * scale).round() as i32))
        }
        _ => None,
    };

    #[cfg(desktop)]
    {
        return spawn_browser_window_with_state(
            &app,
            &label,
            "Crown Browser",
            WebviewUrl::App(app_path.into()),
            Some(&caller_win),
            pos,
            pos.is_none(),
            false,
        );
    }

    #[cfg(not(desktop))]
    {
        let _ = (caller_win, pos);
        let win_builder = WebviewWindowBuilder::new(
            &app,
            label,
            WebviewUrl::App(app_path.into()),
        )
        .title("Crown Browser");
        win_builder.build().map_err(|e| e.to_string())?;
        Ok(())
    }
}

pub fn is_allowed_crx_redirect_url(url: &Url) -> bool {
    if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(
        h.as_str(),
        "clients2.google.com" | "clients2.googleusercontent.com" | "dl.google.com"
    ) || h.ends_with(".googleusercontent.com")
        || h.ends_with(".gvt1.com")
}

// Download a Chrome Web Store CRX3/CRX2 package by its 32-char extension ID ([a-p]{32})
#[tauri::command]
async fn fetch_chrome_crx(
    webview: tauri::Webview,
    extension_id: String,
) -> Result<Vec<u8>, String> {
    require_shell_webview(&webview)?;
    let clean_id = extension_id.trim().to_ascii_lowercase();
    if clean_id.len() != 32 || !clean_id.chars().all(|c| matches!(c, 'a'..='p')) {
        return Err("Invalid Chrome Extension ID (must be 32 characters a-p)".to_string());
    }

    let crx_url = format!(
        "https://clients2.google.com/service/update2/crx?response=redirect&prodversion=122.0.0.0&acceptformat=crx2,crx3&x=id%3D{}%26installsource%3Dondemand%26uc",
        clean_id
    );

    // Follow Google's CRX 302 redirect safely (max 8 hops) pinned to HTTPS:443 Google CRX CDN hosts
    let mut current_url = validate_download_url(&crx_url).await?;
    let mut resp_opt: Option<reqwest::Response> = None;
    for hop in 0..=MAX_DOWNLOAD_REDIRECTS {
        if !is_allowed_crx_redirect_url(&current_url) {
            return Err("Blocked Chrome Web Store redirect to untrusted host or port".to_string());
        }
        let r = get_download_client()
            .get(current_url.as_str())
            .send()
            .await
            .map_err(|e| format!("Failed to reach Chrome Web Store: {}", e))?;

        // SEC-02 Anti-DNS Rebinding Guard: verify actual connected socket IP & port on every hop
        if let Some(remote_addr) = r.remote_addr() {
            if is_restricted_ip(remote_addr.ip()) || is_unsafe_network_port(remote_addr.port()) {
                return Err("Blocked DNS rebinding to restricted network socket".to_string());
            }
        }

        if r.status().is_redirection() {
            if hop >= MAX_DOWNLOAD_REDIRECTS {
                return Err("Too many redirects from Chrome Web Store".to_string());
            }
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Chrome Web Store redirect missing Location header".to_string())?;
            let next_url = current_url
                .join(loc)
                .map_err(|e| format!("Invalid Chrome Web Store redirect URL: {}", e))?;
            if !is_allowed_crx_redirect_url(&next_url) {
                return Err("Chrome Web Store redirected to untrusted host or port".to_string());
            }
            current_url = validate_download_url(next_url.as_str()).await?;
            continue;
        }

        resp_opt = Some(r);
        break;
    }

    let mut resp = resp_opt.ok_or_else(|| "Chrome Web Store redirect loop did not complete".to_string())?;

    if !resp.status().is_success() {
        return Err(format!("Chrome Web Store returned HTTP {}", resp.status()));
    }

    const MAX_CRX_BYTES: usize = 25 * 1024 * 1024; // 25 MB cap for extensions
    if let Some(len) = resp.content_length() {
        if len > MAX_CRX_BYTES as u64 {
            return Err("Extension package exceeds 25 MB limit".to_string());
        }
    }

    let mut out = Vec::with_capacity(128 * 1024);
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if out.len() + chunk.len() > MAX_CRX_BYTES {
            return Err("Extension stream exceeded 25 MB limit".to_string());
        }
        out.extend_from_slice(&chunk);
    }

    if out.len() < 22 || !out.starts_with(b"Cr24") {
        return Err("Chrome Web Store did not return a valid CRX package for this ID".to_string());
    }

    Ok(out)
}

// Parse both OpenSearch JSON ([query, ["s1", "s2"]]) and DuckDuckGo JSON ([{"phrase": "s1"}, ...])
fn extract_suggestions_from_json(json_val: &serde_json::Value) -> Vec<String> {
    let mut results = Vec::with_capacity(6);

    // Format 1: Standard OpenSearch [ "query", ["sug1", "sug2", ...] ]
    if let Some(arr) = json_val.get(1).and_then(|v| v.as_array()) {
        for item in arr.iter() {
            if let Some(s) = item.as_str() {
                let clean = s.trim();
                if !clean.is_empty() && !results.iter().any(|r: &String| r.eq_ignore_ascii_case(clean)) {
                    results.push(clean.to_string());
                    if results.len() >= 6 {
                        return results;
                    }
                }
            }
        }
    }

    // Format 2: DuckDuckGo object array [ {"phrase": "sug1"}, {"phrase": "sug2"} ]
    if let Some(arr) = json_val.as_array() {
        for item in arr.iter() {
            if let Some(s) = item.get("phrase").and_then(|v| v.as_str()) {
                let clean = s.trim();
                if !clean.is_empty() && !results.iter().any(|r: &String| r.eq_ignore_ascii_case(clean)) {
                    results.push(clean.to_string());
                    if results.len() >= 6 {
                        return results;
                    }
                }
            }
        }
    }

    results
}

// Fetch live search engine query suggestions (Supports Google, DuckDuckGo, Brave & Bing OpenSearch)
#[tauri::command]
async fn fetch_search_suggestions(
    webview: tauri::Webview,
    query: String,
    provider: Option<String>,
) -> Result<Vec<String>, String> {
    require_shell_webview(&webview)?;
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.len() > 160 {
        return Ok(vec![]);
    }

    let client = get_suggest_client();
    let prov = provider.unwrap_or_else(|| "google".to_string()).to_lowercase();

    // Build ordered endpoints based on active search provider with automatic failover
    let mut endpoints: Vec<Url> = Vec::with_capacity(2);

    if prov == "duckduckgo" {
        if let Ok(mut u) = Url::parse("https://ac.duckduckgo.com/ac/") {
            u.query_pairs_mut().append_pair("q", trimmed).append_pair("type", "list");
            endpoints.push(u);
        }
    } else if prov == "bing" {
        if let Ok(mut u) = Url::parse("https://api.bing.com/osjson.aspx") {
            u.query_pairs_mut().append_pair("query", trimmed);
            endpoints.push(u);
        }
    } else if prov == "brave" {
        if let Ok(mut u) = Url::parse("https://search.brave.com/api/suggest") {
            u.query_pairs_mut().append_pair("q", trimmed);
            endpoints.push(u);
        }
    }

    // Always include Google OpenSearch & DuckDuckGo AC as high-availability live providers
    if let Ok(mut u) = Url::parse("https://suggestqueries.google.com/complete/search") {
        u.query_pairs_mut().append_pair("client", "firefox").append_pair("q", trimmed);
        endpoints.push(u);
    }
    if let Ok(mut u) = Url::parse("https://ac.duckduckgo.com/ac/") {
        u.query_pairs_mut().append_pair("q", trimmed);
        endpoints.push(u);
    }

    for endpoint in endpoints {
        if let Ok(resp) = client.get(endpoint.as_str()).send().await {
            if resp.status().is_success() {
                if let Ok(body_text) = resp.text().await {
                    if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(&body_text) {
                        let parsed = extract_suggestions_from_json(&json_val);
                        if !parsed.is_empty() {
                            return Ok(parsed);
                        }
                    }
                }
            }
        }
    }

    Ok(vec![])
}

#[tauri::command]
fn window_minimize(webview: tauri::Webview, window: tauri::Window) -> Result<(), String> {
    require_shell_webview(&webview)?;
    window.minimize().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_toggle_maximize(webview: tauri::Webview, window: tauri::Window) -> Result<bool, String> {
    require_shell_webview(&webview)?;
    if window.is_maximized().unwrap_or(false) {
        window.unmaximize().map_err(|e| e.to_string())?;
    } else {
        window.maximize().map_err(|e| e.to_string())?;
    }
    Ok(window.is_maximized().unwrap_or(false))
}

#[tauri::command]
fn window_is_maximized(webview: tauri::Webview, window: tauri::Window) -> bool {
    if !is_shell_webview_label(webview.label()) {
        return false;
    }
    window.is_maximized().unwrap_or(false)
}

#[tauri::command]
fn window_start_dragging(
    webview: tauri::Webview,
    window: tauri::Window,
    cursor_ratio: Option<f64>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    if window.is_maximized().unwrap_or(false) {
        let cursor_pos = window.cursor_position().ok();
        let _ = window.unmaximize();
        if let (Some(cpos), Ok(size)) = (cursor_pos, window.outer_size()) {
            let ratio = cursor_ratio.unwrap_or(0.5).clamp(0.05, 0.95);
            let new_x = (cpos.x - (size.width as f64) * ratio).round() as i32;
            let new_y = (cpos.y - 16.0).max(0.0).round() as i32;
            let _ = window.set_position(tauri::PhysicalPosition::new(new_x, new_y));
        }
    }
    window.start_dragging().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_close(webview: tauri::Webview, window: tauri::Window) -> Result<(), String> {
    require_shell_webview(&webview)?;
    window.close().map_err(|e| e.to_string())
}

#[tauri::command]
fn update_cookie_policy_setting(
    webview: tauri::Webview,
    policy_mode: String,
    cookie_jar: tauri::State<'_, cookie_jar::SystemCookieJar>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    cookie_jar.set_cookie_mode(&policy_mode);
    Ok(())
}

#[tauri::command]
fn get_app_version(webview: tauri::Webview, app: tauri::AppHandle) -> Result<String, String> {
    require_shell_webview(&webview)?;
    Ok(app.package_info().version.to_string())
}

#[cfg(desktop)]
fn shell_window_hwnd(webview: &tauri::Webview) -> Option<isize> {
    #[cfg(target_os = "windows")]
    {
        webview.window().hwnd().ok().map(|h| h.0 as isize)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = webview;
        None
    }
}

#[cfg(not(desktop))]
fn shell_window_hwnd(_webview: &tauri::Webview) -> Option<isize> {
    None
}

async fn verify_os_user_for_webview(
    webview: &tauri::Webview,
    reason: String,
) -> Result<(), String> {
    let hwnd_opt = shell_window_hwnd(webview);
    #[cfg(desktop)]
    {
        tokio::task::spawn_blocking(move || os_auth::verify_user(&reason, hwnd_opt))
            .await
            .map_err(|_| "OS authentication task failed".to_string())?
    }
    #[cfg(not(desktop))]
    {
        os_auth::verify_user(&reason, hwnd_opt)
    }
}

fn require_non_incognito(webview: &tauri::Webview) -> Result<(), String> {
    if webview.window().label().starts_with("incognito-") {
        Err("Not allowed in Incognito window".to_string())
    } else {
        Ok(())
    }
}

#[tauri::command]
async fn update_vault_auth_setting(
    webview: tauri::Webview,
    security_level: String,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    let prev = vault.get_security_level();
    let next = if security_level == "HARDWARE_WITH_BIOMETRIC" {
        "HARDWARE_WITH_BIOMETRIC"
    } else {
        "HARDWARE_ONLY"
    };
    if prev == "HARDWARE_WITH_BIOMETRIC" && next != "HARDWARE_WITH_BIOMETRIC" {
        verify_os_user_for_webview(
            &webview,
            "Confirm your identity to change Crown Vault autofill protection".to_string(),
        )
        .await?;
    }
    vault.set_security_level(next);
    Ok(())
}

#[tauri::command]
fn cookie_whitelist_add(
    webview: tauri::Webview,
    domain: String,
    cookie_jar: tauri::State<'_, cookie_jar::SystemCookieJar>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    cookie_jar.add_whitelist_domain(&domain);
    Ok(())
}

#[tauri::command]
fn cookie_whitelist_remove(
    webview: tauri::Webview,
    domain: String,
    cookie_jar: tauri::State<'_, cookie_jar::SystemCookieJar>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    cookie_jar.remove_whitelist_domain(&domain);
    Ok(())
}

#[tauri::command]
fn vault_list_entries(
    webview: tauri::Webview,
    profile_id: Option<String>,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
) -> Result<Vec<crypto_vault::VaultCredentialSummary>, String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    vault.list_entries_for_profile(profile_id.as_deref())
}

#[tauri::command]
async fn vault_reveal_entry(
    webview: tauri::Webview,
    id: String,
    purpose: Option<String>,
    profile_id: Option<String>,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
) -> Result<String, String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    let summaries = vault.list_entries_for_profile(profile_id.as_deref())?;
    let target = summaries
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| "Credential not found in vault".to_string())?;
    let verb = match purpose.as_deref() {
        Some("copy") => "copy",
        _ => "reveal",
    };
    let reason = format!(
        "Authenticate to {} your saved password for {}",
        verb, target.origin
    );
    verify_os_user_for_webview(&webview, reason).await?;
    let mut cred = vault.get_entry_secret_for_profile(profile_id.as_deref(), &id)?;
    let secret = cred.secret.clone();
    zeroize::Zeroize::zeroize(&mut cred);
    Ok(secret)
}

#[tauri::command]
async fn vault_save_entry(
    webview: tauri::Webview,
    mut entry: crypto_vault::VaultCredential,
    profile_id: Option<String>,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    // Always generate a fresh server-side ID so caller cannot collide on an existing ID to bypass OS auth
    entry.id.clear();
    let norm_origin = crypto_vault::normalize_vault_origin(&entry.origin)?;
    if vault
        .find_existing_account_id(profile_id.as_deref(), &norm_origin, &entry.username)
        .is_some()
    {
        let reason = format!(
            "Authenticate to replace your saved password for {}",
            norm_origin
        );
        verify_os_user_for_webview(&webview, reason).await?;
    }
    vault.save_entry_for_profile(profile_id.as_deref(), entry)
}

#[tauri::command]
async fn vault_update_entry(
    webview: tauri::Webview,
    id: String,
    origin: String,
    username: String,
    secret: Option<String>,
    profile_id: Option<String>,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    let norm_origin = crypto_vault::normalize_vault_origin(&origin)?;
    let reason = format!(
        "Authenticate to update your saved password for {}",
        norm_origin
    );
    verify_os_user_for_webview(&webview, reason).await?;
    vault.update_entry_for_profile(
        profile_id.as_deref(),
        &id,
        &norm_origin,
        &username,
        secret.as_deref(),
    )
}

#[tauri::command]
async fn vault_delete_entry(
    webview: tauri::Webview,
    id: String,
    profile_id: Option<String>,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    let summaries = vault.list_entries_for_profile(profile_id.as_deref())?;
    let target = summaries
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| "Credential not found in vault".to_string())?;
    let reason = format!(
        "Authenticate to delete your saved password for {}",
        target.origin
    );
    verify_os_user_for_webview(&webview, reason).await?;
    vault.delete_entry_for_profile(profile_id.as_deref(), &id)
}

#[tauri::command]
async fn vault_commit_pending_save(
    webview: tauri::Webview,
    pending_id: String,
    username_override: Option<String>,
    profile_id: Option<String>,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
    pending_store: tauri::State<'_, crypto_vault::PendingCredentialStore>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    let win_label = webview.window().label().to_string();
    let safe_prof = sanitize_profile_id(profile_id.as_deref())?;
    let (pending_origin, pending_user) = pending_store
        .peek_origin_and_user(&pending_id, &win_label, &safe_prof)
        .ok_or_else(|| "Password save prompt expired or belongs to another profile.".to_string())?;
    let effective_user = username_override
        .as_deref()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .unwrap_or(pending_user);

    // Updating an existing saved password requires OS authentication
    if vault
        .find_existing_account_id(Some(&safe_prof), &pending_origin, &effective_user)
        .is_some()
    {
        verify_os_user_for_webview(
            &webview,
            format!("Authenticate to update your saved password for {}", pending_origin),
        )
        .await?;
    }

    let pending = pending_store
        .take_scoped(&pending_id, &win_label, &safe_prof)
        .ok_or_else(|| "Password save prompt expired. Please log in again.".to_string())?;
    let entry = crypto_vault::VaultCredential {
        id: String::new(),
        origin: pending.origin.clone(),
        username: effective_user,
        secret: pending.secret.clone(),
        created_at: 0,
    };
    vault.save_entry_for_profile(Some(&safe_prof), entry)
}

#[tauri::command]
fn vault_dismiss_pending_save(
    webview: tauri::Webview,
    pending_id: String,
    pending_store: tauri::State<'_, crypto_vault::PendingCredentialStore>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let win_label = webview.window().label().to_string();
    pending_store.dismiss_scoped(&pending_id, &win_label);
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
fn vault_get_matching_for_tab(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_id: String,
    profile_id: Option<String>,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
) -> Result<Vec<crypto_vault::VaultCredentialSummary>, String> {
    require_shell_webview(&webview)?;
    let win = webview.window();
    if win.label().starts_with("incognito-") {
        return Ok(Vec::new());
    }
    let safe_prof = sanitize_profile_id(profile_id.as_deref())?;
    let label = sanitize_profile_webview_label(win.label(), &safe_prof, &tab_id);
    let current_url = app
        .get_webview(&label)
        .and_then(|wv| wv.url().ok().map(|u| u.to_string()))
        .or_else(|| {
            webview_url_cache()
                .lock()
                .ok()
                .and_then(|g| g.get(&label).cloned())
        })
        .unwrap_or_default();
    if current_url.is_empty() {
        return Ok(Vec::new());
    }
    vault.find_matching_summaries_for_origin(Some(&safe_prof), &current_url)
}

#[cfg(desktop)]
#[tauri::command]
async fn vault_autofill_entry(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_id: String,
    id: String,
    profile_id: Option<String>,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let win = webview.window();
    if win.label().starts_with("incognito-") {
        return Err("Autofill is disabled in Incognito windows".to_string());
    }
    let safe_prof = sanitize_profile_id(profile_id.as_deref())?;
    let label = sanitize_profile_webview_label(win.label(), &safe_prof, &tab_id);
    let wv = app
        .get_webview(&label)
        .ok_or_else(|| "Active tab webview not found".to_string())?;
    let live_url = wv
        .url()
        .map_err(|e| e.to_string())?
        .to_string();
    let live_origin = crypto_vault::normalize_https_origin(&live_url)?;

    let mut cred = vault.get_entry_secret_for_profile(Some(&safe_prof), &id)?;
    let cred_origin = crypto_vault::normalize_https_origin(&cred.origin).unwrap_or_default();
    if cred_origin != live_origin {
        zeroize::Zeroize::zeroize(&mut cred);
        return Err("Origin mismatch: refused to autofill credential".to_string());
    }

    if vault.get_security_level() == "HARDWARE_WITH_BIOMETRIC" {
        let auth_res = verify_os_user_for_webview(
            &webview,
            format!("Authenticate to autofill password for {}", live_origin),
        )
        .await;
        if let Err(e) = auth_res {
            zeroize::Zeroize::zeroize(&mut cred);
            return Err(e);
        }
        // Re-verify live origin AFTER async OS auth to eliminate TOCTOU navigation hijack
        let post_url = wv.url().map_err(|e| e.to_string())?.to_string();
        let post_origin = crypto_vault::normalize_https_origin(&post_url)?;
        if post_origin != cred_origin {
            zeroize::Zeroize::zeroize(&mut cred);
            return Err("Page navigated during authentication; autofill aborted".to_string());
        }
    }

    let expected_origin_json = serde_json::to_string(&cred_origin).map_err(|e| e.to_string())?;
    let mut user_json = serde_json::to_string(&cred.username).map_err(|e| e.to_string())?;
    let mut pass_json = serde_json::to_string(&cred.secret).map_err(|e| e.to_string())?;
    zeroize::Zeroize::zeroize(&mut cred);

    let mut fill_js = format!(
        r#"(function(expectedOrigin, u, p) {{
  try {{
    if (!window.location || window.location.origin !== expectedOrigin) return;
    var setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
    function setVal(el, val) {{
      if (!el) return;
      el.focus();
      if (setter && setter.set) setter.set.call(el, val);
      else el.value = val;
      el.dispatchEvent(new Event('input', {{ bubbles: true }}));
      el.dispatchEvent(new Event('change', {{ bubbles: true }}));
    }}
    var pwInputs = Array.from(document.querySelectorAll('input[type="password"]')).filter(function(el) {{
      var r = el.getBoundingClientRect();
      var cs = getComputedStyle(el);
      return !el.disabled && !el.readOnly && cs.visibility !== 'hidden' && cs.display !== 'none' && parseFloat(cs.opacity) > 0.05 && r.width > 4 && r.height > 4;
    }});
    var pw = pwInputs[0] || null;
    if (!pw) return;
    var root = pw.form || document;
    var userCandidates = Array.from(root.querySelectorAll('input[type="email"], input[autocomplete*="username"], input[name*="user" i], input[name*="email" i], input[name*="login" i], input[type="text"]')).filter(function(el) {{
      var r = el.getBoundingClientRect();
      var cs = getComputedStyle(el);
      return el !== pw && !el.disabled && !el.readOnly && cs.visibility !== 'hidden' && cs.display !== 'none' && parseFloat(cs.opacity) > 0.05 && r.width > 4 && r.height > 4;
    }});
    var userInput = userCandidates[0] || null;
    if (userInput && u) setVal(userInput, u);
    if (p) setVal(pw, p);
  }} catch (e) {{}}
}})({expected_origin_json}, {user_json}, {pass_json});"#,
        expected_origin_json = expected_origin_json,
        user_json = user_json,
        pass_json = pass_json
    );
    zeroize::Zeroize::zeroize(&mut user_json);
    zeroize::Zeroize::zeroize(&mut pass_json);

    let eval_res = wv.eval(&fill_js).map_err(|e| e.to_string());
    zeroize::Zeroize::zeroize(&mut fill_js);
    eval_res
}

pub fn is_shell_webview_label(label: &str) -> bool {
    if label == "shell" || (cfg!(not(desktop)) && label == "main") {
        return true;
    }
    (label.starts_with("incognito-") || label.starts_with("crown-win-"))
        && label.ends_with("-shell")
        && !label.contains("-p-")
}

fn require_shell_webview(webview: &tauri::Webview) -> Result<(), String> {
    if is_shell_webview_label(webview.label()) {
        Ok(())
    } else {
        Err("Unauthorized: native command restricted to Crown shell".to_string())
    }
}

pub fn sanitize_profile_id(raw: Option<&str>) -> Result<String, String> {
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

fn sanitize_label_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub fn sanitize_profile_webview_label(window_label: &str, profile_id: &str, tab_id: &str) -> String {
    format!(
        "{}-p-{}-tab-{}",
        sanitize_label_part(window_label),
        sanitize_label_part(profile_id),
        sanitize_label_part(tab_id)
    )
}

fn webview_window_prefix(window_label: &str) -> String {
    format!("{}-p-", sanitize_label_part(window_label))
}

fn webview_profile_marker(profile_id: &str) -> String {
    format!("-p-{}-tab-", sanitize_label_part(profile_id))
}

fn profile_data_directory(app: &tauri::AppHandle, profile_id: &str) -> Result<PathBuf, String> {
    let safe_id = sanitize_profile_id(Some(profile_id))?;
    let base = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(base.join("web_profiles").join(safe_id))
}

fn emit_shell_webview_event(shell: &tauri::Webview, payload: serde_json::Value) {
    let shell_clone = shell.clone();
    let js = format!(
        "window.crown && window.crown._onNativeWebviewEvent && window.crown._onNativeWebviewEvent({});",
        payload
    );
    tauri::async_runtime::spawn(async move {
        let _ = shell_clone.eval(&js);
    });
}

// Popup / pop-under guard (per native tab): requires a recent trusted user gesture,
// rate-limits popups and supports a short one-shot user override ("Allow once").
#[cfg(desktop)]
pub const POPUP_GESTURE_WINDOW_MS: u64 = 2500;
#[cfg(desktop)]
const POPUP_MIN_INTERVAL_MS: u64 = 2000;
#[cfg(desktop)]
const POPUP_MAX_PER_PAGE: u32 = 3;
#[cfg(desktop)]
const POPUP_PERMIT_MS: u64 = 15_000;

#[cfg(desktop)]
#[derive(Default)]
pub struct PopupGuard {
    last_gesture_ms: std::sync::atomic::AtomicU64,
    last_allowed_ms: std::sync::atomic::AtomicU64,
    burst: std::sync::atomic::AtomicU32,
    permit_until_ms: std::sync::atomic::AtomicU64,
}

#[cfg(desktop)]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum PopupVerdict {
    Allow,
    NoGesture,
    RateLimited,
}

#[cfg(desktop)]
impl PopupGuard {
    pub fn mark_gesture(&self, now: u64) {
        self.last_gesture_ms.store(now, Ordering::Relaxed);
    }

    pub fn clear_gesture(&self) {
        self.last_gesture_ms.store(0, Ordering::Relaxed);
    }

    pub fn reset_page(&self) {
        self.burst.store(0, Ordering::Relaxed);
    }

    pub fn grant_permit(&self, now: u64) {
        self.permit_until_ms
            .store(now.saturating_add(POPUP_PERMIT_MS), Ordering::Relaxed);
    }

    // Decide whether a popup request may proceed, updating rate-limit state when allowed.
    pub fn check(&self, now: u64) -> PopupVerdict {
        if self.permit_until_ms.swap(0, Ordering::Relaxed) > now {
            self.last_allowed_ms.store(now, Ordering::Relaxed);
            return PopupVerdict::Allow;
        }
        let gesture = self.last_gesture_ms.load(Ordering::Relaxed);
        if gesture == 0 || now.saturating_sub(gesture) > POPUP_GESTURE_WINDOW_MS {
            return PopupVerdict::NoGesture;
        }
        let last = self.last_allowed_ms.load(Ordering::Relaxed);
        if (last != 0 && now.saturating_sub(last) < POPUP_MIN_INTERVAL_MS)
            || self.burst.load(Ordering::Relaxed) >= POPUP_MAX_PER_PAGE
        {
            return PopupVerdict::RateLimited;
        }
        self.last_allowed_ms.store(now, Ordering::Relaxed);
        self.burst.fetch_add(1, Ordering::Relaxed);
        PopupVerdict::Allow
    }
}

#[cfg(desktop)]
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1)
        .max(1)
}

#[cfg(desktop)]
fn popup_guards() -> &'static std::sync::Mutex<HashMap<String, Arc<PopupGuard>>> {
    static GUARDS: OnceLock<std::sync::Mutex<HashMap<String, Arc<PopupGuard>>>> = OnceLock::new();
    GUARDS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(desktop)]
fn popup_guard_for(label: &str) -> Arc<PopupGuard> {
    match popup_guards().lock() {
        Ok(mut g) => Arc::clone(g.entry(label.to_string()).or_default()),
        Err(_) => Arc::new(PopupGuard::default()),
    }
}

#[derive(Clone, Default)]
pub struct PopupPermissionConfig {
    pub default_allow: bool,
    pub allowed_origins: HashSet<String>,
    pub blocked_origins: HashSet<String>,
}

impl PopupPermissionConfig {
    pub fn is_explicitly_blocked(&self, raw_url: &str) -> bool {
        crypto_vault::normalize_vault_origin(raw_url)
            .map(|o| self.blocked_origins.contains(&o))
            .unwrap_or(false)
    }

    pub fn is_allowed_for_url(&self, raw_url: &str) -> bool {
        if let Ok(origin) = crypto_vault::normalize_vault_origin(raw_url) {
            if self.blocked_origins.contains(&origin) {
                return false;
            }
            if self.allowed_origins.contains(&origin) {
                return true;
            }
        }
        self.default_allow
    }
}

// Per-profile popup permissions (Incognito always evaluates to default-deny)
pub struct PopupPermissionState(pub Arc<RwLock<HashMap<String, Arc<PopupPermissionConfig>>>>);

impl Default for PopupPermissionState {
    fn default() -> Self {
        Self(Arc::new(RwLock::new(HashMap::new())))
    }
}

impl PopupPermissionState {
    pub fn config_for_profile(&self, profile_id: &str) -> Arc<PopupPermissionConfig> {
        if profile_id == "incognito" {
            return Arc::new(PopupPermissionConfig::default());
        }
        self.0
            .read()
            .ok()
            .and_then(|g| g.get(profile_id).cloned())
            .unwrap_or_else(|| Arc::new(PopupPermissionConfig::default()))
    }
}

#[cfg(desktop)]
fn webview_frame_secrets() -> &'static std::sync::Mutex<HashMap<String, String>> {
    static SECRETS: OnceLock<std::sync::Mutex<HashMap<String, String>>> = OnceLock::new();
    SECRETS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub fn is_oauth_popup_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("").trim_end_matches('.').to_lowercase();
    let path = url.path().to_lowercase();
    host == "accounts.google.com"
        || host == "accounts.youtube.com"
        || host == "oauth.googleusercontent.com"
        || host == "login.microsoftonline.com"
        || host == "login.live.com"
        || host == "appleid.apple.com"
        || (host == "github.com" && path.starts_with("/login"))
        || host.ends_with(".auth0.com")
        || (host == "discord.com" && path.starts_with("/oauth2"))
        || ((host.ends_with(".firebaseapp.com") || host.ends_with(".web.app"))
            && path.starts_with("/__/auth/handler"))
}

#[cfg(desktop)]
#[tauri::command]
fn sync_popup_permissions(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    default_allow: bool,
    allowed_origins: Vec<String>,
    blocked_origins: Vec<String>,
    profile_id: Option<String>,
    popup_state: tauri::State<'_, PopupPermissionState>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    require_non_incognito(&webview)?;
    let safe_prof = sanitize_profile_id(profile_id.as_deref())?;
    let mut allowed_set = HashSet::new();
    for raw in allowed_origins {
        if let Ok(norm) = crypto_vault::normalize_vault_origin(&raw) {
            allowed_set.insert(norm);
        }
    }
    let mut blocked_set = HashSet::new();
    for raw in blocked_origins {
        if let Ok(norm) = crypto_vault::normalize_vault_origin(&raw) {
            allowed_set.remove(&norm);
            blocked_set.insert(norm);
        }
    }
    let cfg = Arc::new(PopupPermissionConfig {
        default_allow,
        allowed_origins: allowed_set,
        blocked_origins: blocked_set,
    });
    if let Ok(mut guard) = popup_state.0.write() {
        guard.insert(safe_prof.clone(), Arc::clone(&cfg));
    }

    // Push authenticated site-allow flag to live child webviews belonging to this profile
    let marker = webview_profile_marker(&safe_prof);
    for (label, wv) in app.webviews() {
        if !label.contains(&marker) || label.starts_with("incognito-") {
            continue;
        }
        let Some(frame_secret) = webview_frame_secrets()
            .lock()
            .ok()
            .and_then(|g| g.get(&label).cloned())
        else {
            continue;
        };
        let url_str = wv
            .url()
            .ok()
            .map(|u| u.to_string())
            .or_else(|| {
                webview_url_cache()
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&label).cloned())
            })
            .unwrap_or_default();
        let allowed = cfg.is_allowed_for_url(&url_str);
        let secret_json = serde_json::to_string(&frame_secret).unwrap_or_else(|_| "\"\"".to_string());
        let js = format!(
            "window.__crownSetPopupSiteAllowed && window.__crownSetPopupSiteAllowed({secret_json}, {});",
            if allowed { "true" } else { "false" }
        );
        let _ = wv.eval(&js);
    }
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
fn allow_popup_once(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_id: String,
    profile_id: Option<String>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let win = webview.window();
    let safe_prof = if win.label().starts_with("incognito-") {
        "incognito".to_string()
    } else {
        sanitize_profile_id(profile_id.as_deref())?
    };
    let label = sanitize_profile_webview_label(win.label(), &safe_prof, &tab_id);
    popup_guard_for(&label).grant_permit(now_ms());
    if let Some(wv) = app.get_webview(&label) {
        if let Some(frame_secret) = webview_frame_secrets()
            .lock()
            .ok()
            .and_then(|g| g.get(&label).cloned())
        {
            let secret_json = serde_json::to_string(&frame_secret).unwrap_or_else(|_| "\"\"".to_string());
            let _ = wv.eval(&format!(
                "window.__crownAllowPopupOnce && window.__crownAllowPopupOnce({secret_json});"
            ));
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct ShieldRuntimeConfig {
    pub shields_enabled: bool,
    pub block_ads: bool,
    pub block_trackers: bool,
    pub send_gpc: bool,
    pub ad_domains: HashSet<String>,
    pub tracker_domains: HashSet<String>,
    pub per_site_shields: HashMap<String, bool>,
}

impl Default for ShieldRuntimeConfig {
    fn default() -> Self {
        Self {
            shields_enabled: true,
            block_ads: true,
            block_trackers: true,
            send_gpc: true,
            ad_domains: AD_DOMAINS.iter().map(|s| s.to_string()).collect(),
            tracker_domains: TRACKER_DOMAINS.iter().map(|s| s.to_string()).collect(),
            per_site_shields: HashMap::new(),
        }
    }
}

pub struct ShieldRuntimeState(pub Arc<RwLock<Arc<ShieldRuntimeConfig>>>);

impl Default for ShieldRuntimeState {
    fn default() -> Self {
        Self(Arc::new(RwLock::new(Arc::new(ShieldRuntimeConfig::default()))))
    }
}

fn host_matches_domain_set(host: &str, domains: &HashSet<String>) -> bool {
    let mut cur = host;
    loop {
        if domains.contains(cur) {
            return true;
        }
        match cur.find('.') {
            Some(idx) => cur = &cur[idx + 1..],
            None => return false,
        }
    }
}

pub fn evaluate_resource_request(
    cfg: &ShieldRuntimeConfig,
    top_host: &str,
    req_url: &str,
) -> Option<(&'static str, String)> {
    let site_enabled = if top_host.is_empty() {
        true
    } else {
        cfg.per_site_shields.get(top_host).copied().unwrap_or(true)
    };
    if !cfg.shields_enabled || !site_enabled {
        return None;
    }

    let parsed = Url::parse(req_url).ok()?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }

    let req_host = parsed.host_str()?.to_lowercase();
    let path = parsed.path();
    let is_yt = req_host == "www.youtube.com"
        || req_host == "youtube.com"
        || req_host == "m.youtube.com"
        || req_host == "www.youtube-nocookie.com";

    if cfg.block_ads {
        if host_matches_domain_set(&req_host, &cfg.ad_domains) {
            return Some(("ad", req_host));
        }
        if is_yt
            && (path.starts_with("/pagead/")
                || path.starts_with("/api/stats/ads")
                || path.starts_with("/get_midroll_info")
                || path.starts_with("/youtubei/v1/player/ad_break")
                || (path.starts_with("/get_video_info")
                    && parsed.query().unwrap_or("").contains("adunit")))
        {
            return Some(("ad", req_host));
        }
    }

    if cfg.block_trackers && host_matches_domain_set(&req_host, &cfg.tracker_domains) {
        return Some(("tracker", req_host));
    }

    None
}

const ADSBYGOOGLE_SHIM_JS: &str = "(function(){self.adsbygoogle=self.adsbygoogle||{loaded:true,push:function(){}};if(typeof document!=='undefined'){var p=document.querySelectorAll('ins.adsbygoogle:not([data-ad-status][data-adsbygoogle-status])');for(var i=0;i<p.length;i++){p[i].dataset.adsbygoogleStatus='done';p[i].dataset.adStatus='filled';}}})();\n";

pub fn shield_mock_response_for_url(
    req_url: &str,
    is_script_ctx: bool,
) -> (&'static [u8], &'static str) {
    let parsed = Url::parse(req_url).ok();
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .map(|h| h.to_lowercase())
        .unwrap_or_default();
    let path = parsed
        .as_ref()
        .map(|u| u.path().to_lowercase())
        .unwrap_or_default();

    if (host == "doubleclick.net" || host.ends_with(".doubleclick.net"))
        && path == "/instream/ad_status.js"
    {
        return (
            b"window.google_ad_status = 1;\n",
            "Content-Type: application/javascript; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store",
        );
    }

    if (host == "googlesyndication.com" || host.ends_with(".googlesyndication.com"))
        && path == "/pagead/js/adsbygoogle.js"
    {
        return (
            ADSBYGOOGLE_SHIM_JS.as_bytes(),
            "Content-Type: application/javascript; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store",
        );
    }

    if is_script_ctx || path.ends_with(".js") || path.ends_with(".mjs") {
        return (
            b"/* blocked */\n",
            "Content-Type: application/javascript; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store",
        );
    }

    (
        b"",
        "Content-Type: text/plain; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store",
    )
}

#[cfg(target_os = "windows")]
mod win_stream {
    use std::ffi::c_void;
    use std::sync::Mutex;
    use windows::core::{implement, Ref, Result, HRESULT};
    use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, E_POINTER, S_FALSE, S_OK};
    use windows::Win32::System::Com::{
        ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC,
        STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
    };

    #[implement(IStream)]
    pub struct StaticBytesStream {
        data: &'static [u8],
        pos: Mutex<usize>,
    }

    impl StaticBytesStream {
        pub fn new(data: &'static [u8]) -> IStream {
            Self {
                data,
                pos: Mutex::new(0),
            }
            .into()
        }
    }

    impl ISequentialStream_Impl for StaticBytesStream_Impl {
        fn Read(&self, pv: *mut c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
            if pv.is_null() {
                return E_INVALIDARG;
            }
            let mut pos_guard = self.pos.lock().unwrap_or_else(|p| p.into_inner());
            let pos = *pos_guard;
            let remaining = self.data.len().saturating_sub(pos);
            let to_read = remaining.min(cb as usize);
            unsafe {
                if to_read > 0 {
                    std::ptr::copy_nonoverlapping(
                        self.data[pos..].as_ptr(),
                        pv as *mut u8,
                        to_read,
                    );
                    *pos_guard = pos + to_read;
                }
                if !pcbread.is_null() {
                    *pcbread = to_read as u32;
                }
            }
            if to_read < cb as usize {
                S_FALSE
            } else {
                S_OK
            }
        }

        fn Write(&self, _pv: *const c_void, _cb: u32, pcbwritten: *mut u32) -> HRESULT {
            unsafe {
                if !pcbwritten.is_null() {
                    *pcbwritten = 0;
                }
            }
            E_NOTIMPL
        }
    }

    impl IStream_Impl for StaticBytesStream_Impl {
        fn Seek(
            &self,
            dlibmove: i64,
            dworigin: STREAM_SEEK,
            plibnewposition: *mut u64,
        ) -> Result<()> {
            let mut pos_guard = self.pos.lock().unwrap_or_else(|p| p.into_inner());
            let len = self.data.len() as i64;
            let cur = *pos_guard as i64;
            let target = match dworigin {
                STREAM_SEEK_SET => dlibmove,
                STREAM_SEEK_CUR => cur.saturating_add(dlibmove),
                STREAM_SEEK_END => len.saturating_add(dlibmove),
                _ => {
                    return Err(windows::core::Error::from(E_INVALIDARG));
                }
            };
            if target < 0 {
                return Err(windows::core::Error::from(E_INVALIDARG));
            }
            let next = (target as usize).min(self.data.len());
            *pos_guard = next;
            unsafe {
                if !plibnewposition.is_null() {
                    *plibnewposition = next as u64;
                }
            }
            Ok(())
        }

        fn SetSize(&self, _libnewsize: u64) -> Result<()> {
            Err(windows::core::Error::from(E_NOTIMPL))
        }

        fn CopyTo(
            &self,
            _pstm: Ref<'_, IStream>,
            _cb: u64,
            _pcbread: *mut u64,
            _pcbwritten: *mut u64,
        ) -> Result<()> {
            Err(windows::core::Error::from(E_NOTIMPL))
        }

        fn Commit(&self, _grfcommitflags: &STGC) -> Result<()> {
            Ok(())
        }

        fn Revert(&self) -> Result<()> {
            Err(windows::core::Error::from(E_NOTIMPL))
        }

        fn LockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: &LOCKTYPE) -> Result<()> {
            Err(windows::core::Error::from(E_NOTIMPL))
        }

        fn UnlockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: u32) -> Result<()> {
            Err(windows::core::Error::from(E_NOTIMPL))
        }

        fn Stat(&self, pstatstg: *mut STATSTG, _grfstatflag: &STATFLAG) -> Result<()> {
            if pstatstg.is_null() {
                return Err(windows::core::Error::from(E_POINTER));
            }
            unsafe {
                pstatstg.write(STATSTG {
                    cbSize: self.data.len() as u64,
                    ..Default::default()
                });
            }
            Ok(())
        }

        fn Clone(&self) -> Result<IStream> {
            let pos = *self.pos.lock().unwrap_or_else(|p| p.into_inner());
            let copy = StaticBytesStream {
                data: self.data,
                pos: Mutex::new(pos),
            };
            Ok(copy.into())
        }
    }
}

#[tauri::command]
fn sync_shield_config(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    state: tauri::State<'_, ShieldRuntimeState>,
    shields_enabled: bool,
    block_ads: bool,
    block_trackers: bool,
    send_gpc: bool,
    ad_domains: Vec<String>,
    tracker_domains: Vec<String>,
    per_site_shields: HashMap<String, bool>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    // Incognito windows never mutate global ShieldRuntimeState or write persistent filter caches.
    if webview.window().label().starts_with("incognito-") {
        return Ok(());
    }
    let prev = state
        .0
        .read()
        .map(|g| Arc::clone(&*g))
        .unwrap_or_else(|_| Arc::new(ShieldRuntimeConfig::default()));
    let next = Arc::new(ShieldRuntimeConfig {
        shields_enabled,
        block_ads,
        block_trackers,
        send_gpc,
        ad_domains: if ad_domains.is_empty() {
            prev.ad_domains.clone()
        } else {
            ad_domains
                .into_iter()
                .filter(|d| d.len() <= 253)
                .take(5_000)
                .map(|d| d.to_lowercase())
                .collect()
        },
        tracker_domains: if tracker_domains.is_empty() {
            prev.tracker_domains.clone()
        } else {
            tracker_domains
                .into_iter()
                .filter(|d| d.len() <= 253)
                .take(5_000)
                .map(|d| d.to_lowercase())
                .collect()
        },
        per_site_shields: per_site_shields
            .into_iter()
            .filter(|(k, _)| k.len() <= 253)
            .take(512)
            .map(|(k, v)| (k.to_lowercase(), v))
            .collect(),
    });
    {
        let mut guard = state.0.write().map_err(|e| e.to_string())?;
        *guard = Arc::clone(&next);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let cache_dir = app.path().app_data_dir().ok();
        let incog_cfg = ShieldRuntimeConfig {
            per_site_shields: HashMap::new(),
            ..(*next).clone()
        };
        for (label, wv) in app.webviews() {
            if !is_shell_webview_label(&label) {
                let effective_cfg = if label.starts_with("incognito-") {
                    &incog_cfg
                } else {
                    &*next
                };
                content_blocker::apply_to_webview(&wv, effective_cfg, cache_dir.as_deref());
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = app;
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
fn set_tab_webview_zoom(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_id: String,
    zoom: f64,
    profile_id: Option<String>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let win = webview.window();
    let safe_prof = if win.label().starts_with("incognito-") {
        "incognito".to_string()
    } else {
        sanitize_profile_id(profile_id.as_deref())?
    };
    let label = sanitize_profile_webview_label(win.label(), &safe_prof, &tab_id);
    if let Some(wv) = app.get_webview(&label) {
        wv.set_zoom(zoom.clamp(0.25, 5.0))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
fn update_tab_webview_settings(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_id: String,
    cosmetic_css: String,
    extension_js: String,
    spellcheck: bool,
    profile_id: Option<String>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let win = webview.window();
    let safe_prof = if win.label().starts_with("incognito-") {
        "incognito".to_string()
    } else {
        sanitize_profile_id(profile_id.as_deref())?
    };
    let label = sanitize_profile_webview_label(win.label(), &safe_prof, &tab_id);
    if let Some(wv) = app.get_webview(&label) {
        let css_json = serde_json::to_string(&cosmetic_css).unwrap_or_else(|_| "\"\"".to_string());
        let ext_json = serde_json::to_string(&extension_js).unwrap_or_else(|_| "\"\"".to_string());
        let script = format!(
            "window.__crownUpdateSettings && window.__crownUpdateSettings({css_json}, {ext_json}, {spellcheck});"
        );
        let _ = wv.eval(&script);
    }
    Ok(())
}

// Click-hijack / pop-under guard injected into every frame of native tab webviews.
// On YouTube it only reports user gestures (so normal links still open); it never
pub fn generate_bridge_secret() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    if rng.fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        bytes.copy_from_slice(&nanos.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

pub fn verify_bridge_message<'a>(expected_secret: &str, raw_msg: &'a str) -> Option<&'a str> {
    if expected_secret.is_empty() {
        return None;
    }
    let (token, payload) = raw_msg.split_once(':')?;
    let a = expected_secret.as_bytes();
    let b = token.as_bytes();
    if a.len() != b.len() {
        return None;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    if diff == 0 {
        Some(payload)
    } else {
        None
    }
}

#[cfg(desktop)]
fn build_popup_guard_script(bridge_secret: &str, site_popup_allowed: bool) -> String {
    let secret_json = serde_json::to_string(bridge_secret).unwrap_or_else(|_| "\"\"".to_string());
    POPUP_GUARD_SCRIPT
        .replace("'__CROWN_BRIDGE_SECRET__'", &secret_json)
        .replace(
            "__CROWN_SITE_POPUP_ALLOWED__",
            if site_popup_allowed { "true" } else { "false" },
        )
}

// Per-frame anti-popup / anti-popunder script injected into EVERY frame (including third-party iframes)
// because a child ad iframe that calls window.open / creates <a target=_blank> without a native
// gesture must be intercepted before spawning unwanted windows, while preserving OAuth popups & user allowlists.
#[cfg(desktop)]
const POPUP_GUARD_SCRIPT: &str = r#"(function() {
  if (window.__crownPopupGuard) return;
  window.__crownPopupGuard = true;
  const BRIDGE_SECRET = '__CROWN_BRIDGE_SECRET__';
  const NATIVE_POST = (window.chrome && window.chrome.webview && typeof window.chrome.webview.postMessage === 'function')
    ? window.chrome.webview.postMessage.bind(window.chrome.webview)
    : null;
  let sitePopupAllowed = __CROWN_SITE_POPUP_ALLOWED__;
  let isYtFrame = false;
  try {
    isYtFrame = /(^|\.)youtube(-nocookie)?\.com$/i.test(window.location.hostname);
  } catch (e) {}

  const GESTURE_MS = 2500;
  const OAUTH_GESTURE_MS = 10000;
  let gesture = { t: 0, ok: false, link: null };

  function post(msg) {
    try {
      if (NATIVE_POST) NATIVE_POST(BRIDGE_SECRET + ':' + msg);
    } catch (e) {}
  }

  function isOAuthTarget(rawUrl) {
    try {
      if (!rawUrl) return false;
      const u = new URL(String(rawUrl), window.location.href);
      const h = (u.hostname || '').toLowerCase();
      const p = (u.pathname || '').toLowerCase();
      return (
        h === 'accounts.google.com' ||
        h === 'accounts.youtube.com' ||
        h === 'oauth.googleusercontent.com' ||
        h === 'login.microsoftonline.com' ||
        h === 'login.live.com' ||
        h === 'appleid.apple.com' ||
        (h === 'github.com' && p.startsWith('/login')) ||
        h.endsWith('.auth0.com') ||
        (h === 'discord.com' && p.startsWith('/oauth2')) ||
        ((h.endsWith('.firebaseapp.com') || h.endsWith('.web.app')) && p.startsWith('/__/auth/handler'))
      );
    } catch (e) {
      return false;
    }
  }

  function isOverlay(el) {
    try {
      const vw = window.innerWidth || 1, vh = window.innerHeight || 1;
      let n = el, depth = 0;
      while (n && n !== document.documentElement && n !== document.body && depth < 5) {
        const cs = getComputedStyle(n);
        const r = n.getBoundingClientRect();
        const covers = r.width * r.height >= 0.6 * vw * vh;
        if (covers) {
          const op = parseFloat(cs.opacity);
          if (op < 0.1 || cs.visibility === 'hidden') return true;
          const tag = n.tagName;
          const media = /^(VIDEO|CANVAS|IMG|SVG|INPUT|BUTTON|TEXTAREA|SELECT)$/.test(tag);
          const bg = cs.backgroundColor;
          const clear = bg === 'rgba(0, 0, 0, 0)' || bg === 'transparent';
          const hasContent = ((n.innerText || '').trim().length > 0) ||
            !!(n.querySelector && n.querySelector('img,video,canvas,svg,input,button,iframe'));
          if (!media && clear && !hasContent && cs.backgroundImage === 'none') return true;
        }
        n = n.parentElement; depth++;
      }
    } catch (e) {}
    return false;
  }

  function markGesture(e) {
    if (!e || !e.isTrusted) return;
    const raw = e.target;
    const el = raw && raw.nodeType === 1 ? raw : (raw && raw.parentElement ? raw.parentElement : null);
    const overlay = (!isYtFrame && el) ? isOverlay(el) : false;
    gesture = {
      t: performance.now(),
      ok: !overlay,
      link: el && el.closest ? el.closest('a[href]') : null
    };
    if (!overlay) post('crown:gesture');
    else if (!isYtFrame) post('crown:gesture-clear');
  }
  ['pointerdown', 'auxclick', 'touchstart'].forEach(function(t) {
    window.addEventListener(t, markGesture, true);
  });
  window.addEventListener('keydown', function(e) {
    if (e.key === 'Enter' || e.key === ' ') markGesture(e);
  }, true);

  function gestureFresh(windowMs) {
    return gesture.ok && (performance.now() - gesture.t) < (windowMs || GESTURE_MS);
  }

  if (isYtFrame) return;

  const MIN_INTERVAL_MS = 2000;
  const MAX_PER_PAGE = 3;
  let lastOpenAt = 0;
  let openCount = 0;
  let permitUntil = 0;

  try {
    Object.defineProperty(window, '__crownAllowPopupOnce', {
      value: function(secret) {
        if (secret !== BRIDGE_SECRET) return;
        permitUntil = performance.now() + 15000;
      },
      writable: false,
      configurable: false,
      enumerable: false
    });
    Object.defineProperty(window, '__crownSetPopupSiteAllowed', {
      value: function(secret, allowed) {
        if (secret !== BRIDGE_SECRET) return;
        sitePopupAllowed = Boolean(allowed);
      },
      writable: false,
      configurable: false,
      enumerable: false
    });
  } catch (e) {}

  function canOpenPopup(url) {
    const now = performance.now();
    if (sitePopupAllowed) {
      lastOpenAt = now;
      return true;
    }
    if (now < permitUntil) {
      permitUntil = 0;
      lastOpenAt = now;
      return true;
    }
    const rateLimited = (lastOpenAt > 0 && (now - lastOpenAt) < MIN_INTERVAL_MS) || openCount >= MAX_PER_PAGE;
    if (isOAuthTarget(url)) {
      const uaActive = Boolean(navigator.userActivation && navigator.userActivation.isActive);
      if ((uaActive || gestureFresh(OAUTH_GESTURE_MS)) && !rateLimited) {
        lastOpenAt = now;
        openCount++;
        gesture.ok = false;
        return true;
      }
      return false;
    }
    if (!gestureFresh(GESTURE_MS) || rateLimited) {
      return false;
    }
    lastOpenAt = now;
    openCount++;
    gesture.ok = false;
    return true;
  }

  function report(url) {
    post('crown:popup-blocked:' + String(url || '').slice(0, 1024));
  }

  function stubWindow() {
    const noop = function() { return stub; };
    const locStub = new Proxy({}, {
      get: function(_, p) { return p === 'href' || p === 'toString' ? function() { return ''; } : noop; },
      set: function() { return true; }
    });
    const stub = new Proxy(noop, {
      get: function(_, p) {
        if (p === 'closed') return false;
        if (p === 'location') return locStub;
        if (p === Symbol.toPrimitive) return function() { return ''; };
        return noop;
      },
      set: function() { return true; },
      apply: function() { return stub; }
    });
    return stub;
  }

  const realOpen = window.open;
  window.open = function(url) {
    if (canOpenPopup(url)) {
      return realOpen.apply(this, arguments);
    }
    report(url);
    return stubWindow();
  };

  function effectiveTarget(el) {
    let tgt = (el && el.getAttribute ? (el.getAttribute('target') || '') : '').trim().toLowerCase();
    if (!tgt) {
      const base = document.querySelector('base[target]');
      if (base) tgt = (base.getAttribute('target') || '').trim().toLowerCase();
    }
    return tgt;
  }

  function isNewWindowTarget(tgt) {
    return Boolean(tgt) && tgt !== '_self' && tgt !== '_parent' && tgt !== '_top';
  }

  function onLinkActivate(e) {
    if (e.type === 'auxclick' && e.button !== 1) return;
    const raw = e.target;
    const el = raw && raw.nodeType === 1 ? raw : (raw && raw.parentElement ? raw.parentElement : null);
    const a = el && el.closest ? el.closest('a[href], area[href]') : null;
    if (!a) return;
    if (!isNewWindowTarget(effectiveTarget(a))) return;
    if (sitePopupAllowed) return;
    if (e.isTrusted && performance.now() < permitUntil) {
      permitUntil = 0;
      return;
    }
    if (!e.isTrusted || isOverlay(a) || !gestureFresh() || (gesture.link && a !== gesture.link)) {
      e.preventDefault();
      e.stopImmediatePropagation();
      report(a.href);
    }
  }
  window.addEventListener('click', onLinkActivate, true);
  window.addEventListener('auxclick', onLinkActivate, true);

  try {
    const realClick = HTMLAnchorElement.prototype.click;
    HTMLAnchorElement.prototype.click = function() {
      if (!sitePopupAllowed && isNewWindowTarget(effectiveTarget(this)) && (!this.isConnected || this !== gesture.link || !gestureFresh())) {
        report(this.href);
        return;
      }
      return realClick.apply(this, arguments);
    };
  } catch (e) {}

  try {
    const realSubmit = HTMLFormElement.prototype.submit;
    HTMLFormElement.prototype.submit = function() {
      if (!sitePopupAllowed && isNewWindowTarget(effectiveTarget(this)) && (!this.isConnected || !gestureFresh())) {
        report(this.action);
        return;
      }
      return realSubmit.apply(this, arguments);
    };
    if (typeof HTMLFormElement.prototype.requestSubmit === 'function') {
      const realReqSubmit = HTMLFormElement.prototype.requestSubmit;
      HTMLFormElement.prototype.requestSubmit = function(submitter) {
        const subTgt = submitter && submitter.getAttribute ? (submitter.getAttribute('formtarget') || '').trim().toLowerCase() : '';
        const tgt = subTgt || effectiveTarget(this);
        if (!sitePopupAllowed && isNewWindowTarget(tgt) && (!this.isConnected || !gestureFresh())) {
          report(this.action);
          return;
        }
        return realReqSubmit.apply(this, arguments);
      };
    }
  } catch (e) {}
})();"#;

fn build_child_webview_init_script(
    shield_enabled: bool,
    cosmetic_css: &str,
    extension_js: &str,
    spellcheck: bool,
    bridge_secret: &str,
    is_incognito: bool,
) -> String {
    let ad_json = serde_json::to_string(AD_DOMAINS).unwrap_or_else(|_| "[]".to_string());
    let tracker_json = serde_json::to_string(TRACKER_DOMAINS).unwrap_or_else(|_| "[]".to_string());
    let css_json = serde_json::to_string(cosmetic_css).unwrap_or_else(|_| "\"\"".to_string());
    let ext_json = serde_json::to_string(extension_js).unwrap_or_else(|_| "\"\"".to_string());
    let bridge_secret_json = serde_json::to_string(bridge_secret).unwrap_or_else(|_| "\"\"".to_string());

    format!(
        r#"(function() {{
  if (window.__crownChildInitDone) return;
  window.__crownChildInitDone = true;
  const SHIELD_ON = {shield_enabled};
  const IS_INCOGNITO = {is_incognito};
  const AD_LIST = {ad_json};
  const TRACKER_LIST = {tracker_json};
  const BRIDGE_SECRET = {bridge_secret_json};
  const NATIVE_POST = (window.chrome && window.chrome.webview && typeof window.chrome.webview.postMessage === 'function')
    ? window.chrome.webview.postMessage.bind(window.chrome.webview)
    : null;
  function postBridge(msg) {{
    try {{
      if (NATIVE_POST) NATIVE_POST(BRIDGE_SECRET + ':' + msg);
    }} catch (e) {{}}
  }}
  let currentCss = {css_json};
  let currentExtJs = {ext_json};
  let currentSpellcheck = {spellcheck};
  const isYt = /(^|\.)youtube(-nocookie)?\.com$/i.test(window.location.hostname);

  function matchHost(urlStr, list) {{
    try {{
      const u = new URL(urlStr, window.location.href);
      const h = u.hostname.toLowerCase();
      return list.some(d => h === d || h.endsWith('.' + d)) ? h : null;
    }} catch (e) {{
      return null;
    }}
  }}

  function shouldBlock(urlStr) {{
    if (!SHIELD_ON || !urlStr) return false;
    if (matchHost(urlStr, AD_LIST) || matchHost(urlStr, TRACKER_LIST)) return true;
    if (isYt) {{
      try {{
        const u = new URL(urlStr, window.location.href);
        const p = u.pathname || '';
        const q = u.search || '';
        if (
          p.startsWith('/pagead/') ||
          p.startsWith('/api/stats/ads') ||
          p.startsWith('/get_midroll_info') ||
          p.startsWith('/youtubei/v1/player/ad_break') ||
          (p.startsWith('/get_video_info') && q.includes('adunit'))
        ) {{
          return true;
        }}
      }} catch (e) {{}}
    }}
    return false;
  }}

  function getBlockedMockPayload(urlStr) {{
    try {{
      const u = new URL(urlStr, window.location.href);
      const h = u.hostname.toLowerCase();
      const p = (u.pathname || '').toLowerCase();
      if ((h === 'doubleclick.net' || h.endsWith('.doubleclick.net')) && p === '/instream/ad_status.js') {{
        return {{ body: 'window.google_ad_status = 1;\n', contentType: 'application/javascript' }};
      }}
      if ((h === 'googlesyndication.com' || h.endsWith('.googlesyndication.com')) && p === '/pagead/js/adsbygoogle.js') {{
        return {{
          body: 'self.adsbygoogle=self.adsbygoogle||{{loaded:true,push:function(){{}}}};\n',
          contentType: 'application/javascript'
        }};
      }}
      if (p.endsWith('.js') || p.endsWith('.mjs')) {{
        return {{ body: '/* blocked */\n', contentType: 'application/javascript' }};
      }}
    }} catch (e) {{}}
    return {{ body: '{{}}', contentType: 'application/json' }};
  }}

  const YT_AD_KEYS = [
    'adPlacements',
    'playerAds',
    'adSlots',
    'adBreakHeartbeatParams',
    'adBreakParams',
    'enforcementMessageViewModel',
    'bkaEnforcementMessageViewModel'
  ];
  const YT_RECURSE_KEYS = [
    'playerResponse',
    'response',
    'onResponseReceivedEndpoints',
    'onResponseReceivedActions',
    'actions',
    'entries',
    'endpoint',
    'watchEndpoint',
    'unserializedPrefetchData',
    'command',
    'reelWatchEndpoint',
    'auxiliaryUi',
    'messageRenderers',
    'openPopupAction',
    'popup',
    'confirmDialogRenderer'
  ];

  function hasYtEnforcementPopup(obj, depth) {{
    const d = depth || 0;
    if (!obj || typeof obj !== 'object' || d > 5) return false;
    if ('enforcementMessageViewModel' in obj || 'bkaEnforcementMessageViewModel' in obj) return true;
    const keys = ['popup', 'openPopupAction', 'confirmDialogRenderer', 'content'];
    for (let i = 0; i < keys.length; i++) {{
      const k = keys[i];
      if (obj[k] && typeof obj[k] === 'object' && hasYtEnforcementPopup(obj[k], d + 1)) {{
        return true;
      }}
    }}
    return false;
  }}

  function stripYtAds(obj, depth) {{
    const d = depth || 0;
    if (!obj || typeof obj !== 'object' || d > 10) return obj;
    if (Array.isArray(obj)) {{
      for (let i = obj.length - 1; i >= 0; i--) {{
        const item = obj[i];
        if (item && typeof item === 'object') {{
          if (item.reelWatchEndpoint && item.reelWatchEndpoint.adClientParams && item.reelWatchEndpoint.adClientParams.isAd) {{
            obj.splice(i, 1);
            continue;
          }}
          if (item.openPopupAction && hasYtEnforcementPopup(item.openPopupAction, 0)) {{
            obj.splice(i, 1);
            continue;
          }}
          stripYtAds(item, d + 1);
        }}
      }}
      return obj;
    }}
    if (
      obj.unserializedPrefetchData &&
      obj.unserializedPrefetchData.playerResponse &&
      (obj.unserializedPrefetchData.playerResponse.adPlacements || obj.unserializedPrefetchData.playerResponse.adSlots)
    ) {{
      try {{ delete obj.unserializedPrefetchData; }} catch (e) {{ obj.unserializedPrefetchData = undefined; }}
    }}
    for (let i = 0; i < YT_AD_KEYS.length; i++) {{
      const k = YT_AD_KEYS[i];
      if (k in obj) {{
        try {{ delete obj[k]; }} catch (e) {{ obj[k] = undefined; }}
      }}
    }}
    if (obj.reelWatchEndpoint && obj.reelWatchEndpoint.adClientParams && obj.reelWatchEndpoint.adClientParams.isAd) {{
      try {{ delete obj.reelWatchEndpoint; }} catch (e) {{}}
    }}
    for (let i = 0; i < YT_RECURSE_KEYS.length; i++) {{
      const rk = YT_RECURSE_KEYS[i];
      if (rk in obj && obj[rk] && typeof obj[rk] === 'object') {{
        stripYtAds(obj[rk], d + 1);
      }}
    }}
    return obj;
  }}

  function hasYtAdKeysInText(text) {{
    return (
      typeof text === 'string' &&
      (text.includes('"adPlacements"') ||
        text.includes('"adSlots"') ||
        text.includes('"playerAds"') ||
        text.includes('"adBreakHeartbeatParams"') ||
        text.includes('"enforcementMessageViewModel"') ||
        text.includes('"bkaEnforcementMessageViewModel"'))
    );
  }}

  function rewriteYtPlayerJsonText(text) {{
    if (!hasYtAdKeysInText(text)) {{
      return text;
    }}
    return text
      .replace(/"adPlacements"/g, '"no_ads"')
      .replace(/"adSlots"/g, '"no_ads_slots"')
      .replace(/"playerAds"/g, '"no_player_ads"')
      .replace(/"adBreakHeartbeatParams"/g, '"no_ad_heartbeat"')
      .replace(/"bkaEnforcementMessageViewModel"/g, '"no_bka_enforcement"')
      .replace(/"enforcementMessageViewModel"/g, '"no_enforcement"');
  }}

  function isYtApiRewriteTarget(urlStr) {{
    if (!urlStr || typeof urlStr !== 'string') return false;
    return (
      urlStr.includes('/youtubei/v1/player') ||
      urlStr.includes('/youtubei/v1/get_watch') ||
      urlStr.includes('/youtubei/v1/next') ||
      urlStr.includes('/playlist') ||
      urlStr.includes('/resolve_url') ||
      urlStr.includes('/reel_watch_sequence')
    );
  }}

  // Brave active serverContract + JSON.stringify recovery & snackbar suppression (iodk_youtube_rules.txt lines 661-667, 680)
  const YT_RECOVERY_TOKENS = ['channel', 'yahi', 'inline', 'oaeb'];
  let ytRemainingTokens = YT_RECOVERY_TOKENS.slice();
  let ytNeedReload = false;
  let origYtUserAgent = null;

  function isYtPremiumActive() {{
    try {{
      const iconType = window.ytInitialData &&
        window.ytInitialData.topbar &&
        window.ytInitialData.topbar.desktopTopbarRenderer &&
        window.ytInitialData.topbar.desktopTopbarRenderer.logo &&
        window.ytInitialData.topbar.desktopTopbarRenderer.logo.topbarLogoRenderer &&
        window.ytInitialData.topbar.desktopTopbarRenderer.logo.topbarLogoRenderer.iconImage &&
        window.ytInitialData.topbar.desktopTopbarRenderer.logo.topbarLogoRenderer.iconImage.iconType;
      if (iconType === 'YOUTUBE_PREMIUM_LOGO') return true;
      const masthead = document.getElementById('masthead');
      if (masthead && masthead.attributes && masthead.attributes['logo-type'] && masthead.attributes['logo-type'].value === 'YOUTUBE_PREMIUM_LOGO') {{
        return true;
      }}
    }} catch (e) {{}}
    return false;
  }}

  function setYtUAToken(token) {{
    try {{
      const client = window.ytcfg && window.ytcfg.data_ && window.ytcfg.data_.INNERTUBE_CONTEXT && window.ytcfg.data_.INNERTUBE_CONTEXT.client;
      if (!client || typeof client.userAgent !== 'string') return;
      if (origYtUserAgent === null) {{
        origYtUserAgent = client.userAgent;
      }}
      if (token) {{
        const match = origYtUserAgent.match(/Mozilla\/5\.0 \([^)]+/);
        const prefix = match ? match[0] : null;
        client.userAgent = prefix ? origYtUserAgent.replace(prefix, prefix + '; ' + token) : origYtUserAgent;
      }} else {{
        client.userAgent = origYtUserAgent;
      }}
    }} catch (e) {{}}
  }}

  function getYtPlayerState() {{
    const player = document.getElementById('movie_player');
    if (!player) return {{}};
    return {{
      player: player,
      response: typeof player.getPlayerResponse === 'function' ? player.getPlayerResponse() : null,
      stats: typeof player.getStatsForNerds === 'function' ? player.getStatsForNerds() : null,
      progress: typeof player.getProgressState === 'function' ? player.getProgressState() : null,
      buffer: typeof player.getPlayerStateObject === 'function' && player.getPlayerStateObject() ? player.getPlayerStateObject().isBuffering : false
    }};
  }}

  function isYtStuckAtZero(buffer, stats, tokens) {{
    return Boolean(
      buffer &&
      stats &&
      stats.buffer_health_seconds === '0.00 s' &&
      stats.resolution === '0x0' &&
      tokens.length > 0
    );
  }}

  function checkAndRecoverYtPlayer() {{
    try {{
      if (
        isYtPremiumActive() ||
        window.location.href.startsWith('https://www.youtube.com/tv#/') ||
        window.location.href.startsWith('https://www.youtube.com/embed/')
      ) return;
      const state = getYtPlayerState();
      const player = state.player;
      const response = state.response;
      const stats = state.stats;
      const progress = state.progress;
      const buffer = state.buffer;
      if (!player) return;

      if (window.location.href.includes('/watch?') || window.location.href.includes('/embed/')) {{
        if (
          (progress && progress.duration > 0 && (progress.loaded < progress.duration || progress.duration - progress.current > 1)) ||
          (response && response.videoDetails && response.videoDetails.isLive)
        ) {{
          if (stats && !(stats.debug_info && typeof stats.debug_info.startsWith === 'function' && stats.debug_info.startsWith('SSAP, AD'))) {{
            const params = new URLSearchParams(window.location.search);
            const videoId = response && response.videoDetails && response.videoDetails.videoId ? response.videoDetails.videoId : params.get('v');
            const startSeconds = (response && response.playerConfig && response.playerConfig.playbackStartConfig && response.playerConfig.playbackStartConfig.startSeconds) || parseInt(params.get('t') || '0', 10) || 0;
            const errScreen = response && response.playabilityStatus ? response.playabilityStatus.errorScreen : null;
            const errRuns = errScreen ? JSON.stringify(
              (errScreen.playerErrorMessageRenderer && errScreen.playerErrorMessageRenderer.subreason && errScreen.playerErrorMessageRenderer.subreason.runs) ||
              (errScreen.playerInterstitialRenderer && errScreen.playerInterstitialRenderer.content && errScreen.playerInterstitialRenderer.content.interstitialViewModel && errScreen.playerInterstitialRenderer.content.interstitialViewModel.description && errScreen.playerInterstitialRenderer.content.interstitialViewModel.description.commandRuns)
            ) : '';

            if (
              response &&
              response.playabilityStatus &&
              response.playabilityStatus.status === 'UNPLAYABLE' &&
              !(errScreen && errScreen.playerErrorMessageRenderer && errScreen.playerErrorMessageRenderer.playerCaptchaViewModel) &&
              errRuns &&
              errRuns.includes('WEB_PAGE_TYPE_UNKNOWN') &&
              errRuns.includes('https://support.google.com/youtube/answer/3037019')
            ) {{
              ytRemainingTokens = ytRemainingTokens.slice(1);
              setYtUAToken(ytRemainingTokens.length > 0 ? ytRemainingTokens[0] : '');
              ytNeedReload = false;
              if (videoId && typeof player.loadVideoById === 'function') {{
                player.loadVideoById(videoId, startSeconds);
              }}
            }} else if (ytRemainingTokens.length === 0) {{
              ytNeedReload = false;
              setYtUAToken('');
            }} else if (isYtStuckAtZero(buffer, stats, ytRemainingTokens) && ytNeedReload) {{
              setYtUAToken(ytRemainingTokens[0]);
              ytNeedReload = false;
              if (videoId && typeof player.loadVideoById === 'function') {{
                player.loadVideoById(videoId, startSeconds);
              }}
            }} else if (
              !ytNeedReload &&
              progress &&
              progress.current - startSeconds > 0.1 &&
              progress.current - startSeconds < 5 &&
              window.location.href.includes('&list=') &&
              typeof player.getPlaylistId === 'function' &&
              player.getPlaylistId() === null
            ) {{
              const pm = document.querySelector('yt-playlist-manager');
              const pd = pm && typeof pm.getPlaylistData === 'function' ? pm.getPlaylistData() : null;
              if (pd) {{
                if (typeof pm.setPlaylistData === 'function') pm.setPlaylistData(pd);
                if (typeof pm.setPlayerPlaybackControlData === 'function') pm.setPlayerPlaybackControlData({{ playlistPanelRenderer: pd }});
              }}
            }}
            return;
          }}
          if (stats && progress && progress.duration > 0 && typeof player.seekTo === 'function') {{
            player.seekTo(progress.duration);
          }}
        }}
      }} else {{
        ytRemainingTokens = YT_RECOVERY_TOKENS.slice();
      }}
    }} catch (e) {{}}
  }}

  function markYtStallAndRecover() {{
    try {{
      const state = getYtPlayerState();
      if (state.player && isYtStuckAtZero(state.buffer, state.stats, ytRemainingTokens)) {{
        const baseUrl = state.response &&
          state.response.playbackTracking &&
          state.response.playbackTracking.videostatsPlaybackUrl &&
          state.response.playbackTracking.videostatsPlaybackUrl.baseUrl;
        if (typeof baseUrl === 'string' && baseUrl.includes('reloadxhr')) {{
          ytRemainingTokens = ytRemainingTokens.slice(1);
        }}
        ytNeedReload = true;
        checkAndRecoverYtPlayer();
      }}
    }} catch (e) {{}}
  }}

  let lastYtEnforcementResumeAt = 0;
  let lastYtEnforcementDismissAt = 0;

  function resumeYtPlayerAfterEnforcement() {{
    try {{
      const now = Date.now();
      if (now - lastYtEnforcementResumeAt < 4000) return;
      if (now - lastYtEnforcementDismissAt > 2000) return;
      const player = document.getElementById('movie_player');
      const vid = player ? player.querySelector('video') : document.querySelector('video');
      if (vid && vid.paused && !vid.ended && vid.readyState >= 2) {{
        lastYtEnforcementResumeAt = now;
        if (player && typeof player.playVideo === 'function') {{
          player.playVideo();
        }} else if (typeof vid.play === 'function') {{
          vid.play().catch(function() {{}});
        }}
      }}
    }} catch (e) {{}}
  }}

  function dismissYtInterruptionToasts(triggeredByEnforcement) {{
    try {{
      const toasts = document.querySelectorAll('tp-yt-paper-toast#toast, #toast, .ytSnackbarContainerOpened, yt-snackbar-view-model');
      for (let i = 0; i < toasts.length; i++) {{
        const el = toasts[i];
        const hasHelpLink = el.querySelector && el.querySelector('a[href*="3037019"], yt-formatted-string#text.yt-notification-action-renderer, .snackbarViewModelSwipeable');
        const txt = el.textContent || '';
        if (hasHelpLink || txt.includes('Experiencing interruptions')) {{
          el.style.setProperty('display', 'none', 'important');
          el.style.setProperty('visibility', 'hidden', 'important');
          el.style.setProperty('opacity', '0', 'important');
          if (typeof el.close === 'function') {{
            try {{ el.close(); }} catch (e) {{}}
          }}
        }}
      }}

      let dismissedEnforcement = Boolean(triggeredByEnforcement);
      const dialogs = document.querySelectorAll('tp-yt-paper-dialog, ytd-enforcement-message-view-model');
      for (let i = 0; i < dialogs.length; i++) {{
        const node = dialogs[i];
        const isModel = node.tagName === 'YTD-ENFORCEMENT-MESSAGE-VIEW-MODEL';
        const hasModel = !isModel && Boolean(node.querySelector && node.querySelector('ytd-enforcement-message-view-model, a[href*="allow_youtube_ads"]'));
        const txt = node.textContent || '';
        if (isModel || hasModel || txt.includes('Ad blockers are not allowed on YouTube')) {{
          dismissedEnforcement = true;
          const dlg = isModel && node.closest ? (node.closest('tp-yt-paper-dialog') || node) : node;
          dlg.style.setProperty('display', 'none', 'important');
          dlg.style.setProperty('visibility', 'hidden', 'important');
          dlg.style.setProperty('opacity', '0', 'important');
          if (typeof dlg.close === 'function') {{
            try {{ dlg.close(); }} catch (e) {{}}
          }}
          try {{ dlg.removeAttribute('opened'); }} catch (e) {{}}
          try {{ dlg.setAttribute('aria-hidden', 'true'); }} catch (e) {{}}
        }}
      }}

      if (dismissedEnforcement) {{
        lastYtEnforcementDismissAt = Date.now();
        // Clear orphaned overlay backdrop & scroll lock only if no other visible Polymer dialog is open
        const allDialogs = document.querySelectorAll('tp-yt-paper-dialog');
        let otherOpen = false;
        for (let i = 0; i < allDialogs.length; i++) {{
          const d = allDialogs[i];
          if (
            d.hasAttribute('opened') &&
            d.getAttribute('aria-hidden') !== 'true' &&
            d.style.display !== 'none'
          ) {{
            otherOpen = true;
            break;
          }}
        }}
        if (!otherOpen) {{
          const backdrops = document.querySelectorAll('tp-yt-iron-overlay-backdrop.opened, tp-yt-iron-overlay-backdrop[opened]');
          for (let i = 0; i < backdrops.length; i++) {{
            try {{
              backdrops[i].classList.remove('opened');
              backdrops[i].removeAttribute('opened');
              backdrops[i].style.setProperty('display', 'none', 'important');
            }} catch (e) {{}}
          }}
          if (document.documentElement && document.documentElement.style.overflow === 'hidden') {{
            document.documentElement.style.overflow = '';
          }}
          if (document.body && document.body.style.overflow === 'hidden') {{
            document.body.style.overflow = '';
          }}
        }}
        resumeYtPlayerAfterEnforcement();
        setTimeout(resumeYtPlayerAfterEnforcement, 250);
      }}
    }} catch (e) {{}}
  }}

  function onYtStallSignal() {{
    dismissYtInterruptionToasts();
    markYtStallAndRecover();
    if (typeof requestAnimationFrame === 'function') {{
      requestAnimationFrame(function() {{
        dismissYtInterruptionToasts();
        markYtStallAndRecover();
      }});
    }}
    setTimeout(function() {{
      dismissYtInterruptionToasts();
      markYtStallAndRecover();
    }}, 16);
    setTimeout(function() {{
      dismissYtInterruptionToasts();
      markYtStallAndRecover();
    }}, 50);
    setTimeout(function() {{
      dismissYtInterruptionToasts();
      markYtStallAndRecover();
    }}, 150);
  }}

  if (SHIELD_ON) {{
    if (isYt) {{
      // Brave doubleclick_instream_ad_status.js shim
      try {{ window.google_ad_status = 1; }} catch (e) {{}}

      // Monotonic performance.now() guard (Brave brave-youtube-navigation-fix.js)
      try {{
        const origPerfNow = window.performance.now;
        let prevNow = 0;
        window.performance.now = function() {{
          let cur = origPerfNow.apply(this, arguments);
          if (cur <= prevNow) cur = prevNow + Number.EPSILON * 100000;
          return (prevNow = cur);
        }};
      }} catch (e) {{}}

      // Brave nano-stb: accelerate YouTube's 17000ms [native code] ad-wait timer by 0.001x -> 17ms (iodk_youtube_rules.txt line 680)
      try {{
        const origSetTimeout = window.setTimeout;
        const fnToStr = Function.prototype.toString;
        window.setTimeout = function(fn, delay) {{
          if (delay === 17000 && typeof fn === 'function') {{
            try {{
              if (fnToStr.call(fn).includes('[native code]')) {{
                arguments[1] = 17;
              }}
            }} catch (e) {{}}
          }}
          return origSetTimeout.apply(this, arguments);
        }};
      }} catch (e) {{}}

      // Neutralize YouTube onAbnormalityDetected (iodk_youtube_rules.txt line 661)
      try {{
        const origThen = window.Promise.prototype.then;
        const fnToStr = Function.prototype.toString;
        window.Promise.prototype.then = function(onFulfilled, onRejected) {{
          if (typeof onFulfilled === 'function') {{
            try {{
              const s = fnToStr.call(onFulfilled);
              if (s.includes('onAbnormalityDetected')) {{
                onFulfilled = function() {{}};
              }}
            }} catch (e) {{}}
          }}
          return origThen.call(this, onFulfilled, onRejected);
        }};
      }} catch (e) {{}}

      // Suppress "Experiencing interruptions?" onSnackbarMessage popup & trigger SABR recovery if stuck at 0x0
      try {{
        const origMapHas = window.Map.prototype.has;
        window.Map.prototype.has = function(key) {{
          if (key === 'onSnackbarMessage' && !ytNeedReload) {{
            try {{ onYtStallSignal(); }} catch (e) {{}}
          }}
          return origMapHas.apply(this, arguments);
        }};
        const origMapGet = window.Map.prototype.get;
        window.Map.prototype.get = function(key) {{
          const val = origMapGet.apply(this, arguments);
          if (key === 'onSnackbarMessage' && typeof val === 'function') {{
            if (!val.__crownWrapped) {{
              const wrapped = function() {{
                try {{
                  const argStr = JSON.stringify(arguments[0] || '');
                  if (argStr && (argStr.includes('3037019') || argStr.includes('interruptions'))) {{
                    onYtStallSignal();
                    return;
                  }}
                }} catch (e) {{}}
                return val.apply(this, arguments);
              }};
              wrapped.__crownWrapped = val;
              val.__crownWrapped = wrapped;
            }}
            return val.__crownWrapped;
          }}
          return val;
        }};
      }} catch (e) {{}}

      // Intercept YouTube Polymer popup/snackbar actions (3037019 & enforcement modals) before opening
      try {{
        function interceptYtInterruptionAction(ev) {{
          try {{
            const d = ev && ev.detail;
            if (!d) return;
            const str = JSON.stringify(d);
            if (!str) return;
            if (str.includes('3037019') || str.includes('Experiencing interruptions')) {{
              ev.preventDefault();
              ev.stopImmediatePropagation();
              onYtStallSignal();
              return;
            }}
            if (
              str.includes('enforcementMessageViewModel') ||
              str.includes('bkaEnforcementMessageViewModel') ||
              str.includes('ytd-enforcement-message-view-model') ||
              str.includes('Ad blockers are not allowed') ||
              str.includes('allow_youtube_ads')
            ) {{
              ev.preventDefault();
              ev.stopImmediatePropagation();
              dismissYtInterruptionToasts(true);
            }}
          }} catch (e) {{}}
        }}
        window.addEventListener('yt-action', interceptYtInterruptionAction, true);
      }} catch (e) {{}}

      // Detect 104/105-byte Uint8Array SABR ad-backoff chunk (iodk_youtube_rules.txt line 661)
      try {{
        const origArrayPush = window.Array.prototype.push;
        window.Array.prototype.push = function(firstArg) {{
          if (
            firstArg &&
            typeof firstArg === 'object' &&
            firstArg.constructor &&
            firstArg.constructor.name === 'Uint8Array' &&
            firstArg.buffer &&
            firstArg.buffer.byteLength === firstArg.length &&
            (firstArg.length === 104 || firstArg.length === 105)
          ) {{
            try {{ onYtStallSignal(); }} catch (e) {{}}
          }}
          return origArrayPush.apply(this, arguments);
        }};
      }} catch (e) {{}}

      // Brave active JSON.stringify recovery rules (iodk_youtube_rules.txt lines 662-667)
      try {{
        const origStringify = JSON.stringify;
        JSON.stringify = function(val) {{
          if (val && typeof val === 'object') {{
            try {{
              const ua = val.context && val.context.client && typeof val.context.client.userAgent === 'string'
                ? val.context.client.userAgent
                : '';
              if (val.attestationRequest && ua) {{
                if (ua.includes('channel') && val.context.client.clientName === 'WEB') {{
                  val.context.client.clientScreen = 'CHANNEL';
                }}
                if (ua.includes('yahi')) {{
                  val.params = 'YAHI';
                }}
                if (ua.includes('inline') && val.playbackContext && val.playbackContext.contentPlaybackContext) {{
                  val.playbackContext.contentPlaybackContext.isInlinePlaybackNoAd = true;
                }}
                if (ua.includes('oaeb')) {{
                  val.params = 'oAEBogYBLg';
                }}
                if (
                  /(adunit|channel|inline|yahi|oaeb|eafg|yaf4)/.test(ua) &&
                  val.playbackContext &&
                  val.playbackContext.contentPlaybackContext &&
                  typeof val.playbackContext.contentPlaybackContext.referer === 'string'
                ) {{
                  val.playbackContext.contentPlaybackContext.referer =
                    val.playbackContext.contentPlaybackContext.referer.replace(/(?:#reloadxhr)?$/, '#reloadxhr');
                }}
              }}
              if (val.createCommentParams && ua) {{
                val.context.client.userAgent = ua.replace(/; (adunit|channel|inline|yahi|oaeb|eafg|yaf4)\b/, '');
              }}
            }} catch (e) {{}}
          }}
          return origStringify.apply(this, arguments);
        }};
      }} catch (e) {{}}

      try {{
        let _ytInitPlayerResp = stripYtAds(window.ytInitialPlayerResponse);
        Object.defineProperty(window, 'ytInitialPlayerResponse', {{
          configurable: true,
          enumerable: true,
          get: function() {{ return _ytInitPlayerResp; }},
          set: function(val) {{ _ytInitPlayerResp = stripYtAds(val); }}
        }});
      }} catch (e) {{}}

      const origJsonParse = JSON.parse;
      JSON.parse = function(text, reviver) {{
        if (hasYtAdKeysInText(text)) {{
          const cleanText = rewriteYtPlayerJsonText(text);
          const res = origJsonParse.call(this, cleanText, reviver);
          if (res && typeof res === 'object') {{
            return stripYtAds(res);
          }}
          return res;
        }}
        return origJsonParse.call(this, text, reviver);
      }};

      const origRespJson = Response.prototype.json;
      Response.prototype.json = function() {{
        const respUrl = this.url || '';
        if (isYtApiRewriteTarget(respUrl) || respUrl.includes('/youtubei/v1/reel/')) {{
          return origRespJson.apply(this, arguments).then(stripYtAds);
        }}
        return origRespJson.apply(this, arguments);
      }};

      const origRespText = Response.prototype.text;
      Response.prototype.text = function() {{
        const respUrl = this.url || '';
        if (isYtApiRewriteTarget(respUrl)) {{
          return origRespText.apply(this, arguments).then(rewriteYtPlayerJsonText);
        }}
        return origRespText.apply(this, arguments);
      }};
    }}
  }}

  const origFetch = window.fetch;
  if (origFetch) {{
    window.fetch = function(input, init) {{
      const u = typeof input === 'string' ? input : (input && input.url ? input.url : '');
      if (shouldBlock(u)) {{
        const mock = getBlockedMockPayload(u);
        return Promise.resolve(new Response(mock.body, {{
          status: 200,
          statusText: 'OK',
          headers: {{ 'Content-Type': mock.contentType }}
        }}));
      }}
      if (SHIELD_ON && isYt && isYtApiRewriteTarget(u)) {{
        return origFetch.apply(this, arguments).then(function(responseBefore) {{
          if (!responseBefore || !responseBefore.ok || typeof responseBefore.clone !== 'function') {{
            return responseBefore;
          }}
          let clone;
          try {{
            clone = responseBefore.clone();
          }} catch (e) {{
            return responseBefore;
          }}
          return clone.text().then(function(textBefore) {{
            const textAfter = rewriteYtPlayerJsonText(textBefore);
            if (textAfter === textBefore) {{
              return responseBefore;
            }}
            const responseAfter = new Response(textAfter, {{
              status: responseBefore.status,
              statusText: responseBefore.statusText,
              headers: responseBefore.headers
            }});
            try {{
              Object.defineProperties(responseAfter, {{
                ok: {{ value: responseBefore.ok }},
                redirected: {{ value: responseBefore.redirected }},
                type: {{ value: responseBefore.type }},
                url: {{ value: responseBefore.url }}
              }});
            }} catch (e) {{}}
            return responseAfter;
          }}).catch(function() {{
            return responseBefore;
          }});
        }});
      }}
      return origFetch.apply(this, arguments);
    }};
  }}

  const origOpen = XMLHttpRequest.prototype.open;
  XMLHttpRequest.prototype.open = function(method, url) {{
    const u = String(url || '');
    this._crownUrl = u;
    if (shouldBlock(u)) this._crownBlocked = true;
    return origOpen.apply(this, arguments);
  }};
  const origSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.send = function() {{
    if (this._crownBlocked) {{
      const xhr = this;
      const mock = getBlockedMockPayload(this._crownUrl);
      try {{
        Object.defineProperty(xhr, 'readyState', {{ configurable: true, get: function() {{ return 4; }} }});
        Object.defineProperty(xhr, 'status', {{ configurable: true, get: function() {{ return 200; }} }});
        Object.defineProperty(xhr, 'statusText', {{ configurable: true, get: function() {{ return 'OK'; }} }});
        Object.defineProperty(xhr, 'responseText', {{ configurable: true, get: function() {{ return mock.body; }} }});
        Object.defineProperty(xhr, 'response', {{ configurable: true, get: function() {{ return mock.body; }} }});
      }} catch (e) {{}}
      Promise.resolve().then(function() {{
        try {{ xhr.dispatchEvent(new Event('readystatechange')); }} catch (e) {{}}
        try {{ xhr.dispatchEvent(new ProgressEvent('load')); }} catch (e) {{}}
        try {{ xhr.dispatchEvent(new ProgressEvent('loadend')); }} catch (e) {{}}
      }});
      return;
    }}
    if (SHIELD_ON && isYt && isYtApiRewriteTarget(this._crownUrl)) {{
      const xhr = this;
      xhr.addEventListener('readystatechange', function() {{
        if (xhr.readyState === 4 && (xhr.responseType === '' || xhr.responseType === 'text')) {{
          try {{
            const raw = xhr.responseText;
            if (hasYtAdKeysInText(raw)) {{
              const cleaned = rewriteYtPlayerJsonText(raw);
              Object.defineProperty(xhr, 'responseText', {{ configurable: true, get: function() {{ return cleaned; }} }});
              Object.defineProperty(xhr, 'response', {{ configurable: true, get: function() {{ return cleaned; }} }});
            }}
          }} catch (e) {{}}
        }}
      }});
    }}
    return origSend.apply(this, arguments);
  }};

  window.__crownSetMuted = function(muted) {{
    const m = Boolean(muted);
    window.__crownTabMuted = m;
    document.querySelectorAll('video, audio').forEach(function(el) {{
      try {{ el.muted = m; }} catch(e) {{}}
    }});
  }};

  document.addEventListener('pointerdown', function() {{
    postBridge('crown:child-pointerdown');
  }}, true);

  document.addEventListener('keydown', function(e) {{
    if (!(e.ctrlKey || e.metaKey) || e.altKey) return;
    let zoomMsg = null;
    if (e.key === '=' || e.key === '+') zoomMsg = 'crown:zoom:in';
    else if (e.key === '-' || e.key === '_') zoomMsg = 'crown:zoom:out';
    else if (e.key === '0') zoomMsg = 'crown:zoom:reset';
    if (zoomMsg) {{
      e.preventDefault();
      postBridge(zoomMsg);
    }}
  }}, true);

  window.addEventListener('wheel', function(e) {{
    if (!(e.ctrlKey || e.metaKey) || e.deltaY === 0) return;
    e.preventDefault();
    const zoomMsg = e.deltaY < 0 ? 'crown:zoom:in' : 'crown:zoom:out';
    postBridge(zoomMsg);
  }}, {{ passive: false, capture: true }});

  document.addEventListener('play', function(e) {{
    if (e.target && (e.target.tagName === 'VIDEO' || e.target.tagName === 'AUDIO') && window.__crownTabMuted) {{
      try {{ e.target.muted = true; }} catch(err) {{}}
    }}
  }}, true);

  const YT_COSMETIC_CSS = 'ytd-ad-slot-renderer, ytd-promoted-sparkles-web-renderer, ytd-display-ad-renderer, ytd-companion-slot-renderer, ytd-banner-promo-renderer, ytd-in-feed-ad-layout-renderer, ad-slot-renderer, ytd-rich-item-renderer:has(ytd-ad-slot-renderer), ytd-rich-item-renderer:has(ytd-in-feed-ad-layout-renderer), ytd-rich-section-renderer:has(ytd-statement-banner-renderer), ytd-rich-section-renderer:has(ytd-brand-video-singleton-renderer), #masthead-ad, ytd-primetime-promo-renderer, ytd-statement-banner-renderer, ytd-compact-promoted-video-renderer, ytd-promoted-video-renderer, ytd-action-companion-ad-renderer, ytd-engagement-panel-section-list-renderer[target-id="engagement-panel-ads"], ytd-rich-item-renderer:has(ad-slot-renderer), ytd-rich-section-renderer:has(ad-slot-renderer), ytd-rich-section-renderer:has(ytd-ad-slot-renderer), ytd-rich-section-renderer:has(ytd-banner-promo-renderer), ytd-rich-section-renderer:has(ytd-primetime-promo-renderer), ytd-rich-section-renderer:has(#masthead-ad), #toast:has(> #text-container > yt-formatted-string#text.yt-notification-action-renderer), #toast:has(yt-formatted-string#text.yt-notification-action-renderer), tp-yt-paper-toast#toast:has(yt-formatted-string#text.yt-notification-action-renderer), tp-yt-paper-toast#toast:has(a[href*="3037019"]), yt-notification-action-renderer:has(a[href*="3037019"]), .ytSnackbarContainerOpened:has(.snackbarViewModelSwipeable), .ytSnackbarContainerOpened:has(a[href*="3037019"]), yt-snackbar-view-model:has(a[href*="3037019"]), ytd-enforcement-message-view-model, tp-yt-paper-dialog:has(ytd-enforcement-message-view-model) {{ display: none !important; }}';

  function ensureCosmeticStyle() {{
    try {{
      const host = document.head || document.documentElement;
      if (!host) {{
        if (!window.__crownCosmeticWait && typeof MutationObserver !== 'undefined') {{
          window.__crownCosmeticWait = true;
          const waitObs = new MutationObserver(function() {{
            if (document.head || document.documentElement) {{
              waitObs.disconnect();
              window.__crownCosmeticWait = false;
              ensureCosmeticStyle();
            }}
          }});
          waitObs.observe(document, {{ childList: true }});
        }}
        return;
      }}
      let st = document.getElementById('crown-shield-cosmetic');
      if (!st) {{
        st = document.createElement('style');
        st.id = 'crown-shield-cosmetic';
        host.appendChild(st);
      }} else if (document.head && st.parentNode !== document.head) {{
        document.head.appendChild(st);
      }}
      let fullCss = currentCss || '';
      if (SHIELD_ON && isYt) {{
        fullCss = (fullCss && fullCss.indexOf('ytd-ad-slot-renderer') !== -1) ? fullCss : YT_COSMETIC_CSS;
      }}
      if (st.textContent !== fullCss) {{
        st.textContent = fullCss;
      }}
    }} catch(e) {{}}
  }}

  function applyCosmeticAndExt(forceExt) {{
    ensureCosmeticStyle();
    try {{
      if (document.documentElement) document.documentElement.spellcheck = Boolean(currentSpellcheck);
      if (document.body) document.body.spellcheck = Boolean(currentSpellcheck);
    }} catch(e) {{}}
    try {{
      if (currentExtJs && currentExtJs.trim() && (forceExt || !window.__crownExtApplied)) {{
        window.__crownExtApplied = true;
        (0, eval)(currentExtJs);
      }}
    }} catch(e) {{}}
  }}

  ensureCosmeticStyle();

  try {{
    Object.defineProperty(window, '__crownUpdateSettings', {{
      value: function(css, extJs, spellcheck) {{
        currentCss = css || '';
        const nextExt = extJs || '';
        const extChanged = nextExt !== currentExtJs;
        currentExtJs = nextExt;
        currentSpellcheck = Boolean(spellcheck);
        applyCosmeticAndExt(extChanged);
      }},
      writable: false,
      configurable: false,
      enumerable: false
    }});
  }} catch (e) {{}}

  function skipYouTubeAds() {{
    if (!SHIELD_ON || !isYt) return;
    const player = document.getElementById('movie_player');
    if (!player) return;
    const isAd = player.classList.contains('ad-showing') || player.classList.contains('ad-interrupting');
    const vid = player.querySelector('video');
    if (!isAd) {{
      if (vid && vid.__crownAdMuted) {{
        vid.__crownAdMuted = false;
        vid.muted = Boolean(window.__crownTabMuted);
        if (vid.playbackRate > 2) vid.playbackRate = 1;
      }}
      return;
    }}
    const skipBtn = player.querySelector('.ytp-ad-skip-button, .ytp-ad-skip-button-modern, .ytp-skip-ad-button, .ytp-ad-skip-button-slot button');
    if (skipBtn) {{
      try {{ skipBtn.click(); }} catch (e) {{}}
    }}
    if (vid) {{
      if (!vid.muted) {{
        vid.__crownAdMuted = true;
        vid.muted = true;
      }}
      try {{
        if (vid.duration > 0 && Number.isFinite(vid.duration) && vid.currentTime < vid.duration - 0.1) {{
          vid.currentTime = Math.max(0, vid.duration - 0.05);
        }}
      }} catch (e) {{}}
    }}
  }}

  let ytDocObsAttached = false;
  let ytDocRafPending = false;
  function attachYtPlayerObserver() {{
    if (!SHIELD_ON || !isYt || typeof MutationObserver === 'undefined') return;
    if (!ytDocObsAttached && document.documentElement) {{
      ytDocObsAttached = true;
      const docObs = new MutationObserver(function() {{
        dismissYtInterruptionToasts();
        if (ytNeedReload) {{
          checkAndRecoverYtPlayer();
        }} else if (!ytDocRafPending && typeof requestAnimationFrame === 'function') {{
          ytDocRafPending = true;
          requestAnimationFrame(function() {{
            ytDocRafPending = false;
            checkAndRecoverYtPlayer();
          }});
        }}
      }});
      docObs.observe(document.documentElement, {{ childList: true, subtree: true }});
    }}
    const player = document.getElementById('movie_player');
    if (!player || player.__crownPlayerObserved) return;
    player.__crownPlayerObserved = true;
    const obs = new MutationObserver(function() {{
      dismissYtInterruptionToasts();
      skipYouTubeAds();
      checkAndRecoverYtPlayer();
    }});
    obs.observe(player, {{ attributes: true, attributeFilter: ['class'] }});
  }}

  if (SHIELD_ON && isYt) {{
    document.addEventListener('yt-navigate-finish', function() {{
      ensureCosmeticStyle();
      attachYtPlayerObserver();
      skipYouTubeAds();
      checkAndRecoverYtPlayer();
    }});
    document.addEventListener('loadedmetadata', function(e) {{
      if (e.target && e.target.tagName === 'VIDEO') {{
        attachYtPlayerObserver();
        skipYouTubeAds();
      }}
    }}, true);
  }}

  try {{
    if (window === window.top) {{
      let __crownLastReportedUrl = '';
      function reportTopUrl() {{
        try {{
          const href = window.location && window.location.href ? String(window.location.href) : '';
          if (href && (href.startsWith('http://') || href.startsWith('https://')) && href !== __crownLastReportedUrl) {{
            __crownLastReportedUrl = href;
            postBridge('crown:url:' + href);
          }}
        }} catch (e) {{}}
      }}
      const origPush = history.pushState;
      if (typeof origPush === 'function') {{
        history.pushState = function() {{
          const r = origPush.apply(this, arguments);
          reportTopUrl();
          return r;
        }};
      }}
      const origReplace = history.replaceState;
      if (typeof origReplace === 'function') {{
        history.replaceState = function() {{
          const r = origReplace.apply(this, arguments);
          reportTopUrl();
          return r;
        }};
      }}
      window.addEventListener('popstate', reportTopUrl, true);
      window.addEventListener('hashchange', reportTopUrl, true);
      document.addEventListener('yt-navigate-finish', reportTopUrl, true);
      setTimeout(reportTopUrl, 120);

      // Secure HTTPS top-frame login capture (disabled in Incognito; origin resolved authoritatively in Rust)
      if (!IS_INCOGNITO && window.location && window.location.protocol === 'https:') {{
        let __crownLastCapAt = 0;
        let __crownLoginSeen = false;

        function notifyLoginFormPresence() {{
          try {{
            if (__crownLoginSeen) return;
            const pw = document.querySelector('input[type="password"]');
            if (pw) {{
              __crownLoginSeen = true;
              postBridge('crown:login-form-present');
            }}
          }} catch (e) {{}}
        }}

        function findNearestUsername(root, pwEl) {{
          const scope = root || document;
          const candidates = Array.from(scope.querySelectorAll('input[type="email"], input[autocomplete*="username"], input[name*="user" i], input[name*="email" i], input[name*="login" i], input[id*="user" i], input[id*="email" i], input[type="text"]')).filter(function(el) {{
            return el !== pwEl && !el.disabled && el.value && el.value.trim().length > 0 && el.value.trim().length <= 256;
          }});
          return candidates.length ? candidates[0].value.trim() : '';
        }}

        function captureCredentialsFrom(root) {{
          try {{
            const now = Date.now();
            if (now - __crownLastCapAt < 1500) return;
            const scope = root || document;
            const pwInputs = Array.from(scope.querySelectorAll('input[type="password"]')).filter(function(el) {{
              return !el.disabled && el.value && el.value.length >= 1 && el.value.length <= 512;
            }});
            if (!pwInputs.length) return;
            const pwEl = pwInputs[0];
            const password = String(pwEl.value);
            const username = findNearestUsername(pwEl.form || scope, pwEl);
            __crownLastCapAt = now;
            postBridge('crown:cred-capture:' + JSON.stringify({{ username: username, password: password }}));
          }} catch (e) {{}}
        }}

        document.addEventListener('submit', function(e) {{
          if (e && e.target && e.target.tagName === 'FORM') {{
            captureCredentialsFrom(e.target);
          }}
        }}, true);

        document.addEventListener('keydown', function(e) {{
          if (e && e.key === 'Enter' && e.target && e.target.tagName === 'INPUT' && e.target.type === 'password') {{
            captureCredentialsFrom(e.target.form || document);
          }}
        }}, true);

        document.addEventListener('click', function(e) {{
          try {{
            const btn = e && e.target && e.target.closest ? e.target.closest('button, input[type="submit"], [role="button"]') : null;
            if (!btn) return;
            const form = btn.form || (btn.closest ? btn.closest('form') : null);
            if (form && form.querySelector('input[type="password"]')) {{
              captureCredentialsFrom(form);
            }} else if (document.querySelector('input[type="password"]')) {{
              const txt = ((btn.innerText || btn.value || '') + '').toLowerCase();
              if (/sign in|log in|login|continue|next|submit/i.test(txt)) {{
                captureCredentialsFrom(document);
              }}
            }}
          }} catch (err) {{}}
        }}, true);

        setTimeout(notifyLoginFormPresence, 450);
        if (typeof MutationObserver !== 'undefined' && document.documentElement) {{
          const pwObs = new MutationObserver(notifyLoginFormPresence);
          pwObs.observe(document.documentElement, {{ childList: true, subtree: true }});
        }}
      }}
    }}
  }} catch (e) {{}}

  if (document.readyState === 'loading') {{
    document.addEventListener('DOMContentLoaded', function() {{
      applyCosmeticAndExt(false);
      attachYtPlayerObserver();
      skipYouTubeAds();
      if (SHIELD_ON && isYt) {{
        checkAndRecoverYtPlayer();
      }}
    }});
  }} else {{
    applyCosmeticAndExt(false);
    attachYtPlayerObserver();
    skipYouTubeAds();
    if (SHIELD_ON && isYt) {{
      checkAndRecoverYtPlayer();
    }}
  }}
}})();"#,
        shield_enabled = shield_enabled,
        is_incognito = is_incognito,
        ad_json = ad_json,
        tracker_json = tracker_json,
        css_json = css_json,
        ext_json = ext_json,
        spellcheck = spellcheck
    )
}

#[cfg(desktop)]
#[tauri::command]
async fn open_or_navigate_tab_webview(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_id: String,
    url: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    visible: bool,
    shield_enabled: bool,
    cosmetic_css: String,
    extension_js: Option<String>,
    spellcheck: Option<bool>,
    zoom: Option<f64>,
    is_incognito: Option<bool>,
    profile_id: Option<String>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let parsed = Url::parse(url.trim()).map_err(|e| format!("Invalid URL: {}", e))?;
    let scheme = parsed.scheme().to_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err("Only http:// and https:// URLs are supported".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Embedded credentials are not allowed".to_string());
    }
    let host = parsed.host_str().unwrap_or("");
    if is_restricted_network_host_async(host).await {
        return Err("Restricted local/private network address".to_string());
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    if is_unsafe_network_port(port) {
        return Err("Target port is blocked for security reasons".to_string());
    }
    let eval_res = evaluate_url_internal(parsed.as_str());
    if shield_enabled && eval_res.blocked {
        return Err(format!("Blocked by Crown Shield ({})", eval_res.reason.unwrap_or_default()));
    }

    let parent_win = webview.window();
    let incognito = parent_win.label().starts_with("incognito-") || is_incognito.unwrap_or(false);
    let safe_profile_id = if incognito {
        "incognito".to_string()
    } else {
        sanitize_profile_id(profile_id.as_deref())?
    };

    let profile_dir = if !incognito {
        let dir = profile_data_directory(&app, &safe_profile_id)?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Some(dir)
    } else {
        None
    };

    let _lifecycle_guard = webview_lifecycle_lock().lock().await;

    let label = sanitize_profile_webview_label(parent_win.label(), &safe_profile_id, &tab_id);
    let safe_w = width.max(1.0);
    let safe_h = height.max(1.0);
    let spellcheck_val = spellcheck.unwrap_or(true);
    let ext_val = extension_js.unwrap_or_default();

    let next_bounds = (
        x.round() as i32,
        y.round() as i32,
        safe_w.round() as i32,
        safe_h.round() as i32,
        visible,
    );

    if let Ok(mut url_guard) = webview_url_cache().lock() {
        url_guard.insert(label.clone(), parsed.to_string());
    }

    if let Some(existing) = app.get_webview(&label) {
        let mut bounds_changed = true;
        if let Ok(mut guard) = webview_sync_cache().lock() {
            if let Some(prev) = guard.get(&label) {
                bounds_changed = (prev.0, prev.1, prev.2, prev.3, prev.4) != next_bounds;
            }
            let prev_cutouts = guard.get(&label).map(|p| p.5.clone()).unwrap_or_default();
            guard.insert(
                label.clone(),
                (
                    next_bounds.0,
                    next_bounds.1,
                    next_bounds.2,
                    next_bounds.3,
                    next_bounds.4,
                    prev_cutouts,
                ),
            );
        }
        if bounds_changed {
            let _ = existing.set_bounds(Rect {
                position: LogicalPosition::new(x, y).into(),
                size: LogicalSize::new(safe_w, safe_h).into(),
            });
            if visible {
                let _ = existing.show();
            } else {
                let _ = existing.hide();
            }
        }
        if let Some(z) = zoom {
            let _ = existing.set_zoom(z.clamp(0.25, 5.0));
        }
        let popup_allowed_nav = app
            .state::<PopupPermissionState>()
            .config_for_profile(&safe_profile_id)
            .is_allowed_for_url(parsed.as_str());
        existing.navigate(parsed).map_err(|e| e.to_string())?;
        let css_json = serde_json::to_string(&cosmetic_css).unwrap_or_else(|_| "\"\"".to_string());
        let ext_json = serde_json::to_string(&ext_val).unwrap_or_else(|_| "\"\"".to_string());
        let frame_sec_json = webview_frame_secrets()
            .lock()
            .ok()
            .and_then(|g| g.get(&label).cloned())
            .and_then(|s| serde_json::to_string(&s).ok())
            .unwrap_or_else(|| "\"\"".to_string());
        let update_js = format!(
            "window.__crownUpdateSettings && window.__crownUpdateSettings({css_json}, {ext_json}, {spellcheck_val}); window.__crownSetPopupSiteAllowed && window.__crownSetPopupSiteAllowed({frame_sec_json}, {popup_allowed_nav});"
        );
        let _ = existing.eval(&update_js);
        return Ok(());
    }

    let top_secret = generate_bridge_secret();
    let frame_secret = generate_bridge_secret();
    if let Ok(mut sec_guard) = webview_frame_secrets().lock() {
        sec_guard.insert(label.clone(), frame_secret.clone());
    }
    let popup_perm_arc = Arc::clone(&app.state::<PopupPermissionState>().0);
    let initial_site_popup_allowed = app
        .state::<PopupPermissionState>()
        .config_for_profile(&safe_profile_id)
        .is_allowed_for_url(parsed.as_str());
    let init_script = build_child_webview_init_script(
        shield_enabled,
        &cosmetic_css,
        &ext_val,
        spellcheck_val,
        &top_secret,
        incognito,
    );
    let popup_guard_script = build_popup_guard_script(&frame_secret, initial_site_popup_allowed);

    let tab_id_load = tab_id.clone();
    let popup_guard = popup_guard_for(&label);
    let popup_guard_load = Arc::clone(&popup_guard);
    let popup_guard_new = Arc::clone(&popup_guard);
    let shell_load = webview.clone();
    let tab_id_title = tab_id.clone();
    let shell_title = webview.clone();
    let tab_id_new = tab_id.clone();
    let shell_new = webview.clone();
    let label_new = label.clone();
    let popup_perm_new = Arc::clone(&popup_perm_arc);
    let popup_perm_load = Arc::clone(&popup_perm_arc);
    let profile_new = safe_profile_id.clone();
    let profile_load = safe_profile_id.clone();
    let frame_secret_load = frame_secret.clone();

    let bg_color = if incognito {
        Color(9, 10, 13, 255)
    } else {
        Color(19, 20, 23, 255)
    };

    let label_load = label.clone();
    let label_title = label.clone();
    let shield_arc_nav = Arc::clone(&app.state::<ShieldRuntimeState>().0);
    let shield_arc_new = Arc::clone(&app.state::<ShieldRuntimeState>().0);

    let mut builder = WebviewBuilder::new(&label, WebviewUrl::External(parsed))
        .disable_drag_drop_handler()
        .background_color(bg_color)
        .incognito(incognito);
    if let Some(dir) = profile_dir {
        builder = builder.data_directory(dir);
    }
    let builder = builder
        .initialization_script(&init_script)
        .initialization_script_for_all_frames(&popup_guard_script)
        .on_navigation(move |nav_url| {
            let s = nav_url.scheme().to_lowercase();
            if s != "http" && s != "https" && s != "about" && s != "blob" {
                return false;
            }
            if !nav_url.username().is_empty() || nav_url.password().is_some() {
                return false;
            }
            if let Some(port) = nav_url.port() {
                if is_unsafe_network_port(port) {
                    return false;
                }
            }
            if let Some(h) = nav_url.host_str() {
                if is_restricted_network_host(h) {
                    return false;
                }
            }
            let live_shield_on = shield_arc_nav
                .read()
                .map(|g| g.shields_enabled)
                .unwrap_or(shield_enabled);
            let ev = evaluate_url_internal(nav_url.as_str());
            if live_shield_on && ev.blocked {
                return false;
            }
            true
        })
        .on_page_load(move |wv, payload| {
            let state = match payload.event() {
                PageLoadEvent::Started => {
                    popup_guard_load.reset_page();
                    "started"
                }
                PageLoadEvent::Finished => "finished",
            };
            let page_url = payload.url().to_string();
            if page_url.starts_with("http://") || page_url.starts_with("https://") {
                if let Ok(mut url_guard) = webview_url_cache().lock() {
                    url_guard.insert(label_load.clone(), page_url.clone());
                }
                let allowed_for_page = if profile_load == "incognito" {
                    false
                } else {
                    popup_perm_load
                        .read()
                        .ok()
                        .and_then(|g| g.get(&profile_load).cloned())
                        .map(|c| c.is_allowed_for_url(&page_url))
                        .unwrap_or(false)
                };
                let fsec_json = serde_json::to_string(&frame_secret_load).unwrap_or_else(|_| "\"\"".to_string());
                let _ = wv.eval(&format!(
                    "window.__crownSetPopupSiteAllowed && window.__crownSetPopupSiteAllowed({fsec_json}, {});",
                    if allowed_for_page { "true" } else { "false" }
                ));
            }
            emit_shell_webview_event(
                &shell_load,
                serde_json::json!({
                    "type": "page-load",
                    "tabId": tab_id_load,
                    "url": page_url,
                    "state": state
                }),
            );
        })
        .on_document_title_changed(move |wv, title| {
            let live_url = wv
                .url()
                .ok()
                .map(|u| u.to_string())
                .filter(|u| u.starts_with("http://") || u.starts_with("https://"));
            let current_url = if let Some(ref u) = live_url {
                if let Ok(mut url_guard) = webview_url_cache().lock() {
                    url_guard.insert(label_title.clone(), u.clone());
                }
                u.clone()
            } else {
                webview_url_cache()
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&label_title).cloned())
                    .unwrap_or_default()
            };
            emit_shell_webview_event(
                &shell_title,
                serde_json::json!({
                    "type": "title-changed",
                    "tabId": tab_id_title,
                    "title": title,
                    "url": current_url
                }),
            );
        })
        .on_new_window(move |new_url, features| {
            let s = new_url.scheme().to_lowercase();
            let is_blank = new_url.as_str() == "about:blank";
            if s != "http" && s != "https" && !is_blank {
                return NewWindowResponse::Deny;
            }
            if !new_url.username().is_empty() || new_url.password().is_some() {
                return NewWindowResponse::Deny;
            }
            if let Some(port) = new_url.port() {
                if is_unsafe_network_port(port) {
                    return NewWindowResponse::Deny;
                }
            }
            if let Some(h) = new_url.host_str() {
                if is_restricted_network_host(h) {
                    return NewWindowResponse::Deny;
                }
            }

            let source_url = webview_url_cache()
                .lock()
                .ok()
                .and_then(|g| g.get(&label_new).cloned())
                .unwrap_or_default();
            let source_origin = crypto_vault::normalize_vault_origin(&source_url).unwrap_or_default();

            let report = |reason: &str| {
                emit_shell_webview_event(
                    &shell_new,
                    serde_json::json!({
                        "type": "popup-blocked",
                        "tabId": tab_id_new,
                        "url": new_url.to_string(),
                        "sourceOrigin": source_origin,
                        "reason": reason
                    }),
                );
            };

            // Known ad / tracker destinations are ALWAYS blocked (even on popup-allowed sites).
            let live_shield_on = shield_arc_new
                .read()
                .map(|g| g.shields_enabled)
                .unwrap_or(shield_enabled);
            if live_shield_on && !is_blank && evaluate_url_internal(new_url.as_str()).blocked {
                report("shield");
                return NewWindowResponse::Deny;
            }

            let profile_cfg = if profile_new == "incognito" {
                Arc::new(PopupPermissionConfig::default())
            } else {
                popup_perm_new
                    .read()
                    .ok()
                    .and_then(|g| g.get(&profile_new).cloned())
                    .unwrap_or_else(|| Arc::new(PopupPermissionConfig::default()))
            };

            let site_blocked = profile_cfg.is_explicitly_blocked(&source_url);
            let site_allowed = profile_cfg.is_allowed_for_url(&source_url);

            // OAuth / SSO identity provider popups require native window.opener continuity
            // (still respect explicit site blocklist and require either site allowlist or valid gesture/rate check).
            if is_oauth_popup_url(&new_url) && !site_blocked {
                if site_allowed {
                    return NewWindowResponse::Allow;
                }
                // Allow OAuth with 10s gesture window (accounts for async CSRF/PKCE fetch before popup)
                let now = now_ms();
                let recent_gesture = popup_guard_new
                    .last_gesture_ms
                    .load(Ordering::Relaxed);
                let has_permit = popup_guard_new.permit_until_ms.load(Ordering::Relaxed) > now;
                if has_permit || (recent_gesture != 0 && now.saturating_sub(recent_gesture) <= 10_000) {
                    return NewWindowResponse::Allow;
                }
            }

            if !site_allowed {
                match popup_guard_new.check(now_ms()) {
                    PopupVerdict::Allow => {}
                    PopupVerdict::NoGesture => {
                        report("gesture");
                        return NewWindowResponse::Deny;
                    }
                    PopupVerdict::RateLimited => {
                        report("rate");
                        return NewWindowResponse::Deny;
                    }
                }
            }

            if is_blank || features.size().is_some() {
                return NewWindowResponse::Allow;
            }
            emit_shell_webview_event(
                &shell_new,
                serde_json::json!({
                    "type": "new-tab",
                    "sourceTabId": tab_id_new,
                    "url": new_url.to_string()
                }),
            );
            NewWindowResponse::Deny
        });

    let parent_win = webview.window();
    let child = parent_win
        .add_child(
            builder,
            LogicalPosition::new(x, y),
            LogicalSize::new(safe_w, safe_h),
        )
        .map_err(|e| e.to_string())?;

    if let Ok(mut guard) = webview_sync_cache().lock() {
        guard.insert(
            label.clone(),
            (
                next_bounds.0,
                next_bounds.1,
                next_bounds.2,
                next_bounds.3,
                next_bounds.4,
                Vec::new(),
            ),
        );
    }

    if let Some(z) = zoom {
        let _ = child.set_zoom(z.clamp(0.25, 5.0));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let raw_cfg = app
            .state::<ShieldRuntimeState>()
            .0
            .read()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| Arc::new(ShieldRuntimeConfig::default()));
        let cache_dir = app.path().app_data_dir().ok();
        if incognito {
            let incog_cfg = ShieldRuntimeConfig {
                per_site_shields: HashMap::new(),
                ..(*raw_cfg).clone()
            };
            content_blocker::apply_to_webview(&child, &incog_cfg, cache_dir.as_deref());
        } else {
            content_blocker::apply_to_webview(&child, &raw_cfg, cache_dir.as_deref());
        }
    }

    #[cfg(target_os = "windows")]
    {
        let shield_arc = Arc::clone(&app.state::<ShieldRuntimeState>().0);
        let shell_block = webview.clone();
        let tab_id_block = tab_id.clone();
        let shell_msg = webview.clone();
        let tab_id_msg = tab_id.clone();
        let label_msg = label.clone();
        let popup_guard_msg = Arc::clone(&popup_guard);
        let top_secret_msg = top_secret.clone();
        let frame_secret_msg = frame_secret.clone();
        let app_msg = app.clone();
        let profile_msg = safe_profile_id.clone();
        let win_label_msg = parent_win.label().to_string();
        let incognito_msg = incognito;
        let _ = child.with_webview(move |platform_wv| {
            unsafe {
                use webview2_com::Microsoft::Web::WebView2::Win32::{
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
                    ICoreWebView2Environment,
                };
                use webview2_com::{
                    take_pwstr, WebMessageReceivedEventHandler, WebResourceRequestedEventHandler,
                };
                use windows::core::{w, HSTRING, PWSTR};

                let controller = platform_wv.controller();
                let Ok(core_wv) = controller.CoreWebView2() else {
                    return;
                };
                let env: ICoreWebView2Environment = platform_wv.environment();
                for ctx in [
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
                ] {
                    let _ = core_wv.AddWebResourceRequestedFilter(w!("*"), ctx);
                }
                let mut token = 0i64;
                let handler = WebResourceRequestedEventHandler::create(Box::new(move |sender, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let Ok(req) = args.Request() else {
                        return Ok(());
                    };
                    let mut uri_pwstr = PWSTR::null();
                    if req.Uri(&mut uri_pwstr).is_err() {
                        return Ok(());
                    }
                    let req_url = take_pwstr(uri_pwstr);
                    // Fast-path skip high-volume media/thumbnail CDN & static asset chunks to keep playback snappy
                    if req_url.contains(".googlevideo.com/")
                        || req_url.contains(".ytimg.com/")
                        || req_url.contains(".ggpht.com/")
                        || req_url.contains("www.youtube.com/s/desktop/")
                        || req_url.contains("www.youtube.com/s/player/")
                        || req_url.contains("fonts.gstatic.com/")
                        || req_url.contains("www.gstatic.com/")
                    {
                        return Ok(());
                    }
                    let mut top_host = String::new();
                    if let Some(wv_sender) = sender.as_ref() {
                        let mut source_pwstr = PWSTR::null();
                        if wv_sender.Source(&mut source_pwstr).is_ok() {
                            let src = take_pwstr(source_pwstr);
                            if let Ok(u) = Url::parse(&src) {
                                top_host = u.host_str().unwrap_or("").to_lowercase();
                            }
                        }
                    }

                    let cfg = shield_arc
                        .read()
                        .map(|g| Arc::clone(&*g))
                        .unwrap_or_else(|_| Arc::new(ShieldRuntimeConfig::default()));
                    if cfg.send_gpc {
                        if let Ok(headers) = req.Headers() {
                            let _ = headers.SetHeader(w!("DNT"), w!("1"));
                            let _ = headers.SetHeader(w!("Sec-GPC"), w!("1"));
                        }
                    }

                    if let Some((kind, host_matched)) =
                        evaluate_resource_request(&cfg, &top_host, &req_url)
                    {
                        let mut ctx = Default::default();
                        let is_script_ctx = args.ResourceContext(&mut ctx).is_ok()
                            && ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT;
                        let (mock_bytes, mock_headers) =
                            shield_mock_response_for_url(&req_url, is_script_ctx);
                        let mock_stream = if mock_bytes.is_empty() {
                            None
                        } else {
                            Some(win_stream::StaticBytesStream::new(mock_bytes))
                        };
                        let headers_hstr = HSTRING::from(mock_headers);
                        if let Ok(resp) = env.CreateWebResourceResponse(
                            mock_stream.as_ref(),
                            200,
                            w!("OK"),
                            &headers_hstr,
                        ) {
                            let _ = args.SetResponse(&resp);
                            emit_shell_webview_event(
                                &shell_block,
                                serde_json::json!({
                                    "type": "shield-block",
                                    "tabId": tab_id_block,
                                    "kind": kind,
                                    "host": host_matched,
                                    "url": req_url
                                }),
                            );
                        }
                    }
                    Ok(())
                }));
                let _ = core_wv.add_WebResourceRequested(&handler, &mut token);

                let mut msg_token = 0i64;
                let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let mut src_pwstr = PWSTR::null();
                    let msg_source = if args.Source(&mut src_pwstr).is_ok() {
                        take_pwstr(src_pwstr)
                    } else {
                        String::new()
                    };
                    let mut msg_pwstr = PWSTR::null();
                    if args.TryGetWebMessageAsString(&mut msg_pwstr).is_ok() {
                        let raw_msg = zeroize::Zeroizing::new(take_pwstr(msg_pwstr));
                        // 1. Frame-level messages (allowed from any frame with frame_secret: gesture & popup-blocked only)
                        if let Some(fmsg) = verify_bridge_message(&frame_secret_msg, &raw_msg) {
                            if fmsg == "crown:gesture" {
                                popup_guard_msg.mark_gesture(now_ms());
                            } else if fmsg == "crown:gesture-clear" {
                                popup_guard_msg.clear_gesture();
                            } else if let Some(blocked_url) = fmsg.strip_prefix("crown:popup-blocked:") {
                                let src_origin = webview_url_cache()
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.get(&label_msg).cloned())
                                    .and_then(|u| crypto_vault::normalize_vault_origin(&u).ok())
                                    .unwrap_or_default();
                                emit_shell_webview_event(
                                    &shell_msg,
                                    serde_json::json!({
                                        "type": "popup-blocked",
                                        "tabId": tab_id_msg,
                                        "url": blocked_url,
                                        "sourceOrigin": src_origin,
                                        "reason": "script"
                                    }),
                                );
                            }
                            return Ok(());
                        }
                        // 2. Top-level-only privileged messages (requires top_secret, never injected into subframes)
                        let Some(msg) = verify_bridge_message(&top_secret_msg, &raw_msg) else {
                            return Ok(());
                        };
                        let live_top_url = app_msg
                            .get_webview(&label_msg)
                            .and_then(|wv| wv.url().ok().map(|u| u.to_string()))
                            .or_else(|| {
                                webview_url_cache()
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.get(&label_msg).cloned())
                            })
                            .unwrap_or_default();
                        let top_origin_matches_source = || -> bool {
                            match (
                                crypto_vault::normalize_vault_origin(&live_top_url),
                                crypto_vault::normalize_vault_origin(&msg_source),
                            ) {
                                (Ok(a), Ok(b)) => a == b,
                                _ => false,
                            }
                        };
                        if msg == "crown:child-pointerdown" {
                            emit_shell_webview_event(
                                &shell_msg,
                                serde_json::json!({
                                    "type": "child-pointerdown",
                                    "tabId": tab_id_msg
                                }),
                            );
                        } else if msg == "crown:login-form-present" && !incognito_msg {
                            if top_origin_matches_source() {
                                emit_shell_webview_event(
                                    &shell_msg,
                                    serde_json::json!({
                                        "type": "login-form-present",
                                        "tabId": tab_id_msg
                                    }),
                                );
                            }
                        } else if let Some(cap_json) = msg.strip_prefix("crown:cred-capture:") {
                            if !incognito_msg && top_origin_matches_source() {
                                #[derive(serde::Deserialize)]
                                struct CapPayload {
                                    username: String,
                                    password: String,
                                }
                                if let Ok(mut payload) = serde_json::from_str::<CapPayload>(cap_json) {
                                    if let Ok(https_origin) = crypto_vault::normalize_https_origin(&live_top_url) {
                                        let vault_state = app_msg.state::<crypto_vault::SystemVault>();
                                        let already_saved = vault_state.has_exact_credential(
                                            Some(&profile_msg),
                                            &https_origin,
                                            &payload.username,
                                            &payload.password,
                                        );
                                        if !already_saved && !payload.password.is_empty() && payload.password.len() <= 512 {
                                            let is_update = vault_state
                                                .find_existing_account_id(
                                                    Some(&profile_msg),
                                                    &https_origin,
                                                    &payload.username,
                                                )
                                                .is_some();
                                            let pending_store = app_msg.state::<crypto_vault::PendingCredentialStore>();
                                            let username_for_ui = payload.username.trim().chars().take(128).collect::<String>();
                                            if let Ok(pending_id) = pending_store.store(
                                                https_origin.clone(),
                                                username_for_ui.clone(),
                                                payload.password.clone(),
                                                win_label_msg.clone(),
                                                profile_msg.clone(),
                                            ) {
                                                emit_shell_webview_event(
                                                    &shell_msg,
                                                    serde_json::json!({
                                                        "type": "password-save-prompt",
                                                        "tabId": tab_id_msg,
                                                        "pendingId": pending_id,
                                                        "origin": https_origin,
                                                        "username": username_for_ui,
                                                        "isUpdate": is_update
                                                    }),
                                                );
                                            }
                                        }
                                    }
                                    zeroize::Zeroize::zeroize(&mut payload.password);
                                    zeroize::Zeroize::zeroize(&mut payload.username);
                                }
                            }
                        } else if let Some(dir) = msg.strip_prefix("crown:zoom:") {
                            if matches!(dir, "in" | "out" | "reset") {
                                emit_shell_webview_event(
                                    &shell_msg,
                                    serde_json::json!({
                                        "type": "zoom",
                                        "tabId": tab_id_msg,
                                        "dir": dir
                                    }),
                                );
                            }
                        } else if let Some(raw_url) = msg.strip_prefix("crown:url:") {
                            if top_origin_matches_source() {
                                if let Ok(parsed_u) = Url::parse(raw_url.trim()) {
                                    let sch = parsed_u.scheme();
                                    let allowed_host = parsed_u
                                        .host_str()
                                        .map(|h| !is_restricted_network_host(h))
                                        .unwrap_or(false);
                                    let allowed_port = parsed_u
                                        .port()
                                        .map(|p| !is_unsafe_network_port(p))
                                        .unwrap_or(true);
                                    let same_origin_as_wv = match (
                                        crypto_vault::normalize_vault_origin(parsed_u.as_str()),
                                        crypto_vault::normalize_vault_origin(&live_top_url),
                                    ) {
                                        (Ok(a), Ok(b)) => a == b,
                                        _ => false,
                                    };
                                    if (sch == "http" || sch == "https")
                                        && parsed_u.username().is_empty()
                                        && parsed_u.password().is_none()
                                        && allowed_host
                                        && allowed_port
                                        && same_origin_as_wv
                                    {
                                        let next_url = parsed_u.to_string();
                                        if let Ok(mut url_guard) = webview_url_cache().lock() {
                                            url_guard.insert(label_msg.clone(), next_url.clone());
                                        }
                                        emit_shell_webview_event(
                                            &shell_msg,
                                            serde_json::json!({
                                                "type": "url-changed",
                                                "tabId": tab_id_msg,
                                                "url": next_url
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Ok(())
                }));
                let _ = core_wv.add_WebMessageReceived(&msg_handler, &mut msg_token);
            }
        });
    }

    if !visible {
        let _ = child.hide();
    }
    Ok(())
}

#[cfg(desktop)]
#[derive(serde::Deserialize)]
struct OverlayCutout {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[cfg(desktop)]
type WebviewSyncTuple = (i32, i32, i32, i32, bool, Vec<(i32, i32, i32, i32)>);

#[cfg(desktop)]
fn webview_sync_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, WebviewSyncTuple>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, WebviewSyncTuple>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(desktop)]
fn webview_url_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static URL_CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        std::sync::OnceLock::new();
    URL_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(desktop)]
fn webview_lifecycle_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(desktop)]
#[tauri::command]
async fn sync_tab_webview(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_id: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    visible: bool,
    cutouts: Option<Vec<OverlayCutout>>,
    profile_id: Option<String>,
) -> Result<Option<String>, String> {
    require_shell_webview(&webview)?;
    let win = webview.window();
    let safe_prof = if win.label().starts_with("incognito-") {
        "incognito".to_string()
    } else {
        sanitize_profile_id(profile_id.as_deref())?
    };
    let _lifecycle_guard = webview_lifecycle_lock().lock().await;
    let label = sanitize_profile_webview_label(win.label(), &safe_prof, &tab_id);
    if let Some(wv) = app.get_webview(&label) {
        let cutout_list = cutouts.unwrap_or_default();
        let cutout_tuples: Vec<(i32, i32, i32, i32)> = cutout_list
            .iter()
            .filter(|c| c.width > 0 && c.height > 0)
            .map(|c| (c.x, c.y, c.width, c.height))
            .collect();
        let next_bounds = (
            x.round() as i32,
            y.round() as i32,
            width.max(1.0).round() as i32,
            height.max(1.0).round() as i32,
            visible,
        );

        let mut bounds_changed = true;
        let mut cutouts_changed = !cutout_tuples.is_empty();
        if let Ok(mut guard) = webview_sync_cache().lock() {
            if let Some(prev) = guard.get(&label) {
                bounds_changed = (prev.0, prev.1, prev.2, prev.3, prev.4) != next_bounds;
                cutouts_changed = prev.5 != cutout_tuples;
            }
            guard.insert(
                label.clone(),
                (
                    next_bounds.0,
                    next_bounds.1,
                    next_bounds.2,
                    next_bounds.3,
                    next_bounds.4,
                    cutout_tuples,
                ),
            );
        }
        #[cfg(not(target_os = "windows"))]
        let _ = cutouts_changed;

        if visible && width >= 1.0 && height >= 1.0 {
            if bounds_changed {
                let _ = wv.set_bounds(Rect {
                    position: LogicalPosition::new(x, y).into(),
                    size: LogicalSize::new(width.max(1.0), height.max(1.0)).into(),
                });
                let _ = wv.show();
            }
            #[cfg(target_os = "windows")]
            if cutouts_changed || (bounds_changed && !cutout_list.is_empty()) {
                let _ = wv.with_webview(move |platform_wv| {
                    unsafe {
                        use windows::Win32::Foundation::{HWND, RECT};
                        use windows::Win32::Graphics::Gdi::{
                            CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, HRGN, RGN_DIFF,
                        };
                        use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

                        let mut hwnd = HWND::default();
                        if platform_wv.controller().ParentWindow(&mut hwnd).is_err()
                            || hwnd.is_invalid()
                        {
                            return;
                        }
                        if cutout_list.is_empty() {
                            let _ = SetWindowRgn(hwnd, None, true);
                            return;
                        }
                        let mut rc = RECT::default();
                        if GetClientRect(hwnd, &mut rc).is_err() {
                            return;
                        }
                        let base_rgn: HRGN = CreateRectRgn(0, 0, rc.right, rc.bottom);
                        if base_rgn.is_invalid() {
                            return;
                        }
                        for c in cutout_list {
                            if c.width <= 0 || c.height <= 0 {
                                continue;
                            }
                            let cut_rgn = CreateRectRgn(
                                c.x,
                                c.y,
                                c.x.saturating_add(c.width),
                                c.y.saturating_add(c.height),
                            );
                            if !cut_rgn.is_invalid() {
                                let _ = CombineRgn(Some(base_rgn), Some(base_rgn), Some(cut_rgn), RGN_DIFF);
                                let _ = DeleteObject(cut_rgn.into());
                            }
                        }
                        // SetWindowRgn takes ownership of base_rgn on success
                        if SetWindowRgn(hwnd, Some(base_rgn), true) == 0 {
                            let _ = DeleteObject(base_rgn.into());
                        }
                    }
                });
            }
        } else if bounds_changed {
            let _ = wv.hide();
        }
        let live_url = wv
            .url()
            .ok()
            .map(|u| u.to_string())
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"));
        if let Some(ref u) = live_url {
            if let Ok(mut url_guard) = webview_url_cache().lock() {
                url_guard.insert(label.clone(), u.clone());
            }
            return Ok(Some(u.clone()));
        }
        let cached_url = webview_url_cache()
            .lock()
            .ok()
            .and_then(|g| g.get(&label).cloned());
        return Ok(cached_url);
    }
    Ok(None)
}

#[cfg(desktop)]
#[tauri::command]
fn tab_webview_action(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_id: String,
    action: String,
    profile_id: Option<String>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let win = webview.window();
    let safe_prof = if win.label().starts_with("incognito-") {
        "incognito".to_string()
    } else {
        sanitize_profile_id(profile_id.as_deref())?
    };
    let label = sanitize_profile_webview_label(win.label(), &safe_prof, &tab_id);
    if let Some(wv) = app.get_webview(&label) {
        match action.as_str() {
            "back" => {
                let _ = wv.eval("window.history.back();");
            }
            "forward" => {
                let _ = wv.eval("window.history.forward();");
            }
            "reload" => {
                let _ = wv.eval("window.location.reload();");
            }
            "mute" => {
                let _ = wv.eval("window.__crownSetMuted && window.__crownSetMuted(true);");
            }
            "unmute" => {
                let _ = wv.eval("window.__crownSetMuted && window.__crownSetMuted(false);");
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
async fn close_tab_webview(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_id: String,
    profile_id: Option<String>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let win = webview.window();
    let safe_prof = if win.label().starts_with("incognito-") {
        "incognito".to_string()
    } else {
        sanitize_profile_id(profile_id.as_deref())?
    };
    let _lifecycle_guard = webview_lifecycle_lock().lock().await;
    let label = sanitize_profile_webview_label(win.label(), &safe_prof, &tab_id);
    if let Ok(mut guard) = webview_sync_cache().lock() {
        guard.remove(&label);
    }
    if let Ok(mut url_guard) = webview_url_cache().lock() {
        url_guard.remove(&label);
    }
    if let Ok(mut guards) = popup_guards().lock() {
        guards.remove(&label);
    }
    if let Ok(mut secs) = webview_frame_secrets().lock() {
        secs.remove(&label);
    }
    content_blocker::cleanup_webview_state(&label);
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.hide();
        let _ = wv.close();
    }
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
async fn close_profile_webviews(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    profile_id: Option<String>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let win = webview.window();
    let safe_prof = if win.label().starts_with("incognito-") {
        "incognito".to_string()
    } else {
        sanitize_profile_id(profile_id.as_deref())?
    };
    let prefix = format!(
        "{}-p-{}-tab-",
        sanitize_label_part(win.label()),
        sanitize_label_part(&safe_prof)
    );
    let _lifecycle_guard = webview_lifecycle_lock().lock().await;
    let matching: Vec<(String, tauri::Webview)> = app
        .webviews()
        .into_iter()
        .filter(|(k, _)| k.starts_with(&prefix))
        .collect();
    if let Ok(mut guard) = webview_sync_cache().lock() {
        guard.retain(|k, _| !k.starts_with(&prefix));
    }
    if let Ok(mut url_guard) = webview_url_cache().lock() {
        url_guard.retain(|k, _| !k.starts_with(&prefix));
    }
    if let Ok(mut guards) = popup_guards().lock() {
        guards.retain(|k, _| !k.starts_with(&prefix));
    }
    if let Ok(mut secs) = webview_frame_secrets().lock() {
        secs.retain(|k, _| !k.starts_with(&prefix));
    }
    content_blocker::cleanup_window_webviews(&prefix);
    for (_, wv) in matching {
        let _ = wv.hide();
        let _ = wv.close();
    }
    Ok(())
}

#[cfg(desktop)]
async fn clear_webview_profile_data_native(
    target_wv: &tauri::Webview,
    time_range: &str,
    history: bool,
    cookies: bool,
    cache: bool,
    downloads: bool,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use webview2_com::ClearBrowsingDataCompletedHandler;
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2Profile2, ICoreWebView2_13, COREWEBVIEW2_BROWSING_DATA_KINDS,
            COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_DOM_STORAGE,
            COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_SITE,
            COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY,
            COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE,
            COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES,
            COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
            COREWEBVIEW2_BROWSING_DATA_KINDS_DOWNLOAD_HISTORY,
            COREWEBVIEW2_BROWSING_DATA_KINDS_FILE_SYSTEMS,
            COREWEBVIEW2_BROWSING_DATA_KINDS_GENERAL_AUTOFILL,
            COREWEBVIEW2_BROWSING_DATA_KINDS_INDEXED_DB,
            COREWEBVIEW2_BROWSING_DATA_KINDS_LOCAL_STORAGE,
            COREWEBVIEW2_BROWSING_DATA_KINDS_SERVICE_WORKERS,
        };
        use windows::core::Interface;

        let mut raw_kinds = 0i32;
        if history {
            raw_kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_GENERAL_AUTOFILL.0;
        }
        if cookies {
            raw_kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_DOM_STORAGE.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_LOCAL_STORAGE.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_INDEXED_DB.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_SERVICE_WORKERS.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_FILE_SYSTEMS.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_SITE.0;
        }
        if cache {
            raw_kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE.0;
        }
        if downloads {
            raw_kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_DOWNLOAD_HISTORY.0;
        }
        if raw_kinds == 0 {
            return Ok(());
        }

        let kinds = COREWEBVIEW2_BROWSING_DATA_KINDS(raw_kinds);
        let range_secs: Option<f64> = match time_range {
            "hour" => Some(3600.0),
            "day" => Some(86_400.0),
            "week" => Some(604_800.0),
            "month" => Some(2_592_000.0),
            _ => None,
        };

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        let tx_cell = Arc::new(std::sync::Mutex::new(Some(tx)));
        let tx_dispatch = Arc::clone(&tx_cell);

        let dispatch_res = target_wv.with_webview(move |platform_wv| {
            let finish = |res: Result<(), String>| {
                if let Ok(mut g) = tx_dispatch.lock() {
                    if let Some(sender) = g.take() {
                        let _ = sender.send(res);
                    }
                }
            };
            unsafe {
                let Ok(core_wv) = platform_wv.controller().CoreWebView2() else {
                    finish(Err("CoreWebView2 unavailable".to_string()));
                    return;
                };
                let Ok(wv13) = core_wv.cast::<ICoreWebView2_13>() else {
                    finish(Err("ICoreWebView2_13 unavailable".to_string()));
                    return;
                };
                let Ok(profile) = wv13.Profile() else {
                    finish(Err("CoreWebView2Profile unavailable".to_string()));
                    return;
                };
                let Ok(profile2) = profile.cast::<ICoreWebView2Profile2>() else {
                    // Older runtime fallback: Tauri clear_all_browsing_data / CookieManager
                    finish(Err("ICoreWebView2Profile2 unavailable".to_string()));
                    return;
                };

                let tx_done = Arc::clone(&tx_dispatch);
                let handler = ClearBrowsingDataCompletedHandler::create(Box::new(move |hr| {
                    if let Ok(mut g) = tx_done.lock() {
                        if let Some(sender) = g.take() {
                            let res = if hr.is_ok() {
                                Ok(())
                            } else {
                                Err(format!("ClearBrowsingData HRESULT {:?}", hr))
                            };
                            let _ = sender.send(res);
                        }
                    }
                    Ok(())
                }));

                let call_res = if let Some(lookback) = range_secs {
                    let end_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs_f64();
                    let start_secs = (end_secs - lookback).max(0.0);
                    profile2.ClearBrowsingDataInTimeRange(kinds, start_secs, end_secs, &handler)
                } else {
                    profile2.ClearBrowsingData(kinds, &handler)
                };

                if let Err(e) = call_res {
                    finish(Err(e.to_string()));
                }
            }
        });

        if let Err(e) = dispatch_res {
            return Err(e.to_string());
        }

        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(inner)) => inner,
            Ok(Err(_)) => Err("Browsing data clear channel dropped".to_string()),
            Err(_) => Err("Timed out waiting for WebView2 ClearBrowsingData".to_string()),
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (time_range, history, downloads);
        if cookies || cache {
            target_wv.clear_all_browsing_data().map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[cfg(desktop)]
async fn with_profile_webview<F, Fut>(
    parent_webview: &tauri::Webview,
    app: &tauri::AppHandle,
    safe_profile_id: &str,
    op: F,
) -> Result<(), String>
where
    F: FnOnce(tauri::Webview) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let marker = webview_profile_marker(safe_profile_id);
    if let Some((_, existing)) = app.webviews().into_iter().find(|(k, _)| k.contains(&marker)) {
        return op(existing).await;
    }

    let profile_dir = profile_data_directory(app, safe_profile_id)?;
    if !profile_dir.exists() {
        return Ok(());
    }

    let tmp_id = INCOGNITO_WINDOW_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_label = format!("__crown_tmp_{}_{}", sanitize_label_part(safe_profile_id), tmp_id);
    let blank_url: Url = "about:blank".parse().map_err(|e: url::ParseError| e.to_string())?;
    let builder = WebviewBuilder::new(&tmp_label, WebviewUrl::External(blank_url))
        .incognito(false)
        .data_directory(profile_dir);

    let tmp_wv = {
        let _lifecycle_guard = webview_lifecycle_lock().lock().await;
        let wv = parent_webview
            .window()
            .add_child(
                builder,
                LogicalPosition::new(-32.0, -32.0),
                LogicalSize::new(1.0, 1.0),
            )
            .map_err(|e| e.to_string())?;
        let _ = wv.hide();
        wv
    };

    let res = op(tmp_wv.clone()).await;

    {
        let _lifecycle_guard = webview_lifecycle_lock().lock().await;
        let _ = tmp_wv.hide();
        let _ = tmp_wv.close();
    }

    res
}

#[cfg(desktop)]
#[tauri::command]
async fn clear_profile_browsing_data(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    profile_id: Option<String>,
    time_range: Option<String>,
    history: bool,
    cookies: bool,
    cache: bool,
    downloads: bool,
    cookie_jar: tauri::State<'_, cookie_jar::SystemCookieJar>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    if webview.window().label().starts_with("incognito-") {
        return Err("Not allowed from Incognito window".to_string());
    }
    let safe_profile_id = sanitize_profile_id(profile_id.as_deref())?;
    if cookies {
        cookie_jar.clear_ephemeral();
    }
    let range = time_range.unwrap_or_else(|| "all".to_string());
    with_profile_webview(&webview, &app, &safe_profile_id, move |wv| async move {
        clear_webview_profile_data_native(&wv, &range, history, cookies, cache, downloads).await
    })
    .await
}

#[cfg(desktop)]
#[tauri::command]
async fn clear_site_cookies(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    domain: String,
    profile_id: Option<String>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    if webview.window().label().starts_with("incognito-") {
        return Err("Not allowed from Incognito window".to_string());
    }
    let safe_profile_id = sanitize_profile_id(profile_id.as_deref())?;
    let clean_domain = domain.trim().trim_start_matches('.').to_lowercase();
    if clean_domain.is_empty()
        || clean_domain.len() > 255
        || clean_domain
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '\\')
    {
        return Err("Invalid cookie domain".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        let dom_owned = clean_domain.clone();
        with_profile_webview(&webview, &app, &safe_profile_id, move |wv| async move {
            use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
            use webview2_com::{take_pwstr, GetCookiesCompletedHandler};
            use windows::core::{Interface, HSTRING, PWSTR};

            let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
            let tx_cell = Arc::new(std::sync::Mutex::new(Some(tx)));
            let tx_dispatch = Arc::clone(&tx_cell);

            let dispatch_res = wv.with_webview(move |platform_wv| {
                let finish = |res: Result<(), String>| {
                    if let Ok(mut g) = tx_dispatch.lock() {
                        if let Some(sender) = g.take() {
                            let _ = sender.send(res);
                        }
                    }
                };
                unsafe {
                    let Ok(core_wv) = platform_wv.controller().CoreWebView2() else {
                        finish(Err("CoreWebView2 unavailable".to_string()));
                        return;
                    };
                    let Ok(wv2) = core_wv.cast::<ICoreWebView2_2>() else {
                        finish(Err("ICoreWebView2_2 unavailable".to_string()));
                        return;
                    };
                    let Ok(cm) = wv2.CookieManager() else {
                        finish(Err("CookieManager unavailable".to_string()));
                        return;
                    };
                    let cm_cb = cm.clone();
                    let dom_match = dom_owned.clone();
                    let tx_done = Arc::clone(&tx_dispatch);
                    let handler = GetCookiesCompletedHandler::create(Box::new(move |hr, list_opt| {
                        let send_done = |res: Result<(), String>| {
                            if let Ok(mut g) = tx_done.lock() {
                                if let Some(sender) = g.take() {
                                    let _ = sender.send(res);
                                }
                            }
                        };
                        if hr.is_err() {
                            send_done(Err(format!("GetCookies HRESULT {:?}", hr)));
                            return Ok(());
                        }
                        if let Some(list) = list_opt {
                            let mut count = 0u32;
                            if list.Count(&mut count).is_ok() {
                                let suffix = format!(".{}", dom_match);
                                for idx in 0..count {
                                    if let Ok(cookie) = list.GetValueAtIndex(idx) {
                                        let mut dom_pwstr = PWSTR::null();
                                        if cookie.Domain(&mut dom_pwstr).is_ok() {
                                            let cdom = take_pwstr(dom_pwstr)
                                                .trim()
                                                .trim_start_matches('.')
                                                .to_lowercase();
                                            if cdom == dom_match || cdom.ends_with(&suffix) {
                                                let _ = cm_cb.DeleteCookie(&cookie);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        send_done(Ok(()));
                        Ok(())
                    }));
                    let empty = HSTRING::new();
                    if let Err(e) = cm.GetCookies(&empty, &handler) {
                        finish(Err(e.to_string()));
                    }
                }
            });

            if let Err(e) = dispatch_res {
                return Err(e.to_string());
            }

            match tokio::time::timeout(Duration::from_secs(10), rx).await {
                Ok(Ok(inner)) => inner,
                Ok(Err(_)) => Err("Cookie clear channel dropped".to_string()),
                Err(_) => Err("Timed out clearing site cookies".to_string()),
            }
        })
        .await
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (webview, app, safe_profile_id, clean_domain);
        Ok(())
    }
}

#[cfg(desktop)]
#[tauri::command]
async fn delete_web_profile_data(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    profile_id: String,
    vault: tauri::State<'_, crypto_vault::SystemVault>,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    if webview.window().label().starts_with("incognito-") {
        return Err("Not allowed from Incognito window".to_string());
    }
    let safe_id = sanitize_profile_id(Some(&profile_id))?;
    if safe_id == "default" {
        return Err("Cannot delete the default profile".to_string());
    }
    if let Ok(existing) = vault.list_entries_for_profile(Some(&safe_id)) {
        if !existing.is_empty() {
            verify_os_user_for_webview(
                &webview,
                format!("Authenticate to delete profile '{}' and its saved passwords", safe_id),
            )
            .await?;
        }
    }
    let marker = webview_profile_marker(&safe_id);
    content_blocker::clear_cached_filters(app.path().app_data_dir().ok().as_deref());
    {
        let _lifecycle_guard = webview_lifecycle_lock().lock().await;
        let matching: Vec<(String, tauri::Webview)> = app
            .webviews()
            .into_iter()
            .filter(|(k, _)| k.contains(&marker))
            .collect();
        if let Ok(mut guard) = webview_sync_cache().lock() {
            guard.retain(|k, _| !k.contains(&marker));
        }
        if let Ok(mut url_guard) = webview_url_cache().lock() {
            url_guard.retain(|k, _| !k.contains(&marker));
        }
        if let Ok(mut guards) = popup_guards().lock() {
            guards.retain(|k, _| !k.contains(&marker));
        }
        if let Ok(mut secs) = webview_frame_secrets().lock() {
            secs.retain(|k, _| !k.contains(&marker));
        }
        content_blocker::cleanup_matching_webviews(&marker);
        for (_, wv) in matching {
            let _ = wv.hide();
            let _ = wv.close();
        }
    }
    vault.delete_profile_vault(&safe_id)?;
    let dir = profile_data_directory(&app, &safe_id)?;
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(())
}

#[cfg(desktop)]
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub available: bool,
    pub current_version: String,
    pub latest_version: String,
    pub body: Option<String>,
    pub date: Option<String>,
}

#[cfg(desktop)]
#[derive(Default)]
struct PendingUpdateState(
    std::sync::Mutex<Option<(tauri_plugin_updater::Update, Vec<u8>)>>,
);

pub fn compute_update_percent(downloaded: u64, total: Option<u64>) -> u8 {
    match total {
        Some(t) if t > 0 => ((downloaded.saturating_mul(100)) / t).min(100) as u8,
        _ => 0,
    }
}

#[cfg(desktop)]
#[tauri::command]
async fn check_for_updates(
    webview: tauri::Webview,
    app: tauri::AppHandle,
) -> Result<UpdateCheckResult, String> {
    require_shell_webview(&webview)?;
    use tauri_plugin_updater::UpdaterExt;

    let current_version = app.package_info().version.to_string();
    let updater = app.updater().map_err(|e| e.to_string())?;
    match updater.check().await {
        Ok(Some(update)) => Ok(UpdateCheckResult {
            available: true,
            current_version,
            latest_version: update.version.clone(),
            body: update.body.clone(),
            date: update.date.map(|d| d.to_string()),
        }),
        Ok(None) => Ok(UpdateCheckResult {
            available: false,
            current_version: current_version.clone(),
            latest_version: current_version,
            body: None,
            date: None,
        }),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(desktop)]
#[tauri::command]
async fn install_update(
    webview: tauri::Webview,
    app: tauri::AppHandle,
) -> Result<(), String> {
    require_shell_webview(&webview)?;
    use tauri_plugin_updater::UpdaterExt;

    let updater = app.updater().map_err(|e| e.to_string())?;
    let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Err("Crown is already up to date.".to_string());
    };

    emit_shell_webview_event(
        &webview,
        serde_json::json!({
            "type": "update-progress",
            "stage": "downloading",
            "downloadedBytes": 0u64,
            "totalBytes": serde_json::Value::Null,
            "percent": 0u8
        }),
    );

    let mut downloaded: u64 = 0;
    let mut last_percent: i16 = -1;
    let shell_chunk = webview.clone();
    let shell_done = webview.clone();

    let bytes = update
        .download(
            move |chunk_len, total_len| {
                downloaded = downloaded.saturating_add(chunk_len as u64);
                let pct = compute_update_percent(downloaded, total_len) as i16;
                if pct != last_percent || total_len.is_none() {
                    last_percent = pct;
                    emit_shell_webview_event(
                        &shell_chunk,
                        serde_json::json!({
                            "type": "update-progress",
                            "stage": "downloading",
                            "downloadedBytes": downloaded,
                            "totalBytes": total_len,
                            "percent": pct.max(0)
                        }),
                    );
                }
            },
            move || {
                emit_shell_webview_event(
                    &shell_done,
                    serde_json::json!({
                        "type": "update-progress",
                        "stage": "verifying",
                        "percent": 100u8
                    }),
                );
            },
        )
        .await
        .map_err(|e| e.to_string())?;

    let total_len = bytes.len() as u64;
    {
        let state = app.state::<PendingUpdateState>();
        let mut guard = state.0.lock().map_err(|e| e.to_string())?;
        *guard = Some((update, bytes));
    }

    emit_shell_webview_event(
        &webview,
        serde_json::json!({
            "type": "update-progress",
            "stage": "ready",
            "downloadedBytes": total_len,
            "totalBytes": total_len,
            "percent": 100u8
        }),
    );

    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
fn relaunch_app(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_shell_webview(&webview)?;
    let pending = {
        let state = app.state::<PendingUpdateState>();
        let mut guard = state.0.lock().map_err(|e| e.to_string())?;
        guard.take()
    };

    if let Some(ws_mgr) = app.try_state::<window_state::WindowStateManager>() {
        ws_mgr.persist_current_normal();
    }

    if let Some((update, bytes)) = pending {
        update.install(&bytes).map_err(|e| e.to_string())?;
    }

    #[cfg(target_os = "windows")]
    {
        // On Windows MSI/NSIS passive mode, update.install spawns the installer and exits Crown cleanly;
        // exiting without a competing app.restart() prevents Crown.exe file-lock contention.
        app.exit(0);
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        app.restart()
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();

    #[cfg(desktop)]
    {
        builder = builder
            .plugin(tauri_plugin_updater::Builder::new().build())
            .plugin(tauri_plugin_process::init());
    }

    builder
        .setup(|app| {
            #[cfg(target_os = "windows")]
            unsafe {
                let _ = windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
                    windows::core::w!("com.crown.browser"),
                );
            }

            let app_data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("crown-browser-data"));

            #[cfg(desktop)]
            let launch_intent = windows_shell::parse_launch_intent(std::env::args());

            #[cfg(target_os = "windows")]
            {
                match windows_shell::try_acquire_or_forward(&app_data_dir, launch_intent) {
                    windows_shell::SingleInstanceOutcome::Forwarded => {
                        // Forwarded Jump List / shortcut intent to running Crown instance; exit cleanly.
                        std::process::exit(0);
                    }
                    windows_shell::SingleInstanceOutcome::Primary(single_inst_guard) => {
                        let app_handle_ipc = app.handle().clone();
                        windows_shell::start_single_instance_listener(
                            &single_inst_guard,
                            move |intent| {
                                let handle = app_handle_ipc.clone();
                                let _ = app_handle_ipc.run_on_main_thread(move || {
                                    let _ = spawn_window_for_intent(&handle, intent, false);
                                });
                            },
                        );
                        app.manage(single_inst_guard);
                    }
                    windows_shell::SingleInstanceOutcome::FallbackStandalone => {
                        // Proceed standalone so mutex/pipe edge cases never silently kill startup.
                    }
                }

                let jump_list_dir = app_data_dir.clone();
                std::thread::spawn(move || {
                    windows_shell::register_windows_jump_list(&jump_list_dir);
                });
            }

            app.manage(cookie_jar::SystemCookieJar::new(&app_data_dir));
            app.manage(crypto_vault::SystemVault::new(&app_data_dir));
            app.manage(crypto_vault::PendingCredentialStore::default());
            app.manage(ShieldRuntimeState::default());
            app.manage(PopupPermissionState::default());
            app.manage(DownloadRegistry::default());
            #[cfg(desktop)]
            {
                app.manage(PendingUpdateState::default());
                app.manage(window_state::WindowStateManager::new(&app_data_dir));
            }

            #[cfg(desktop)]
            {
                let _ = spawn_window_for_intent(app.handle(), launch_intent, true);
            }

            #[cfg(not(desktop))]
            {
                let win_builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
                    .title("Crown Browser");
                let _ = win_builder.build();
            }

            Ok(())
        })
        .on_window_event(|window, event| match event {
            #[cfg(desktop)]
            tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) => {
                let is_minimized = window.is_minimized().unwrap_or(false);
                let is_maximized = window.is_maximized().unwrap_or(false);
                let scale = window.scale_factor().unwrap_or(1.0).max(0.5);
                let logical_size = window
                    .inner_size()
                    .ok()
                    .map(|s| ((s.width as f64) / scale, (s.height as f64) / scale));
                let physical_pos = window.outer_position().ok().map(|p| (p.x, p.y));

                if let Some(ws_mgr) = window.try_state::<window_state::WindowStateManager>() {
                    if let Some((changed_max, seq)) = ws_mgr.record_window_event(
                        window.label(),
                        is_minimized,
                        is_maximized,
                        physical_pos,
                        logical_size,
                    ) {
                        let shell_label = if window.label() == "main" {
                            "shell".to_string()
                        } else {
                            format!("{}-shell", window.label())
                        };
                        if let Some(shell_wv) = window.app_handle().get_webview(&shell_label) {
                            emit_shell_webview_event(
                                &shell_wv,
                                serde_json::json!({
                                    "type": "window-maximized",
                                    "maximized": changed_max,
                                    "seq": seq
                                }),
                            );
                        }
                    }
                }
            }
            tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed => {
                let is_destroyed = matches!(event, tauri::WindowEvent::Destroyed);
                if let Some(cookie_jar) = window.try_state::<cookie_jar::SystemCookieJar>() {
                    cookie_jar.clear_ephemeral();
                }
                #[cfg(desktop)]
                {
                    let is_incog = window.label().starts_with("incognito-");
                    if let Some(ws_mgr) = window.try_state::<window_state::WindowStateManager>() {
                        ws_mgr.persist_on_close(window.label(), is_incog, is_destroyed);
                    }
                    if let Some(dl_reg) = window.try_state::<DownloadRegistry>() {
                        dl_reg.cleanup_for_window(window.label(), is_incog);
                    }
                    let prefix = webview_window_prefix(window.label());
                    content_blocker::cleanup_window_webviews(&prefix);
                    if let Ok(mut guard) = webview_sync_cache().lock() {
                        guard.retain(|k, _| !k.starts_with(&prefix));
                    }
                    if let Ok(mut url_guard) = webview_url_cache().lock() {
                        url_guard.retain(|k, _| !k.starts_with(&prefix));
                    }
                    if let Ok(mut guards) = popup_guards().lock() {
                        guards.retain(|k, _| !k.starts_with(&prefix));
                    }
                    if let Ok(mut secs) = webview_frame_secrets().lock() {
                        secs.retain(|k, _| !k.starts_with(&prefix));
                    }
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            fetch_page_with_shield,
            download_file_native,
            pause_download_native,
            resume_download_native,
            cancel_download_native,
            open_incognito_window,
            open_new_window,
            fetch_chrome_crx,
            fetch_search_suggestions,
            window_minimize,
            window_toggle_maximize,
            window_is_maximized,
            window_start_dragging,
            window_close,
            get_app_version,
            update_cookie_policy_setting,
            update_vault_auth_setting,
            cookie_whitelist_add,
            cookie_whitelist_remove,
            vault_list_entries,
            vault_reveal_entry,
            vault_save_entry,
            vault_update_entry,
            vault_delete_entry,
            vault_commit_pending_save,
            vault_dismiss_pending_save,
            vault_get_matching_for_tab,
            vault_autofill_entry,
            open_or_navigate_tab_webview,
            sync_popup_permissions,
            allow_popup_once,
            sync_tab_webview,
            tab_webview_action,
            close_tab_webview,
            close_profile_webviews,
            clear_profile_browsing_data,
            clear_site_cookies,
            delete_web_profile_data,
            sync_shield_config,
            set_tab_webview_zoom,
            update_tab_webview_settings,
            check_for_updates,
            install_update,
            relaunch_app
        ])
        .run(tauri::generate_context!())
        .expect("error while running Crown browser application");
}
