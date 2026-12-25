import { classifyMediaCandidate } from '../../../../shared/media-policy.mjs';
import { handleAutomaticMedia, forgetAutomaticMediaTab, resetAutomaticMedia } from '@/lib/automatic-media';
import { canonicalYoutubeUrl, isYoutubeHost } from '../../../../shared/youtube.mjs';
import { handleYoutubeVerificationMessage } from '@/lib/youtube-verification';
import { handleWebMediaCaptureMessage, setupWebMediaCapture } from '@/lib/web-media-capture';
import { defineBackground } from 'wxt/sandbox';
import { handoffBrowserDownload, isTransferableUrl, type HandoffOutcome } from '@/lib/download-handoff';
import { awaitHandoff, resumeHandoffs } from '@/lib/pending-handoffs';
import { requestableAddress, trackFormDownloads } from '@/lib/form-downloads';
import { getCookiesForUrl, type BrowserSession } from '@/lib/session-cookies';
import { getDlmanClient, resetDlmanClient } from '@/lib/api-client';
import type { WsEvent } from '@/lib/api-client';
import { settingsStorage, disabledSitesStorage } from '@/lib/storage';
import { isDownloadableUrl, matchesPatterns, extractFilename } from '@/lib/utils';
import type { BatchLink, ExtensionSettings, ShowDialogResponse } from '@/types';
import type { MediaDownloadRequest, DetectedMedia } from '@/lib/media-types';

