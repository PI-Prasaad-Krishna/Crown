// Crown Browser Marketing Site — Progressive Enhancement Script

const GITHUB_REPO = 'PI-Prasaad-Krishna/Crown';
const RELEASE_API_URL = `https://api.github.com/repos/${GITHUB_REPO}/releases/latest`;
const RELEASE_BASE = `https://github.com/${GITHUB_REPO}/releases/latest/download`;
const FALLBACK_VERSION = '1.2.0';

function buildInstallers(version, assetMap = {}) {
  const v = version || FALLBACK_VERSION;
  const pick = (key, defaultName) => assetMap[key] || `${RELEASE_BASE}/${defaultName}`;
  const winMsi = pick('winMsi', `Crown_${v}_x64_en-US.msi`);
  const winExe = pick('winExe', `Crown_${v}_x64-setup.exe`);
  const macArm = pick('macArm', `Crown_${v}_aarch64.dmg`);
  const macX64 = pick('macX64', `Crown_${v}_x64.dmg`);
  const linApp = pick('linApp', `Crown_${v}_amd64.AppImage`);
  const linDeb = pick('linDeb', `Crown_${v}_amd64.deb`);

  return {
    windows: {
      heroLabel: 'Download for Windows',
      heroUrl: winMsi,
      title: 'Crown for Windows (64-bit)',
      desc: 'Requires Windows 10 or Windows 11 with Microsoft Edge WebView2 Runtime. Includes MSI installer and NSIS executable setup.',
      primaryLabel: 'Download Windows Installer (.msi)',
      primaryUrl: winMsi,
      secondaryLabel: 'Download Setup (.exe)',
      secondaryUrl: winExe,
      preview: `Target asset: ${winMsi}`
    },
    macos: {
      heroLabel: 'Download for macOS',
      heroUrl: macArm,
      title: 'Crown for macOS (Apple Silicon & Intel)',
      desc: 'Native WKWebView shell with encrypted AES-256-GCM vault and Touch ID / Keychain isolation. Choose Apple Silicon (.dmg) or Intel x64 (.dmg).',
      primaryLabel: 'Download Apple Silicon (.dmg)',
      primaryUrl: macArm,
      secondaryLabel: 'Download Intel (.dmg)',
      secondaryUrl: macX64,
      preview: `Target asset: ${macArm}`
    },
    linux: {
      heroLabel: 'Download for Linux',
      heroUrl: linApp,
      title: 'Crown for Linux (x86_64)',
      desc: 'Powered by WebKitGTK with strict SSRF and vault sandboxing. Distributed as portable AppImage and Debian package.',
      primaryLabel: 'Download AppImage',
      primaryUrl: linApp,
      secondaryLabel: 'Download Debian (.deb)',
      secondaryUrl: linDeb,
      preview: `Target asset: ${linApp}`
    },
    android: {
      heroLabel: 'View Installers',
      heroUrl: '#downloads',
      title: 'Crown for Android (Coming Soon)',
      desc: 'Built with Crown Shield stripping and clean one-row toolbar. Packaged APKs ship after device testing.',
      primaryLabel: 'APK Coming Soon',
      primaryUrl: '#downloads',
      disabled: true,
      secondaryLabel: 'View GitHub Source',
      secondaryUrl: `https://github.com/${GITHUB_REPO}`,
      preview: 'Status: Coming soon after device verification (buildable via npm run build:android)'
    }
  };
}

let INSTALLERS = buildInstallers(FALLBACK_VERSION);

const SHIELD_PROBES = {
  ad: {
    verdict: 'Blocked at WebResourceRequested (Ad Shim Served)',
    detail: 'Response: 200 application/javascript (window.google_ad_status = 1;) with zero external connection opened.'
  },
  tracker: {
    verdict: 'Blocked at Native Network Filter (Tracker Drop)',
    detail: 'Request to www.google-analytics.com stopped locally with empty payload, DNT: 1, and Sec-GPC: 1 headers enforced.'
  },
  utm: {
    verdict: 'Query Tracking Tokens Stripped Before Navigation',
    detail: 'Rewritten URL: https://example.com/article (removed utm_source and fbclid tracking identifiers).'
  },
  clean: {
    verdict: 'Allowed with DNT: 1 and Sec-GPC: 1 Headers',
    detail: 'Passed SSRF IPv4/IPv6 check, scheme check (HTTPS), and port firewall rules; rendered in active profile WebView2.'
  }
};

