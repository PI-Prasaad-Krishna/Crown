import { suite, test, assert, assertEqual, assertTrue, assertFalse } from '../runner.js';
import { DownloadManager } from '../../src/js/downloads.js';

suite('Feature: Download Manager', () => {
  test('Identifies downloadable binary and media file extensions', () => {
    const dm = new DownloadManager();

    assertTrue(dm.isDownloadableUrl('https://example.com/archive.zip'));
    assertTrue(dm.isDownloadableUrl('https://example.com/setup.exe'));
    assertFalse(dm.isDownloadableUrl('https://example.com/document.pdf'));
    assertTrue(dm.isDownloadableUrl('https://example.com/app.apk'));
    assertTrue(dm.isDownloadableUrl('https://example.com/video.mp4?token=abc'));

    assertFalse(dm.isDownloadableUrl('https://example.com/page.html'));
    assertFalse(dm.isDownloadableUrl('https://example.com/'));
  });

  test('Tracks active and completed download tasks', async () => {
    const dm = new DownloadManager();
    const id = await dm.startDownload('https://example.com/package.zip', 'custom-name.zip');
    assertTrue(typeof id === 'string' && id.startsWith('dl-'));
    assertEqual(dm.downloads.length, 1);
    assertEqual(dm.downloads[0].filename, 'custom-name.zip');
    dm.cancelDownload(id);
  });

  test('Prevents query/fragment extension spoofing, BiDi RLO spoofing, and malformed URI crashes', async () => {
    const dm = new DownloadManager();
    const id1 = await dm.startDownload('https://cdn.example.com/song.mp3?next=/installer.exe#/setup.msi');
    const dl1 = dm.downloads.find(d => d.id === id1);
    assertEqual(dl1.filename, 'song.mp3', 'Filename must come strictly from URL pathname');
    dm.cancelDownload(id1);

    const id2 = await dm.startDownload('https://example.com/report%ZZ.zip');
    const dl2 = dm.downloads.find(d => d.id === id2);
    assertEqual(dl2.filename, 'report%ZZ.zip', 'Malformed percent escape must not throw URIError');
    dm.cancelDownload(id2);

    const id3 = await dm.startDownload('https://example.com/file.zip', 'invoice_\u202Efdp.exe');
    const dl3 = dm.downloads.find(d => d.id === id3);
    assertFalse(dl3.filename.includes('\u202E'), 'Unicode BiDi RLO must be stripped');
    dm.cancelDownload(id3);
  });

  test('Supports Pause, Resume, Interrupted progress events and blocks terminal-state resurrection', () => {
    const dm = new DownloadManager();
    dm.downloads = [
      {
        id: 'dl-resumable',
        url: 'https://example.com/big.iso',
        filename: 'big.iso',
        totalBytes: 1000,
        receivedBytes: 250,
        state: 'downloading',
        resumable: true,
        native: false,
        speed: '100 KB/s',
        startTime: Date.now(),
        _attemptId: 1
      }
    ];

    dm.handleNativeProgress({
      downloadId: 'dl-resumable',
      receivedBytes: 500,
      totalBytes: 1000,
      state: 'interrupted'
    });
    assertEqual(dm.downloads[0].state, 'interrupted');
    assertEqual(dm.downloads[0].receivedBytes, 500);
    assertTrue(dm.downloads[0].resumable);

    dm.cancelDownload('dl-resumable');
    assertEqual(dm.downloads[0].state, 'cancelled');

    // Late async native event must NOT resurrect a cancelled download
    dm.handleNativeProgress({
      downloadId: 'dl-resumable',
      receivedBytes: 700,
      totalBytes: 1000,
      state: 'downloading'
    });
    assertEqual(dm.downloads[0].state, 'cancelled', 'Terminal cancelled state must stay immutable');
  });

  test('Clears completed, cancelled, and failed downloads while preserving active/paused/interrupted state', () => {
    const dm = new DownloadManager();
    dm.downloads = [
      { id: 'dl-1', filename: 'file1.zip', state: 'completed' },
      { id: 'dl-2', filename: 'file2.iso', state: 'downloading' },
      { id: 'dl-3', filename: 'file3.iso', state: 'paused' },
      { id: 'dl-4', filename: 'file4.iso', state: 'interrupted' },
      { id: 'dl-5', filename: 'file5.zip', state: 'failed' },
      { id: 'dl-6', filename: 'file6.zip', state: 'cancelled' }
    ];

    dm.clearCompleted();
    assertEqual(dm.downloads.length, 3);
    assertEqual(dm.downloads.map(d => d.id).join(','), 'dl-2,dl-3,dl-4');
  });
});