export default defineBackground(() => {
  console.log('[DLMan] Background service worker started');
  setupWebMediaCapture();

  // Compat shim: browser.action (MV3) vs browser.browserAction (Firefox MV2)
  const actionApi = browser.action ?? (browser as any).browserAction;

  let currentSettings: ExtensionSettings | null = null;
  let connectionStatus: 'connected' | 'disconnected' | 'connecting' = 'disconnected';

  // Name for the periodic reconnection alarm
  const RECONNECT_ALARM = 'dlman-reconnect';

  // ============================================================================
  // Initialization
  // ============================================================================

  async function init() {
    // Load settings
    currentSettings = await initialSettings;
    console.log('[DLMan] Settings loaded:', currentSettings);

    // Set up context menus
    await setupContextMenus();

    // Watch for setting changes
    settingsStorage.watch((settings) => {
      if (settings) {
        const portChanged = currentSettings?.port !== settings.port;
        currentSettings = settings;
        resetAutomaticMedia();

        // Reconnect if port changed
        if (portChanged) {
          resetDlmanClient();
          connectToDlman();
        }

        updateBadge();
      }
    });

    // Set up periodic reconnection via alarms API
    setupReconnectAlarm();

    // Try to connect to DLMan
    await connectToDlman();

    // Update badge
    updateBadge();
  }

  // ============================================================================
  // Periodic reconnection via browser.alarms
  // ============================================================================

  function setupReconnectAlarm() {
    // Create alarm that fires every 30 seconds
    browser.alarms.create(RECONNECT_ALARM, { periodInMinutes: 0.5 });
  }

  function setupAlarmListener() {
    browser.alarms.onAlarm.addListener(async (alarm) => {
      if (alarm.name !== RECONNECT_ALARM) return;
      void resumeHandoffs(reportHandoff);

      // Only reconnect if enabled and currently disconnected
      const settings = currentSettings ?? await initialSettings;
      if (!settings.enabled || connectionStatus === 'connected') return;

      console.log('[DLMan] Alarm: attempting reconnection...');
      await connectToDlman();
    });
  }

  // ============================================================================
  // DLMan Connection
  // ============================================================================

  let automaticConnected = false;
  function resumeAutomaticMedia() {
    if (automaticConnected) return;
    automaticConnected = true;
    resetAutomaticMedia();
    void browser.tabs.query({}).then((tabs) => {
      for (const tab of tabs) if (tab.id != null) {
        browser.tabs.sendMessage(tab.id, { type: 'media-discovery-retry' }).catch(() => {});
      }
    });
  }

  function configuredClient(port: number) {
    return getDlmanClient({
      port,
      onConnect: () => {
        resumeAutomaticMedia();
        connectionStatus = 'connected';
        updateBadge();
        console.log('[DLMan] Connected to desktop app');
      },
      onDisconnect: () => {
        automaticConnected = false;
        connectionStatus = 'disconnected';
        updateBadge();
        console.log('[DLMan] Disconnected from desktop app');
      },
      onEvent: (event: WsEvent) => {
        // Broadcast real-time events to popup if open
        if (event.type === 'progress' && event.id) {
          browser.runtime.sendMessage({
            type: 'download_progress',
            payload: {
              id: event.id,
              downloaded: event.downloaded ?? 0,
              total: event.total ?? null,
              speed: event.speed ?? 0,
              eta: event.eta ?? null,
            },
          }).catch(() => {
            // Popup not open, ignore
          });
        } else if (event.type === 'status_changed' || event.type === 'download_added') {
          // Tell popup to refresh its data
          browser.runtime.sendMessage({
            type: 'data_changed',
          }).catch(() => {});
        }
      },
      onError: (error: string) => {
        console.error('[DLMan] Server error:', error);
      },
    });
  }

  /** An event may wake the worker before its settings are loaded. */
  async function desktopClient() {
    return configuredClient((currentSettings ?? await initialSettings).port);
  }

  async function connectToDlman() {
    const settings = currentSettings ?? await initialSettings;
    if (!settings.enabled) {
      connectionStatus = 'disconnected';
      updateBadge();
      return;
    }

    connectionStatus = 'connecting';
    updateBadge();

    const client = configuredClient(settings.port);

    // First check if the app is even running
    const isRunning = await client.ping();
    if (!isRunning) {
      automaticConnected = false;
      connectionStatus = 'disconnected';
      updateBadge();
      console.log('[DLMan] Desktop app not running');
      return;
    }

    // App is running — try to open WebSocket for real-time events
    const wsConnected = await client.connect();
    if (wsConnected) {
      connectionStatus = 'connected';
    } else {
      // WS failed but HTTP ping works — mark as connected (HTTP-only mode)
      connectionStatus = 'connected';
      console.log('[DLMan] Connected via HTTP only (WebSocket unavailable)');
    }
    updateBadge();
  }

  // ============================================================================
  // Context Menu
  // ============================================================================

  async function setupContextMenus() {
    await browser.contextMenus.removeAll();

    browser.contextMenus.create({
      id: 'download-with-dlman',
      title: 'Download with DLMan',
      contexts: ['link', 'video', 'audio', 'image'],
    });

    // "Download Video" — appears when right-clicking near a video
    browser.contextMenus.create({
      id: 'download-video-dlman',
      title: 'Download Video with DLMan',
      contexts: ['video', 'page'],
    });

    browser.contextMenus.create({
      id: 'download-selected-links',
      title: 'Download selected links with DLMan',
      contexts: ['selection'],
    });

    browser.contextMenus.create({
      id: 'download-all-links',
      title: 'Download all links with DLMan',
      contexts: ['page'],
    });

    browser.contextMenus.create({
      id: 'separator-1',
      type: 'separator',
      contexts: ['page', 'link', 'selection'],
    });

    browser.contextMenus.create({
      id: 'toggle-site',
      title: 'Disable DLMan on this site',
      contexts: ['page', 'link'],
    });
  }

  browser.contextMenus.onClicked.addListener(async (info, tab) => {
    const session = sessionOf(tab);
    switch (info.menuItemId) {
      case 'download-with-dlman': {
        const url = info.linkUrl || info.srcUrl;
        if (url && await handleDownload({ ...session, url }) === 'sent') showToast(tab?.id, 1);
        break;
      }

      case 'download-video-dlman':
        if (tab?.url && isYoutubeHost(tab.url)) {
          const canonical = canonicalYoutubeUrl(tab.url);
          if (canonical) await handleDownload({ url: canonical });
          return;
        }
        // Ask content script for the detected video near the click point
        if (tab?.id) {
          let request: MediaDownloadRequest | undefined;
          try {
            // Read stored right-click coordinates from content script
            const stored = await browser.storage.local.get('lastRightClick') as { lastRightClick?: { x: number; y: number } };
            const x = stored?.lastRightClick?.x ?? 0;
            const y = stored?.lastRightClick?.y ?? 0;

            const resp = await browser.tabs.sendMessage(tab.id, {
              type: 'get-video-at-point',
              x,
              y,
            }, { frameId: info.frameId ?? 0 }) as { request?: MediaDownloadRequest };
            request = resp?.request;
          } catch { /* Content script not ready */ }
          if (request) {
            const result = await sendMedia(request, session)
              .catch((error: Error) => ({ success: false, sent: false, error: error.message }));
            if (result.sent) showToast(tab.id, 1);
            else if (!result.success) notify('DLMan Error', result.error || 'Failed to send the video to DLMan');
          } else {
            // No detected media — try srcUrl if it's a real media URL
            // (skip blob:, data:, and page URLs which are useless)
            const src = info.srcUrl;
            if (src && isTransferableUrl(src) && /\.(mp4|webm|m3u8|mpd|mkv|mov|m4v|flv)/i.test(src)
              && await handleDownload({ ...session, url: src }) === 'sent') showToast(tab.id, 1);
          }
        }
        break;

      case 'download-selected-links':
        if (tab?.id) {
          try {
            // Only the frame that was clicked has the selection.
            const response = await browser.tabs.sendMessage(tab.id, { type: 'get-selected-links' },
              { frameId: info.frameId ?? 0 }) as { links?: string[] };
            const links = response?.links || [];
            if (links.length === 0) notify('DLMan', 'No links found in selection');
            else await sendLinks(tab.id, links.map((url) => ({ url, referrer: info.frameUrl || tab.url })), session);
          } catch (error) {
            console.error('[DLMan] Failed to get selected links:', error);
          }
        }
        break;

      case 'download-all-links':
        if (tab?.id) {
          // Each frame answers with its own links.
          collectLinks(tab.id, [], session);
          browser.tabs.sendMessage(tab.id, { type: 'get-all-links' }).catch(() => {});
        }
        break;

      case 'toggle-site':
        if (tab?.url) {
          try {
            const hostname = new URL(tab.url).hostname;
            const isNowDisabled = await disabledSitesStorage.toggle(hostname);

            if (currentSettings?.showNotifications) {
              browser.notifications.create({
                type: 'basic',
                iconUrl: 'icon/128.png',
                title: 'DLMan',
                message: isNowDisabled
                  ? `Disabled on ${hostname}`
                  : `Enabled on ${hostname}`,
              });
            }
          } catch (error) {
            console.error('[DLMan] Failed to toggle site:', error);
          }
        }
        break;
    }
  });

  // ============================================================================
  // Download Interception
  // ============================================================================

  const DOWNLOADABLE_MIME_TYPES = [
    'application/zip',
    'application/x-zip-compressed',
    'application/vnd.rar',
    'application/x-rar-compressed',
    'application/x-7z-compressed',
    'application/x-tar',
    'application/gzip',
    'application/x-bzip2',
    'application/x-xz',
    'application/octet-stream',
    'binary/octet-stream',
    'application/force-download',
    'application/x-download',
    'application/vnd.android.package-archive',
    'application/x-msdownload',
    'application/x-msi',
    'application/x-apple-diskimage',
    'application/x-iso9660-image',
    'video/mp4',
    'video/x-matroska',
    'video/x-msvideo',
    'video/quicktime',
    'video/webm',
    'audio/mpeg',
    'audio/flac',
    'audio/wav',
    'audio/mp4',
    'audio/aac',
    'audio/ogg',
    'application/pdf',
    'application/vnd.ms-excel',
    'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
    'application/msword',
    'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
    'application/vnd.ms-powerpoint',
    'application/vnd.openxmlformats-officedocument.presentationml.presentation',
  ];

  function isDownloadableMimeType(mimeType: string | undefined): boolean {
    if (!mimeType) return false;
    const lowerMime = mimeType.toLowerCase().split(';')[0].trim();
    return DOWNLOADABLE_MIME_TYPES.some(
      (mime) => lowerMime === mime || lowerMime.startsWith(mime + ';'),
    );
  }

  /** The browser reports a full path, which is of no use to the desktop. */
  const browserFilename = (item: BrowserDownload) => item.filename?.split(/[\\/]/).pop() || undefined;

  function shouldIntercept(item: BrowserDownload, patterns: string[]): boolean {
    // Options promises that without patterns all downloads are intercepted.
    if (patterns.length === 0) return !/^(text\/html|application\/xhtml\+xml)\b/i.test(item.mime || '');
    return isDownloadableMimeType(item.mime)
      || [item.url, item.finalUrl].some((url) => !!url && isDownloadableUrl(url, patterns))
      || matchesPatterns(browserFilename(item) || '', patterns);
  }

  /** Browsers settle the file name only shortly after announcing a download. */
  async function withFilename(item: BrowserDownload): Promise<BrowserDownload> {
    for (const delay of [0, 200]) {
      if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
      const [latest] = await browser.downloads.search({ id: item.id }).catch(() => []);
      if (latest?.filename) return { ...item, ...latest };
    }
    return item;
  }

  function reportHandoff(outcome: HandoffOutcome) {
    if (outcome === 'stopped') {
      notify('Download stopped', 'DLMan did not take this download and the browser could not continue it. Retry it in the browser\'s downloads list.');
    } else if (outcome === 'returned' && currentSettings?.showNotifications) {
      notify('DLMan', 'DLMan did not take this download, so your browser continues with it.');
    }
  }

  function setupDownloadInterception() {
    browser.downloads.onCreated.addListener(async (created) => {
      const settings = currentSettings ?? await initialSettings;
      let downloadItem: BrowserDownload = created;
      if (!settings.enabled || !settings.autoIntercept || downloadItem.byExtensionId === browser.runtime.id) {
        return;
      }
      // DLMan keeps addresses and cookies, so private downloads stay private.
      if (downloadItem.incognito) return;

      if (!isTransferableUrl(downloadItem.url)) return;
      if (!shouldIntercept(downloadItem, settings.interceptPatterns)) {
        if (downloadItem.filename) return;
        downloadItem = await withFilename(downloadItem);
        if (!shouldIntercept(downloadItem, settings.interceptPatterns)) return;
      }

      // Check if site is disabled
      try {
        const hostname = new URL(downloadItem.referrer || downloadItem.url).hostname;
        const isDisabled = await disabledSitesStorage.isDisabled(hostname);
        if (isDisabled) return;
      } catch {
        return; // Unreadable site policy: leave the original alone.
      }

      const url = await requestableAddress(downloadItem.url, downloadItem.finalUrl || undefined);
      if (!url) return;

      // A cold-worker download may arrive before the WebSocket initializes.
      const client = configuredClient(settings.port);
      const isAvailable = await client.ping();

      if (!isAvailable) {
        if (settings.fallbackToBrowser) {
          console.log('[DLMan] App not running, using browser download');
          return;
        }
        notify('DLMan Not Running', 'Start DLMan to intercept downloads');
        return;
      }

      const result = await handoffBrowserDownload(downloadItem.id, browser.downloads, () =>
        submitToDesktop(client, {
          url, referrer: downloadItem.referrer || undefined, storeId: downloadItem.cookieStoreId, received: downloadItem,
        })
      );
      if (result.status === 'offered') {
        showToastInTab(1);
        const { handoff, startTime } = result;
        await awaitHandoff({ id: downloadItem.id, startTime, handoff, port: settings.port }, reportHandoff);
      } else if (result.status === 'redirected') {
        showToastInTab(1);
      } else if (result.status === 'finished') {
        // The browser was faster: do not ask to download the file again.
        if (result.handoff) await client.withdrawHandoff(result.handoff);
      } else if (result.status === 'failed') {
        notify('DLMan could not take over', 'Your original download was left in the browser.');
      }
    });
  }

  // ============================================================================
  // Stream Detection via webRequest — catches HLS / DASH / direct video URLs
  // that are loaded by the page's JS (invisible to content script).
  //
  // Confirm successful responses before reporting candidates. URL extensions
  // and response MIME types share the same ad/transport-resource classifier.
  // ============================================================================

  // --- MIME-based detection ---
  interface StreamHint { url: string; protocol: string; documentId?: string }
  const sentUrls = new Map<string, Set<string>>();
  const pendingStreamUrls = new Map<string, StreamHint[]>();
  const frameDocuments = new Map<string, string>();
  const frameKey = (tabId: number, frameId: number) => tabId + ':' + frameId;

  function notifyContentScript(tabId: number, frameId: number, item: StreamHint): void {
    const key = frameKey(tabId, frameId);
    const identity = (item.documentId || '') + ':' + item.url;
    let seen = sentUrls.get(key);
    if (!seen) { seen = new Set(); sentUrls.set(key, seen); }
    if (seen.has(identity)) return;
    seen.add(identity);
    if (seen.size > 128) seen.delete(seen.values().next().value!);
    browser.tabs.sendMessage(tabId, { type: 'stream-detected', ...item }, { frameId }).catch(() => {
      seen!.delete(identity);
      const pending = pendingStreamUrls.get(key) || [];
      if (!pending.some((entry) => entry.url === item.url && entry.documentId === item.documentId)) pending.push(item);
      pendingStreamUrls.set(key, pending.slice(-64));
    });
  }

  function setupStreamDetection(): void {
    const clearTab = (tabId: number) => {
      for (const map of [sentUrls, pendingStreamUrls, frameDocuments]) {
        for (const key of map.keys()) if (key.startsWith(tabId + ':')) map.delete(key);
      }
      forgetAutomaticMediaTab(tabId);
    };
    browser.tabs.onRemoved.addListener(clearTab);
    browser.tabs.onUpdated.addListener((tabId, info) => { if (info.status === 'loading') clearTab(tabId); });
    browser.webRequest.onHeadersReceived.addListener((details) => {
      if (details.tabId < 0 || details.frameId < 0 || (details.statusCode !== 304 && (details.statusCode < 200 || details.statusCode >= 300))) return;
      const mime = details.responseHeaders?.find((header) => header.name.toLowerCase() === 'content-type')?.value;
      const candidate = classifyMediaCandidate({ url: details.url, mime });
      if (!candidate) return;
      const documentId = (details as typeof details & { documentId?: string }).documentId;
      const report = (settings: ExtensionSettings) => {
        if (settings.enabled) notifyContentScript(details.tabId, details.frameId, { ...candidate, documentId });
      };
      // This response may be what wakes the worker, before its settings are loaded.
      if (currentSettings) report(currentSettings);
      else void initialSettings.then(report);
    }, { urls: ['<all_urls>'] }, ['responseHeaders']);
  }

  // ============================================================================
  // Download Handler — opens dialog in desktop app, NEVER auto-starts
  // ============================================================================

  /**
   * Send a toast to the active tab's content script.
   */
  function showToastInTab(count: number) {
    // Get the active tab and send a toast message
    browser.tabs.query({ active: true, currentWindow: true }).then((tabs) => {
      showToast(tabs[0]?.id, count);
    }).catch(() => {});
  }

  /** Embedded frames must not repeat the message. */
  function showToast(tabId: number | undefined, count: number) {
    if (tabId) browser.tabs.sendMessage(tabId, { type: 'show-toast', count }, { frameId: 0 }).catch(() => {});
  }

  function notify(title: string, message: string) {
    browser.notifications.create({ type: 'basic', iconUrl: 'icon/128.png', title, message });
  }

  /** What Firefox adds to the common download and tab details. */
  type BrowserDownload = Awaited<ReturnType<typeof browser.downloads.search>>[number] & { cookieStoreId?: string; finalUrl?: string };
  type SessionTab = { url?: string; incognito?: boolean; cookieStoreId?: string };
  const sessionOf = (tab?: SessionTab): BrowserSession =>
    ({ referrer: tab?.url, storeId: tab?.cookieStoreId, incognito: tab?.incognito });

  interface DownloadSource extends BrowserSession {
    url: string;
    /** The browser's own download of this address */
    received?: BrowserDownload;
  }
  /** `browser`: DLMan is not running, so the browser downloads the file. */
  type SendResult = 'sent' | 'browser' | 'failed';

  /** Whether the browser downloads the files itself, if the user allows that. */
  async function downloadInBrowser(urls: string[]): Promise<boolean> {
    if (!(currentSettings ?? await initialSettings).fallbackToBrowser) return false;
    const started = await Promise.allSettled(urls.map((url) => browser.downloads.download({ url })));
    return started.some(({ status }) => status === 'fulfilled');
  }

  async function sendWithoutDesktop(urls: string[]): Promise<SendResult> {
    if (await downloadInBrowser(urls)) return 'browser';
    notify('DLMan Not Running', 'Please start DLMan to download files');
    return 'failed';
  }

  async function handleDownload(source: DownloadSource): Promise<SendResult> {
    const client = await desktopClient();

    // Check if DLMan is available
    if (!await client.ping()) return sendWithoutDesktop([source.url]);

    const result = await submitToDesktop(client, source);
    if (result.success) return 'sent';
    notify('DLMan Error', result.error || 'Failed to send download to DLMan');
    return 'failed';
  }

  /** Send detected media; `sent` tells whether the desktop app has it. */
  async function sendMedia(
    request: MediaDownloadRequest, session: BrowserSession,
  ): Promise<{ success: boolean; sent: boolean; error?: string }> {
    const { media } = request;
    const client = await desktopClient();
    if (!await client.ping()) {
      // Fallback: the browser can download direct media itself
      const success = media.protocol === 'direct' && await downloadInBrowser([media.master_url]);
      return { success, sent: false, error: success ? undefined : 'DLMan is not running' };
    }

    let result: { success: boolean; error?: string };
    if (media.protocol === 'webpage') {
      // Webpage selections stay separate from raw direct/HLS/DASH protocols.
      if (!request.inspection_id || !request.web_media_selection) {
        return { success: false, sent: false, error: 'Select a video quality first.' };
      }
      result = await client.downloadWebMedia({ url: media.extraction_url || media.page_url,
        inspection_id: request.inspection_id, selection: request.web_media_selection });
    } else {
      // The address that the desktop requests first decides about the cookies.
      const variant = media.protocol === 'direct' && request.variant_index != null
        ? media.variants[request.variant_index] : undefined;
      const cookies = await getCookiesForUrl(variant?.url || media.master_url,
        { ...session, referrer: media.referrer || session.referrer });
      result = await client.downloadMedia({ ...request, user_agent: navigator.userAgent, media: { ...media, cookies } });
    }
    return { success: result.success, sent: result.success, error: result.error };
  }

  async function submitToDesktop(
    client: ReturnType<typeof getDlmanClient>, source: DownloadSource,
  ): Promise<ShowDialogResponse> {
    const { url } = source;
    const referrer = source.referrer || undefined;
    // Read browser cookies for this domain — enables session-authenticated downloads
    const cookies = await getCookiesForUrl(url, source);
    const user_agent = navigator.userAgent;
    const received = source.received && await withFilename(source.received);
    const filename = received && browserFilename(received);

    // Auto-detect HLS/DASH streaming URLs and route through the media pipeline
    // so the desktop app receives full media context (protocol, page title, etc.)
    const urlPath = url.split('?')[0].toLowerCase();
    const isHls = urlPath.endsWith('.m3u8') || urlPath.includes('.m3u8/');
    const isDash = urlPath.endsWith('.mpd') || urlPath.includes('.mpd/');

    if (isHls || isDash) {
      // Get page title from active tab for better filename
      let pageTitle: string | undefined;
      try {
        const tabs = await browser.tabs.query({ active: true, currentWindow: true });
        if (tabs[0]?.title) pageTitle = tabs[0].title;
      } catch { /* ignore */ }

      return client.downloadMedia({
        user_agent,
        media: {
          id: `manual-${Date.now()}`,
          page_url: referrer || '',
          page_title: pageTitle,
          master_url: url,
          protocol: isHls ? 'hls' : 'dash',
          variants: [],
          filename,
          cookies,
          referrer,
        },
        variant_index: undefined,
      });
    }

    if (received) {
      // The redirects may have ended at another origin, with its own cookies.
      const final_url = received.finalUrl && received.finalUrl !== url ? received.finalUrl : undefined;
      const final_cookies = final_url && new URL(final_url).origin !== new URL(url).origin
        ? await getCookiesForUrl(final_url, source) : undefined;
      return client.showDialog({
        url, filename, referrer, cookies, user_agent, final_url, final_cookies, is_file: true,
        size: received.totalBytes > 0 ? received.totalBytes : undefined,
      });
    }

    // Regular file — open the download dialog in the desktop app
    return client.showDialog({
      url,
      filename: extractFilename(url),
      referrer,
      cookies,
      user_agent,
    });
  }

  /**
   * Handle bulk download — sends all URLs to the desktop app's batch dialog.
   */
  async function handleBatchDownload(links: BatchLink[], session: BrowserSession): Promise<SendResult> {
    const client = await desktopClient();
    const urls = links.map(({ url }) => url);
    if (!await client.ping()) return sendWithoutDesktop(urls);

    // Each link gets its own cookies, up to what the desktop accepts at once.
    let room = 16 * 1024 * 1024;
    const items = await Promise.all(links.map(async (link) => {
      const cookies = await getCookiesForUrl(link.url, { ...session, referrer: link.referrer || session.referrer });
      return { ...link, cookies: (room -= cookies?.length ?? 0) >= 0 ? cookies : undefined };
    }));
    const result = await client.showBatchDialog({ urls, referrer: session.referrer, items, user_agent: navigator.userAgent });
    if (result.success) return 'sent';
    notify('DLMan Error', result.error || 'Failed to open batch download dialog');
    return 'failed';
  }

  async function sendLinks(tabId: number, links: BatchLink[], session: BrowserSession) {
    const result = links.length === 1 ? await handleDownload({ ...session, ...links[0] }) : await handleBatchDownload(links, session);
    if (result === 'sent') showToast(tabId, links.length);
  }

  // Every frame of a page sends its own links, but they belong in one dialog.
  const collected = new Map<number, { links: Map<string, BatchLink>; timer: ReturnType<typeof setTimeout> }>();

  function collectLinks(tabId: number, found: BatchLink[], session: BrowserSession) {
    const collection = collected.get(tabId);
    clearTimeout(collection?.timer);
    const links = collection?.links ?? new Map<string, BatchLink>();
    for (const link of found) if (!links.has(link.url)) links.set(link.url, link);
    const timer = setTimeout(() => {
      collected.delete(tabId);
      if (links.size === 0) notify('DLMan', 'No downloadable links found on this page');
      else void sendLinks(tabId, [...links.values()], session);
    }, 400);
    collected.set(tabId, { links, timer });
  }

  // ============================================================================
  // Badge Management
  // ============================================================================

  function updateBadge() {
    if (!actionApi) return; // Safety: no badge API available

    if (!currentSettings?.enabled) {
      actionApi.setBadgeText({ text: 'OFF' });
      actionApi.setBadgeBackgroundColor({ color: '#6b7280' });
      return;
    }

    switch (connectionStatus) {
      case 'connected':
        actionApi.setBadgeText({ text: '' });
        break;
      case 'connecting':
        actionApi.setBadgeText({ text: '...' });
        actionApi.setBadgeBackgroundColor({ color: '#f59e0b' });
        break;
      case 'disconnected':
        actionApi.setBadgeText({ text: '!' });
        actionApi.setBadgeBackgroundColor({ color: '#ef4444' });
        break;
    }
  }

  // ============================================================================
  // Message Handling (from popup, content scripts)
  // ============================================================================

  interface Message {
    type: string;
    url?: string;
    referrer?: string;
    links?: string[];
    media?: DetectedMedia;
    inspection_id?: string;
    request?: MediaDownloadRequest;
    document_id?: string;
    player_id?: string;
    retry?: boolean;
    eligible?: boolean;
  }

  browser.runtime.onMessage.addListener((message: unknown, sender, sendResponse) => {
    const msg = message as Message;

    switch (msg.type) {
      case 'web-media-capture-claim':
      case 'web-media-capture-active':
      case 'web-media-capture-sources':
        void handleWebMediaCaptureMessage(msg, sender).then(sendResponse).catch(() => {
          sendResponse({ active: false, success: false, error: 'Browser capture is unavailable or expired. Start again in DLMan.' });
        });
        return true;
      case 'get-status':
        (async () => {
          const settings = currentSettings ?? await initialSettings;
          const client = configuredClient(settings.port);
          const isAvailable = await client.ping();

          // Sync connection status based on actual reachability
          if (isAvailable && connectionStatus !== 'connected') {
            connectionStatus = 'connected';
            updateBadge();
          } else if (!isAvailable && connectionStatus === 'connected') {
            connectionStatus = 'disconnected';
            updateBadge();
          }

          sendResponse({
            enabled: settings.enabled,
            connected: isAvailable,
            connectionStatus: isAvailable ? 'connected' : connectionStatus,
          });
        })();
        return true;

      case 'add-download':
        (async () => {
          try {
            const client = await desktopClient();
            const isAvailable = await client.ping();

            if (!isAvailable) {
              sendResponse({ success: false, error: 'DLMan is not running' });
              return;
            }

            // Open dialog in the desktop app (never auto-start)
            const result = await submitToDesktop(client, { url: msg.url || '', referrer: msg.referrer });

            sendResponse({
              success: result.success,
              error: result.error,
            });
          } catch (error) {
            sendResponse({ success: false, error: (error as Error).message });
          }
        })();
        return true;

      case 'connect':
        (async () => {
          await connectToDlman();
          sendResponse({ connected: connectionStatus === 'connected' });
        })();
        return true;

      case 'all-links':
        // Handle links from content script — open batch dialog
        if (Array.isArray(msg.links) && sender.tab?.id) {
          const referrer = sender.url || sender.tab.url;
          collectLinks(sender.tab.id, msg.links.map((url) => ({ url, referrer })), sessionOf(sender.tab));
        }
        sendResponse({ ok: true });
        return true;

      // ==================================================================
      // Media detection & download (from content script video detector)
      // ==================================================================

      case 'content-script-ready': {
        if (sender.tab?.id != null && sender.frameId != null) {
          const key = frameKey(sender.tab.id, sender.frameId);
          const documentId = (sender as typeof sender & { documentId?: string }).documentId || '';
          const previous = frameDocuments.get(key);
          if (previous && previous !== documentId) sentUrls.delete(key);
          frameDocuments.set(key, documentId);
          const pending = pendingStreamUrls.get(key) || [];
          pendingStreamUrls.delete(key);
          for (const item of pending) {
            if (!item.documentId || !documentId || item.documentId === documentId) notifyContentScript(sender.tab.id, sender.frameId, item);
          }
          sendResponse({ ok: true, documentId });
        } else sendResponse({ ok: true });
        return true;
      }

      case 'media-discovery-ready':
      case 'media-discovery-stop':
      case 'media-discovery-player':
      case 'web-media-auto-inspect':
        void handleAutomaticMedia(msg, sender).then(sendResponse).catch((error) => {
          sendResponse({ status: 'failed', deferred: !!error?.deferred, error: error instanceof Error ? error.message : 'Video inspection is unavailable.' });
        });
        return true;

      case 'youtube-inspect':
      case 'youtube-inspection':
        (async () => {
          try {
            const client = await desktopClient();
            const result = msg.type === 'youtube-inspect'
              ? await client.inspectYoutube(msg.url || '')
              : await client.youtubeInspection(msg.inspection_id || '');
            sendResponse(result);
          } catch (error) {
            sendResponse({ status: 'failed', error: error instanceof Error ? error.message : 'DLMan is unavailable.' });
          }
        })();
        return true;

      case 'youtube-verification-request':
      case 'youtube-verification-details':
      case 'youtube-verification-approve':
      case 'youtube-verification-cancel':
        void handleYoutubeVerificationMessage(msg, sender).then(sendResponse).catch(() => {
          sendResponse({ success: false, error: 'Could not share the YouTube session. Keep the original video tab open, complete verification, and retry. If this request expired, start again in DLMan.' });
        });
        return true;

      case 'media-detected':
        // Content script detected media on a page — log it
        if (msg.media) {
          console.log(
            '[DLMan] Media detected:',
            msg.media.protocol,
            msg.media.variants?.length ?? 0,
            'variants',
          );
        }
        sendResponse({ success: true });
        return true;

      case 'media-download':
        // Content script requests downloading detected media
        (async () => {
          if (!msg.request) {
            sendResponse({ success: false, error: 'No download request provided' });
            return;
          }
          try {
            sendResponse(await sendMedia(msg.request, sessionOf(sender.tab)));
          } catch (error) {
            sendResponse({ success: false, error: (error as Error).message });
          }
        })();
        return true;

      default:
        return true;
    }
  });

  // Register synchronously so a download that wakes the MV3 worker is not
  // missed while the menus and the desktop connection are being initialized.
  const initialSettings = settingsStorage.get();
  trackFormDownloads();
  setupDownloadInterception();
  setupStreamDetection();
  setupAlarmListener();
  void resumeHandoffs(reportHandoff);
  init();
});