const PROFILE_SIMS = {
  personal: {
    verdict: 'web_profiles/default + Crown/vault.enc',
    detail: 'Cookies, IndexedDB, LocalStorage, and Vault storage paths are partitioned inside web_profiles/default.'
  },
  work: {
    verdict: 'web_profiles/profile-work + Crown/vaults/profile-work/vault.enc',
    detail: 'Switching profiles closes outgoing child webviews cleanly and mounts an independent Chromium storage root.'
  },
  incognito: {
    verdict: 'InPrivate Window (.incognito(true))',
    detail: 'Runs non-persistent WebView2 memory storage with zero disk writes to bookmarks, history, or frequent shortcuts.'
  }
};

const MEMORY_SIMS = {
  maximum: {
    verdict: 'Maximum: 1 active tab, all background tabs hibernated',
    detail: 'Unloads background WebView2 processes as soon as you switch focus, preserving scroll and full history stack.'
  },
  balanced: {
    verdict: 'Balanced: 2 active tabs, remaining tabs hibernated',
    detail: 'Active and most recent background tab stay warm; inactive tabs unload child webview handles until focused.'
  },
  moderate: {
    verdict: 'Moderate: up to 5 active tabs kept warm',
    detail: 'Designed for multi-tab workflows needing instant switching while still bounding peak idle RAM.'
  }
};

function detectPlatform() {
  const ua = navigator.userAgent || '';
  if (/Android/i.test(ua)) return 'android';
  if (/Macintosh|Mac OS X/i.test(ua)) return 'macos';
  if (/Linux/i.test(ua)) return 'linux';
  return 'windows';
}

function setupMobileDrawer() {
  const toggle = document.getElementById('mobile-nav-toggle');
  const drawer = document.getElementById('mobile-nav-drawer');
  if (!toggle || !drawer) return;

  const setOpen = (open) => {
    toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
    drawer.hidden = !open;
  };

  toggle.addEventListener('click', () => {
    setOpen(toggle.getAttribute('aria-expanded') !== 'true');
  });

  drawer.querySelectorAll('a').forEach((link) => {
    link.addEventListener('click', () => setOpen(false));
  });

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && !drawer.hidden) {
      setOpen(false);
      toggle.focus();
    }
  });
}

function bindTabGroup(tabSelector, onSelect) {
  const tabs = Array.from(document.querySelectorAll(tabSelector));
  if (!tabs.length) return;

  const activate = (tab, moveFocus = false) => {
    tabs.forEach((t) => {
      const active = t === tab;
      t.setAttribute('aria-selected', active ? 'true' : 'false');
      t.setAttribute('tabindex', active ? '0' : '-1');
      const panelId = t.getAttribute('aria-controls');
      if (panelId && panelId !== 'os-panel') {
        const panel = document.getElementById(panelId);
        if (panel) panel.hidden = !active;
      }
    });
    if (moveFocus) tab.focus({ preventScroll: true });
    onSelect(tab);
  };

  tabs.forEach((tab, idx) => {
    tab.addEventListener('click', () => activate(tab, false));
    tab.addEventListener('keydown', (e) => {
      if (e.key === 'ArrowRight') {
        e.preventDefault();
        activate(tabs[(idx + 1) % tabs.length], true);
      } else if (e.key === 'ArrowLeft') {
        e.preventDefault();
        activate(tabs[(idx - 1 + tabs.length) % tabs.length], true);
      }
    });
  });

  return activate;
}

function triggerUpdateMotion(el, cls = 'is-updated') {
  if (!el) return;
  el.classList.remove(cls);
  void el.offsetWidth;
  el.classList.add(cls);
}

function setupRevealObserver() {
  const nodes = Array.from(document.querySelectorAll('[data-reveal]'));
  if (!nodes.length) return;

  const prefersReduced = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  if (prefersReduced || typeof IntersectionObserver !== 'function') {
    nodes.forEach((n) => n.classList.add('is-seen'));
    return;
  }

  const io = new IntersectionObserver((entries) => {
    entries.forEach((entry) => {
      if (!entry.isIntersecting) return;
      entry.target.classList.add('is-seen');
      io.unobserve(entry.target);
    });
  }, { rootMargin: '0px 0px -8% 0px', threshold: 0.06 });

  nodes.forEach((n) => io.observe(n));
}

