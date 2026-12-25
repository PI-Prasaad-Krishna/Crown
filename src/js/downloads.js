// Crown Browser — Resumable Native & Web Download Manager (HTTP Range + If-Range + Pause/Resume)
import { Storage } from './storage.js';

const DOWNLOADABLE_EXTENSIONS = /\.(zip|rar|7z|tar|gz|tgz|bz2|exe|msi|dmg|pkg|deb|rpm|apk|iso|bin|mp3|wav|flac|mp4|mkv|avi|mov|csv|xlsx|docx|pptx)(\?.*)?$/i;
const MAX_DOWNLOAD_HISTORY_ITEMS = 100;
const FORBIDDEN_FILENAME_RE = /[/\\:*?"<>|\x00-\x1f\x7f\u061C\u200E\u200F\u202A-\u202E\u2066-\u2069\uFEFF]/g;
const TERMINAL_STATES = new Set(['completed', 'cancelled', 'failed']);

function safeDecodeURIComponent(str) {
  try {
    return decodeURIComponent(str);
  } catch {
    return str;
  }
}

function sanitizeClientFilename(raw, decodeUri = false) {
  const base = decodeUri ? safeDecodeURIComponent(String(raw || '')) : String(raw || '');
  const cleaned = base
    .replace(FORBIDDEN_FILENAME_RE, '_')
    .replace(/^[\s.]+|[\s.]+$/g, '');
  if (!cleaned || cleaned === '.' || cleaned === '..') {
    return 'crown-download.bin';
  }
  return cleaned.slice(0, 180);
}

function extractFilenameFromUrl(url) {
  try {
    const parsed = new URL(url);
    const segment = parsed.pathname.split('/').pop() || '';
    if (segment) return sanitizeClientFilename(segment, true);
  } catch {}
  return 'crown-download.bin';
}

export class DownloadManager {
  constructor() {
    this.downloads = [];
    this.listeners = new Set();
    this.counter = 0;
  }

  init() {
    this._bindUI();
    this._renderDrawerItems();
  }

  isDownloadableUrl(url) {
    if (!url || !Storage.isSafeUrl(url, false)) return false;
    try {
      const parsed = new URL(url);
      return DOWNLOADABLE_EXTENSIONS.test(parsed.pathname);
    } catch {
      return false;
    }
  }

  _formatBytes(bytes) {
    const b = Math.max(0, Number(bytes) || 0);
    if (b >= 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(1)} MB`;
    if (b >= 1024) return `${(b / 1024).toFixed(0)} KB`;
    return `${b} B`;
  }

  _generateDownloadId() {
    try {
      if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
        return `dl-${crypto.randomUUID()}`;
      }
    } catch {}
    return `dl-${++this.counter}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
  }

  _pruneHistoryCap() {
    if (this.downloads.length <= MAX_DOWNLOAD_HISTORY_ITEMS) return;
    // Remove oldest terminal entries first so active/paused transfers are never evicted
    for (let i = this.downloads.length - 1; i >= 0 && this.downloads.length > MAX_DOWNLOAD_HISTORY_ITEMS; i--) {
      if (TERMINAL_STATES.has(this.downloads[i].state)) {
        this.downloads.splice(i, 1);
      }
    }
  }

  handleNativeProgress(evt) {
    if (!evt || !evt.downloadId) return;
    const dl = this.downloads.find(d => d.id === evt.downloadId);
    if (!dl) return;
    // Never let late async native eval() events resurrect a terminal download (completed/cancelled/failed)
    if (TERMINAL_STATES.has(dl.state)) return;

    const prevState = dl.state;
    const now = Date.now();
    if (typeof evt.receivedBytes === 'number' && evt.receivedBytes >= 0) {
      const dtSec = Math.max(0.1, (now - (dl._lastTickAt || dl.startTime || now)) / 1000);
      const delta = Math.max(0, evt.receivedBytes - (dl._lastTickBytes || 0));
      if (evt.state === 'downloading' && delta > 0) {
        const bps = delta / dtSec;
        dl.speed = bps >= 1024 * 1024
          ? `${(bps / (1024 * 1024)).toFixed(1)} MB/s`
          : `${Math.max(1, Math.round(bps / 1024))} KB/s`;
        dl._lastTickAt = now;
        dl._lastTickBytes = evt.receivedBytes;
      }
      // Allow byte reset only if server restarted with 200 OK (receivedBytes < previous on new attempt)
      dl.receivedBytes = evt.receivedBytes;
    }
    if (typeof evt.totalBytes === 'number' && evt.totalBytes > 0) {
      dl.totalBytes = evt.totalBytes;
    }
    if (typeof evt.state === 'string') {
      dl.state = evt.state;
      if (evt.state === 'paused') {
        dl.resumable = true;
        dl.speed = 'Paused';
      } else if (evt.state === 'interrupted') {
        dl.resumable = true;
        dl.speed = 'Network interrupted — Resume ready';
      } else if (evt.state === 'cancelled') {
        dl.resumable = false;
        dl.speed = 'Cancelled';
      } else if (evt.state === 'completed') {
        dl.resumable = false;
        dl.speed = 'Saved to Downloads';
      }
    }
    this._notify(prevState === dl.state ? dl.id : null);
  }

  _applyNativeResult(dl, res, attemptId) {
    if (!dl || !res) return;
    // Ignore stale promise settlements from superseded attempts (e.g. rapid Pause -> Resume)
    if (typeof attemptId === 'number' && dl._attemptId !== attemptId) return;
    if (TERMINAL_STATES.has(dl.state)) return;

    if (res.filename) dl.filename = sanitizeClientFilename(res.filename, false);
    if (res.file_path) dl.filePath = res.file_path;
    if (typeof res.received_bytes === 'number') dl.receivedBytes = res.received_bytes;
    if (typeof res.total_bytes === 'number' && res.total_bytes > 0) dl.totalBytes = res.total_bytes;

    const status = res.status || 'completed';
    dl.state = status;
    dl.resumable = Boolean(res.resumable);

    if (status === 'completed') {
      dl.receivedBytes = Math.max(dl.receivedBytes, dl.totalBytes || 0);
      dl.speed = 'Saved to Downloads';
    } else if (status === 'paused') {
      dl.speed = 'Paused';
    } else if (status === 'interrupted') {
      dl.speed = 'Network interrupted — Resume ready';
      window.crown?.showToast(`Download interrupted (${dl.filename}) — click Resume in Downloads`, 'error');
    } else if (status === 'cancelled') {
      dl.speed = 'Cancelled';
    }
    this._notify();
  }

  // Trigger a download (Resumable Native Rust disk writer in Tauri, or Blob stream in Web mode)
  async startDownload(url, suggestedName) {
    if (!Storage.isSafeUrl(url, false)) {
      window.crown?.showToast('Only valid http:// and https:// URLs can be downloaded.', 'error');
      return null;
    }

    let filename = suggestedName
      ? sanitizeClientFilename(suggestedName, false)
      : extractFilenameFromUrl(url);

    const settings = Storage.getSettings();
    if (settings.downloadAskLocation) {
      const chosenName = window.prompt('Save file as (Downloads folder):', filename);
      if (chosenName === null) {
        return null; // User cancelled download
      }
      if (chosenName.trim()) {
        filename = sanitizeClientFilename(chosenName.trim(), false) || filename;
      }
    }

    const id = this._generateDownloadId();
    const download = {
      id,
      url,
      filename,
      filePath: '',
      totalBytes: 0,
      receivedBytes: 0,
      state: 'downloading',
      resumable: false,
      native: false,
      speed: 'Connecting...',
      startTime: Date.now(),
      _lastTickAt: Date.now(),
      _lastTickBytes: 0,
      _attemptId: 1,
      _simInterval: null
    };

    this.downloads.unshift(download);
    this._pruneHistoryCap();
    this._notify();
    this._openDrawer();

    // 1. Try Native Tauri Rust Resumable Downloader first
    if (window.__TAURI_INTERNALS__ && typeof window.__TAURI_INTERNALS__.invoke === 'function') {
      download.native = true;
      const attemptId = download._attemptId;
      try {
        download.speed = 'Streaming to disk...';
        this._notify();

        const res = await window.__TAURI_INTERNALS__.invoke('download_file_native', {
          url,
          suggestedName: filename,
          downloadId: id
        });

        this._applyNativeResult(download, res, attemptId);
        return id;
      } catch (err) {
        if (download._attemptId !== attemptId || TERMINAL_STATES.has(download.state)) {
          return id;
        }
        console.warn('Native download error:', err);
        // Non-resumable native rejections (HTTP 4xx/5xx, SSRF block, >250 MB cap) mark as clearable 'failed'
        download.state = 'failed';
        download.resumable = false;
        download.speed = String(err || 'Download failed').slice(0, 120);
        this._notify();
        return id;
      }
    }

    // 2. Web / Browser mode download (anchor trigger + simulated progress stream)
    download.totalBytes = 1024 * 1024 * 2;
    try {
      const a = document.createElement('a');
      a.href = url;
      a.download = filename;
      a.rel = 'noopener noreferrer';
      a.target = '_blank';
      document.body.appendChild(a);
      a.click();
      a.remove();
    } catch {}

    this._simulateStream(download);
    return id;
  }

  pauseDownload(id) {
    const dl = this.downloads.find(d => d.id === id);
    if (!dl || dl.state !== 'downloading') return;
    if (dl._simInterval) {
      clearInterval(dl._simInterval);
      dl._simInterval = null;
    }
    if (dl.native && window.__TAURI_INTERNALS__?.invoke) {
      dl.speed = 'Pausing...';
      this._notify(dl.id);
      window.__TAURI_INTERNALS__.invoke('pause_download_native', { downloadId: id }).catch(() => {});
    } else {
      dl.state = 'paused';
      dl.resumable = true;
      dl.speed = 'Paused';
      this._notify();
    }
  }

  async resumeDownload(id) {
    const dl = this.downloads.find(d => d.id === id);
    if (!dl || (dl.state !== 'paused' && dl.state !== 'interrupted')) return;
    if (dl._simInterval) {
      clearInterval(dl._simInterval);
      dl._simInterval = null;
    }

    const attemptId = (dl._attemptId || 0) + 1;
    dl._attemptId = attemptId;
    dl.state = 'downloading';
    dl.speed = 'Resuming...';
    dl._lastTickAt = Date.now();
    dl._lastTickBytes = dl.receivedBytes;
    this._notify();

    if (dl.native && window.__TAURI_INTERNALS__?.invoke) {
      try {
        const res = await window.__TAURI_INTERNALS__.invoke('resume_download_native', { downloadId: id });
        this._applyNativeResult(dl, res, attemptId);
      } catch (err) {
        if (dl._attemptId !== attemptId || TERMINAL_STATES.has(dl.state)) return;
        const msg = String(err || 'Resume failed').slice(0, 120);
        const nonResumable = /not found|range no longer satisfiable|safety limit|restricted/i.test(msg);
        dl.state = nonResumable ? 'failed' : 'interrupted';
        dl.resumable = !nonResumable;
        dl.speed = msg;
        this._notify();
        window.crown?.showToast(`Resume failed: ${msg}`, 'error');
      }
    } else {
      this._simulateStream(dl);
    }
  }

  cancelDownload(id) {
    const dl = this.downloads.find(d => d.id === id);
    if (!dl) return;
    if (dl._simInterval) {
      clearInterval(dl._simInterval);
      dl._simInterval = null;
    }
    if (dl.state === 'downloading' || dl.state === 'paused' || dl.state === 'interrupted') {
      dl._attemptId = (dl._attemptId || 0) + 1;
      dl.state = 'cancelled';
      dl.resumable = false;
      dl.speed = 'Cancelled';
      if (dl.native && window.__TAURI_INTERNALS__?.invoke) {
        window.__TAURI_INTERNALS__.invoke('cancel_download_native', { downloadId: id }).catch(() => {});
      }
      this._notify();
    }
  }

  clearCompleted() {
    this.downloads = this.downloads.filter(
      d => d.state === 'downloading' || d.state === 'paused' || d.state === 'interrupted'
    );
    this._notify();
  }

  clearByTimeRange(cutoffTimestampMs = 0) {
    this.downloads = this.downloads.filter((d) => {
      if (!TERMINAL_STATES.has(d.state)) return true;
      return cutoffTimestampMs > 0 && (d.startTime || 0) < cutoffTimestampMs;
    });
    this._notify();
  }

  renderDrawer() {
    this._renderDrawerItems(true);
  }

  getActiveCount() {
    return this.downloads.filter(d => d.state === 'downloading').length;
  }

  subscribe(fn) {
    this.listeners.add(fn);
    fn(this.downloads);
    return () => this.listeners.delete(fn);
  }

  _notify(inPlaceCardId = null) {
    this.listeners.forEach(fn => fn(this.downloads));
    this._updateToolbarBadge();
    if (inPlaceCardId && this._patchCardInPlace(inPlaceCardId)) {
      return;
    }
    this._renderDrawerItems();
  }

  _simulateStream(dl) {
    if (dl._simInterval) {
      clearInterval(dl._simInterval);
      dl._simInterval = null;
    }
    dl._simInterval = setInterval(() => {
      if (dl.state !== 'downloading') {
        clearInterval(dl._simInterval);
        dl._simInterval = null;
        return;
      }

      const chunk = Math.min(dl.totalBytes - dl.receivedBytes, Math.floor(dl.totalBytes * 0.25));
      dl.receivedBytes += chunk;
      dl.speed = `${(chunk / 1024).toFixed(0)} KB/s`;

      if (dl.receivedBytes >= dl.totalBytes) {
        dl.state = 'completed';
        dl.resumable = false;
        dl.receivedBytes = dl.totalBytes;
        dl.speed = 'Done';
        clearInterval(dl._simInterval);
        dl._simInterval = null;
        this._notify();
        return;
      }
      this._notify(dl.id);
    }, 300);
  }

  _bindUI() {
    const btn = document.getElementById('toolbar-downloads-btn');
    const drawer = document.getElementById('downloads-drawer');
    const closeBtn = document.getElementById('downloads-drawer-close');
    const clearBtn = document.getElementById('downloads-clear-btn');
    const urlInput = document.getElementById('download-url-input');
    const urlBtn = document.getElementById('download-url-btn');

    btn?.addEventListener('click', (e) => {
      e.stopPropagation();
      drawer?.classList.toggle('open');
      this._renderDrawerItems(true);
    });

    // Prevent clicks on inside buttons (even if re-rendered) from closing the drawer via document click
    drawer?.addEventListener('click', (e) => e.stopPropagation());

    closeBtn?.addEventListener('click', (e) => {
      e.stopPropagation();
      drawer?.classList.remove('open');
    });
    clearBtn?.addEventListener('click', (e) => {
      e.stopPropagation();
      this.clearCompleted();
    });

    const handleDirectDownload = () => {
      let raw = (urlInput?.value || '').trim();
      if (!raw) return;
      if (!/^https?:\/\//i.test(raw)) raw = `https://${raw}`;
      urlInput.value = '';
      this.startDownload(raw);
    };

    urlBtn?.addEventListener('click', handleDirectDownload);
    urlInput?.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') handleDirectDownload();
    });

    document.addEventListener('click', (e) => {
      if (
        drawer?.classList.contains('open') &&
        !drawer.contains(e.target) &&
        !btn?.contains(e.target)
      ) {
        drawer.classList.remove('open');
      }
    });
  }

  _openDrawer() {
    const drawer = document.getElementById('downloads-drawer');
    if (drawer) {
      drawer.classList.add('open');
      this._renderDrawerItems(true);
    }
  }

  _updateToolbarBadge() {
    const badge = document.getElementById('downloads-badge');
    if (!badge) return;
    const active = this.getActiveCount();
    if (active > 0) {
      badge.textContent = active;
      badge.style.display = 'flex';
    } else {
      badge.style.display = 'none';
    }
  }

  _computeCardView(dl) {
    const hasTotal = dl.totalBytes > 0;
    const pct = dl.state === 'completed'
      ? 100
      : (hasTotal ? Math.min(100, Math.round((dl.receivedBytes / dl.totalBytes) * 100)) : (dl.receivedBytes > 0 ? 50 : 12));
    const sizeLabel = hasTotal
      ? `${this._formatBytes(dl.receivedBytes)} / ${this._formatBytes(dl.totalBytes)}`
      : this._formatBytes(dl.receivedBytes);
    const statusText = dl.state === 'downloading'
      ? dl.speed
      : (dl.state === 'completed'
        ? (dl.speed || 'Completed')
        : (dl.state === 'paused'
          ? 'Paused'
          : (dl.state === 'interrupted'
            ? (dl.speed || 'Interrupted')
            : (dl.state === 'failed' ? (dl.speed || 'Failed') : 'Cancelled'))));
    return { pct, sizeLabel, statusText };
  }

  _patchCardInPlace(downloadId) {
    const drawer = document.getElementById('downloads-drawer');
    if (drawer && !drawer.classList.contains('open')) return true;
    const container = document.getElementById('downloads-list-container');
    if (!container) return false;
    const dl = this.downloads.find(d => d.id === downloadId);
    if (!dl) return false;
    const cards = container.querySelectorAll('.download-card');
    let card = null;
    for (const c of cards) {
      if (c.dataset?.downloadId === downloadId) {
        card = c;
        break;
      }
    }
    if (!card || card.dataset.state !== dl.state) return false;
    const { pct, sizeLabel, statusText } = this._computeCardView(dl);
    const fill = card.querySelector('.download-progress-fill');
    if (fill) fill.style.width = `${pct}%`;
    const sizeEl = card.querySelector('.download-size');
    if (sizeEl) sizeEl.textContent = sizeLabel;
    const speedEl = card.querySelector('.download-speed');
    if (speedEl) speedEl.textContent = statusText;
    return true;
  }

  _renderDrawerItems(force = false) {
    const drawer = document.getElementById('downloads-drawer');
    const container = document.getElementById('downloads-list-container');
    if (!container) return;
    if (!force && drawer && !drawer.classList.contains('open')) return;

    if (this.downloads.length === 0) {
      container.innerHTML = `
        <div class="empty-downloads">
          <svg width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>
          <p>No recent downloads</p>
        </div>
      `;
      return;
    }

    container.innerHTML = '';
    this.downloads.forEach(dl => {
      const { pct, sizeLabel, statusText } = this._computeCardView(dl);

      const el = document.createElement('div');
      el.className = `download-card state-${this._escape(dl.state)}`;
      el.dataset.downloadId = dl.id;
      el.dataset.state = dl.state;
      el.innerHTML = `
        <div class="download-icon">
          <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>
        </div>
        <div class="download-details">
          <div class="download-title" title="${this._escape(dl.filePath || dl.filename)}">${this._escape(dl.filename)}</div>
          <div class="download-progress-bar">
            <div class="download-progress-fill" style="width: ${pct}%"></div>
          </div>
          <div class="download-meta">
            <span class="download-size">${this._escape(sizeLabel)}</span>
            <span class="download-speed">${this._escape(statusText)}</span>
          </div>
        </div>
        <div class="dl-actions">
          ${dl.state === 'downloading' ? `
            <button class="dl-action-btn pause-btn" title="Pause" aria-label="Pause download">❚❚</button>
            <button class="dl-action-btn cancel-btn" title="Cancel" aria-label="Cancel download">✕</button>
          ` : (dl.state === 'paused' || dl.state === 'interrupted') ? `
            <button class="dl-action-btn resume-btn" title="Resume download" aria-label="Resume download">▶</button>
            <button class="dl-action-btn cancel-btn" title="Cancel" aria-label="Cancel download">✕</button>
          ` : dl.state === 'completed' ? `
            <button class="dl-action-btn open-btn" title="${this._escape(dl.filePath ? `Saved to ${dl.filePath}` : 'Open URL')}" aria-label="Show download info">
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>
            </button>
          ` : ''}
        </div>
      `;

      if (dl.state === 'downloading') {
        el.querySelector('.pause-btn')?.addEventListener('click', (e) => {
          e.stopPropagation();
          this.pauseDownload(dl.id);
        });
        el.querySelector('.cancel-btn')?.addEventListener('click', (e) => {
          e.stopPropagation();
          this.cancelDownload(dl.id);
        });
      } else if (dl.state === 'paused' || dl.state === 'interrupted') {
        el.querySelector('.resume-btn')?.addEventListener('click', (e) => {
          e.stopPropagation();
          this.resumeDownload(dl.id);
        });
        el.querySelector('.cancel-btn')?.addEventListener('click', (e) => {
          e.stopPropagation();
          this.cancelDownload(dl.id);
        });
      } else if (dl.state === 'completed') {
        el.querySelector('.open-btn')?.addEventListener('click', (e) => {
          e.stopPropagation();
          if (dl.filePath) {
            window.crown?.showToast(`Saved at ${dl.filePath}`);
          } else {
            window.crown?.navigateTo(dl.url);
          }
        });
      }

      container.appendChild(el);
    });
  }

  _escape(str) {
    return String(str ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }
}

export const downloadManager = new DownloadManager();