function setupWorkbenchProbes() {
  const bindProbes = (listId, attr, map, outId) => {
    const list = document.getElementById(listId);
    const out = document.getElementById(outId);
    if (!list || !out) return;
    const btns = Array.from(list.querySelectorAll('button'));
    btns.forEach((btn) => {
      btn.addEventListener('click', () => {
        const key = btn.getAttribute(attr);
        const info = map[key];
        if (!info) return;
        btns.forEach((b) => b.setAttribute('aria-pressed', b === btn ? 'true' : 'false'));
        out.querySelector('.probe-result__verdict').textContent = info.verdict;
        out.querySelector('.probe-result__detail').textContent = info.detail;
        triggerUpdateMotion(out);
      });
    });
  };

  bindProbes('shield-probe-list', 'data-probe', SHIELD_PROBES, 'engine-live-output');
  bindProbes('profile-probe-list', 'data-profile-sim', PROFILE_SIMS, 'profile-live-output');
  bindProbes('memory-probe-list', 'data-memory-sim', MEMORY_SIMS, 'memory-live-output');

  const previewImg = document.getElementById('workbench-preview-img');
  const workbenchFrame = previewImg ? previewImg.closest('.product-frame') : null;
  bindTabGroup('#engine [role="tab"]', (tab) => {
    if (!previewImg) return;
    if (tab.id === 'tab-profiles') {
      previewImg.src = './assets/screens/incognito.png';
      previewImg.alt = 'Crown isolated Private window with zero persisted browsing history';
      if (workbenchFrame) workbenchFrame.style.aspectRatio = '1490 / 993';
    } else if (tab.id === 'tab-memory') {
      previewImg.src = './assets/screens/settings.png';
      previewImg.alt = 'Crown Settings showing Memory Saver levels and Energy Saver controls';
      if (workbenchFrame) workbenchFrame.style.aspectRatio = '1917 / 1016';
    } else {
      previewImg.src = './assets/screens/newtab.png';
      previewImg.alt = 'Crown Browser workspace with Shield Guard request counters';
      if (workbenchFrame) workbenchFrame.style.aspectRatio = '1495 / 992';
    }
    triggerUpdateMotion(previewImg, 'is-swapping');
  });
}

function setupDownloads() {
  const heroBtn = document.getElementById('hero-download-btn');
  const heroLabel = document.getElementById('hero-download-label');
  const dlCard = document.querySelector('#downloads .download-card');
  const titleEl = document.getElementById('dl-title');
  const descEl = document.getElementById('dl-desc');
  const primaryBtn = document.getElementById('dl-primary-btn');
  const primaryLabel = document.getElementById('dl-primary-label');
  const secondaryBtn = document.getElementById('dl-secondary-btn');
  const previewEl = document.getElementById('dl-url-preview');
  const androidPreview = document.getElementById('dl-android-preview');

  if (primaryBtn) {
    primaryBtn.addEventListener('click', (e) => {
      if (primaryBtn.getAttribute('aria-disabled') === 'true') {
        e.preventDefault();
      }
    });
  }

  const applyPlatform = (osKey, animate = false) => {
    const cfg = INSTALLERS[osKey] || INSTALLERS.windows;
    if (titleEl) titleEl.textContent = cfg.title;
    if (descEl) descEl.textContent = cfg.desc;
    if (primaryBtn) {
      primaryBtn.href = cfg.primaryUrl;
      primaryBtn.setAttribute('aria-disabled', cfg.disabled ? 'true' : 'false');
      if (cfg.disabled) primaryBtn.setAttribute('tabindex', '-1');
      else primaryBtn.removeAttribute('tabindex');
    }
    if (primaryLabel) primaryLabel.textContent = cfg.primaryLabel;
    if (secondaryBtn) {
      secondaryBtn.textContent = cfg.secondaryLabel;
      secondaryBtn.href = cfg.secondaryUrl;
    }
    if (previewEl) previewEl.textContent = cfg.preview;
    if (androidPreview) {
      androidPreview.hidden = osKey !== 'android';
    }
    if (dlCard) {
      dlCard.classList.toggle('download-card--android', osKey === 'android');
    }
    if (animate) triggerUpdateMotion(dlCard);
  };

  const activateOsTab = bindTabGroup('#downloads [role="tab"]', (tab) => {
    currentOsKey = tab.dataset.os || 'windows';
    applyPlatform(currentOsKey, true);
  });

  const detected = detectPlatform();
  let currentOsKey = detected;
  const syncHero = () => {
    const cfg = INSTALLERS[detected] || INSTALLERS.windows;
    if (heroBtn) heroBtn.href = cfg.heroUrl;
    if (heroLabel) heroLabel.textContent = cfg.heroLabel;
  };
  syncHero();

  const initialTab = document.getElementById(`os-tab-${detected}`);
  if (initialTab && activateOsTab) {
    activateOsTab(initialTab, false);
  } else {
    applyPlatform(detected, false);
  }

  // Dynamically hydrate version badges & exact download links from the live GitHub Release
  // (only on pages that render download controls or version badges; skip on privacy.html).
  if (
    !document.querySelector('[data-release-version]') &&
    !document.getElementById('hero-download-btn')
  ) {
    return;
  }
  hydrateLatestReleaseFromGitHub((version, assetMap) => {
    INSTALLERS = buildInstallers(version, assetMap);
    document.querySelectorAll('[data-release-version]').forEach((el) => {
      el.textContent = version;
    });
    const ldScript = document.querySelector('script[type="application/ld+json"]');
    if (ldScript && ldScript.textContent) {
      try {
        const ld = JSON.parse(ldScript.textContent);
        ld.softwareVersion = version;
        ldScript.textContent = JSON.stringify(ld, null, 2);
      } catch {}
    }
    syncHero();
    applyPlatform(currentOsKey, false);
  });
}

function hydrateLatestReleaseFromGitHub(onReady) {
  if (typeof fetch !== 'function') return;
  const isSafeGithubAssetUrl = (raw) => {
    if (typeof raw !== 'string' || raw.includes('..') || raw.includes('\\')) return false;
    try {
      const u = new URL(raw);
      return (
        u.origin === 'https://github.com' &&
        u.pathname.startsWith('/PI-Prasaad-Krishna/Crown/releases/download/') &&
        !u.search &&
        !u.hash
      );
    } catch {
      return false;
    }
  };

  fetch(RELEASE_API_URL, { headers: { Accept: 'application/vnd.github+json' } })
    .then((res) => (res.ok ? res.json() : null))
    .then((data) => {
      if (!data || typeof data.tag_name !== 'string') return;
      const version = data.tag_name.trim().replace(/^v/i, '');
      if (!/^\d+\.\d+\.\d+([-.][0-9A-Za-z.]+)?$/.test(version)) return;

      const assetMap = {};
      const assets = Array.isArray(data.assets) ? data.assets : [];
      for (const a of assets) {
        const name = String(a?.name || '');
        const url = String(a?.browser_download_url || '');
        if (!isSafeGithubAssetUrl(url)) continue;
        if (/\.msi$/i.test(name) && !assetMap.winMsi) assetMap.winMsi = url;
        else if (/-setup\.exe$/i.test(name) && !assetMap.winExe) assetMap.winExe = url;
        else if (/aarch64\.dmg$/i.test(name) && !assetMap.macArm) assetMap.macArm = url;
        else if (/x64\.dmg$/i.test(name) && !assetMap.macX64) assetMap.macX64 = url;
        else if (/\.AppImage$/i.test(name) && !assetMap.linApp) assetMap.linApp = url;
        else if (/\.deb$/i.test(name) && !assetMap.linDeb) assetMap.linDeb = url;
      }
      onReady(version, assetMap);
    })
    .catch(() => {
      // Silently keep fallback version if offline or GitHub API rate-limited
    });
}

function setupFaqAccordion() {
  const items = Array.from(document.querySelectorAll('.faq-item'));
  if (!items.length) return;

  const prefersReduced = () =>
    window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  const closeTimers = new WeakMap();

  const expand = (item) => {
    const prevTimer = closeTimers.get(item);
    if (prevTimer) {
      clearTimeout(prevTimer);
      closeTimers.delete(item);
    }
    item.open = true;
    if (prefersReduced()) {
      item.setAttribute('data-expanded', 'true');
      return;
    }
    requestAnimationFrame(() => {
      item.setAttribute('data-expanded', 'true');
    });
  };

  const collapse = (item) => {
    const prevTimer = closeTimers.get(item);
    if (prevTimer) {
      clearTimeout(prevTimer);
      closeTimers.delete(item);
    }
    item.setAttribute('data-expanded', 'false');
    if (prefersReduced()) {
      item.open = false;
      return;
    }
    const timer = setTimeout(() => {
      if (item.getAttribute('data-expanded') !== 'true') {
        item.open = false;
      }
      closeTimers.delete(item);
    }, 430);
    closeTimers.set(item, timer);
  };

  items.forEach((item) => {
    item.setAttribute('data-expanded', item.open ? 'true' : 'false');
    const summary = item.querySelector('.faq-item__q');
    if (!summary) return;
    summary.addEventListener('click', (e) => {
      e.preventDefault();
      const isExpanded = item.getAttribute('data-expanded') === 'true';
      if (isExpanded) {
        collapse(item);
        return;
      }
      items.forEach((other) => {
        if (other !== item && (other.open || other.getAttribute('data-expanded') === 'true')) {
          collapse(other);
        }
      });
      expand(item);
    });
  });
}

setupRevealObserver();
setupMobileDrawer();
setupWorkbenchProbes();
setupDownloads();
setupFaqAccordion();
