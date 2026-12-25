import { createYoutubeDialogQueue, type YoutubeSelection } from "../../../../shared/youtube.mjs";
import type { WebMediaSelection, WebMediaQualityHint } from "../../../../shared/web-media.mjs";
// Tauri event listener setup

import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import i18n from "@/i18n";
import { useDownloadRefresh, type RefreshSession } from "@/stores/download-refresh";
import { useDownloadStore } from "@/stores/downloads";
import { useQueueStore } from "@/stores/queues";
import { useUIStore } from "@/stores/ui";
import { useCredentialsStore } from "@/stores/credentials";
import type { CoreEvent } from "@/types";
import {
  dismissHandoff,
  forgetEarlierHandoffs,
  handoffAdded,
  handoffReceived,
  handoffRejected,
  showHandoff,
  withdrawHandoff,
} from "./browser-handoff";
import { showMainWindow } from "./system-tray";
import { toast } from "./toast";
import {
  notifyDownloadComplete,
  notifyDownloadFailed,
  notifyQueueComplete,
  notifyQueueStarted,
} from "./notifications";

// Check if we're running in Tauri context
const isTauri = () => typeof window !== 'undefined' && window.__TAURI_INTERNALS__ !== undefined;

// Update app dock/taskbar badge with active download count
async function updateAppBadge() {
  if (!isTauri()) return;
  
  try {
    const downloads = useDownloadStore.getState().downloads;
    const activeCount = Array.from(downloads.values()).filter(
      d => d.status === 'downloading'
    ).length;
    
    const window = getCurrentWindow();
    if (activeCount > 0) {
      await window.setBadgeCount(activeCount);
    } else {
      await window.setBadgeCount(undefined);
    }
  } catch (e) {
    // Badge API might not be available on all platforms
    console.debug('Badge update failed:', e);
  }
}

// Store for drag-drop URLs to pass to dialog
let pendingDropUrls: string[] = [];
// Store for clipboard URLs to pass to dialog
let pendingClipboardUrls: string[] = [];
// Store for cookies passed from browser extension
let pendingCookies: string | undefined = undefined;
let pendingSourcePage: string | undefined = undefined;

/** What the browser knows about a link it hands over, besides its cookies and page. */
export interface BrowserIntake {
  /** Where the browser's redirects ended. */
  finalUrl?: string;
  userAgent?: string;
  /** The browser has already received this address as a file. */
  isFile: boolean;
  filename?: string;
  size?: number;
}
let pendingIntake: BrowserIntake | undefined = undefined;

export function getPendingIntake(): BrowserIntake | undefined {
  const intake = pendingIntake;
  pendingIntake = undefined;
  return intake;
}

/** The browser's context of one link in a batch, only for requests to that link. */
export interface BatchLink {
  url: string;
  cookies?: string | null;
  referrer?: string | null;
}
let pendingBatch: { links: BatchLink[]; userAgent?: string } | undefined = undefined;

export function getPendingBatch() {
  const batch = pendingBatch;
  pendingBatch = undefined;
  return batch;
}

/** The browser's context belongs only to the links it was delivered with. */
function clearPendingContext() {
  pendingCookies = undefined;
  pendingSourcePage = undefined;
  pendingMediaMeta = undefined;
  pendingIntake = undefined;
  pendingBatch = undefined;
}

export function getPendingSourcePage(): string | undefined {
  const source = pendingSourcePage;
  pendingSourcePage = undefined;
  return source;
}
// Store for media metadata from browser extension (HLS/DASH streaming)
let pendingMediaMeta: {
  media_quality?: WebMediaQualityHint;
  web_media_selection?: WebMediaSelection;
  protocol: string;
  master_url: string;
  page_title?: string;
  variant_index?: number;
  youtube_selection?: YoutubeSelection;
  inspection_id?: string;
  referrer?: string;
} | undefined = undefined;

export function getPendingDropUrls(): string[] {
  const urls = [...pendingDropUrls];
  pendingDropUrls = [];
  return urls;
}

export function setPendingDropUrls(urls: string[]) {
  clearPendingContext();
  pendingDropUrls = urls;
}

export function getPendingClipboardUrls(): string[] {
  const urls = [...pendingClipboardUrls];
  pendingClipboardUrls = [];
  return urls;
}

export function setPendingClipboardUrls(urls: string[]) {
  clearPendingContext();
  pendingClipboardUrls = urls;
}

export function getPendingCookies(): string | undefined {
  const cookies = pendingCookies;
  pendingCookies = undefined;
  return cookies;
}


export function getPendingMediaMeta() {
  const meta = pendingMediaMeta;
  pendingMediaMeta = undefined;
  return meta;
}

export function setupEventListeners(): () => void {
  // Track cleanup state - if true, any newly resolved listeners should immediately unsubscribe
  let isCleanedUp = false;
  const unlisten: Array<() => void> = [];

  // Helper to register a listener that respects cleanup state
  const registerListener = (promise: Promise<() => void>) => {
    promise.then((fn) => {
      if (isCleanedUp) {
        // Already cleaned up - immediately unsubscribe
        fn();
      } else {
        unlisten.push(fn);
      }
    }).catch(console.error);
  };

  // Don't set up listeners if not in Tauri context
  if (!isTauri()) {
    console.warn("Not running in Tauri context, skipping event listeners");
    return () => {};
  }

  // First, so that it cannot cancel an offer the listeners below receive.
  forgetEarlierHandoffs();

  // A browser download captured for an existing entry. Its dialog may close
  // because the address was used, or because the user wants an ordinary
  // download instead, which arrives as a dialog event of its own.
  type BrowserDetails = { final_url?: string; filename?: string; user_agent?: string; size?: number; is_file?: boolean };
  type RefreshOffer = { id: string; url: string; downloadId: string; browser?: BrowserDetails };
  let refreshOffer: RefreshOffer | undefined;
  registerListener(listen<RefreshSession & { handoff_id?: string; browser?: BrowserDetails }>("download-refresh-candidate", event => {
    if (isCleanedUp) return;
    const { handoff_id: id, browser, ...offered } = event.payload;
    useDownloadRefresh.getState().offer(offered);
    if (!id) return;
    const { session, download, busy } = useDownloadRefresh.getState();
    const shown = session?.candidate?.candidate_id === offered.candidate?.candidate_id;
    const opening = !session && busy && download?.id === offered.download_id;
    if (offered.candidate && (shown || opening)) {
      handoffReceived(id);
      refreshOffer = { id, url: offered.candidate.display_url, downloadId: offered.download_id, browser };
    } else {
      // The only answer, so that the backend offers an ordinary dialog instead.
      handoffRejected(id);
    }
  }));
  unlisten.push(useDownloadRefresh.subscribe((state, previous) => {
    const offer = refreshOffer;
    if (!offer || state.download || !previous.download) return;
    if (!previous.busy) {
      refreshOffer = undefined;
      handoffRejected(offer.id);
      return;
    }
    setTimeout(() => {
      if (refreshOffer !== offer) return;
      refreshOffer = undefined;
      // The backend checks that the existing download really uses the address.
      handoffAdded(offer.id, offer.downloadId, false);
    }, 1000);
  }));
  const releasedOffer = (url: string): RefreshOffer | undefined => {
    const offer = refreshOffer;
    if (!offer) return undefined;
    const address = new URL(url);
    address.search = address.hash = '';
    if (address.href !== offer.url) return undefined;
    refreshOffer = undefined;
    return offer;
  };

  // Listen for download progress
  registerListener(listen<CoreEvent>("download-progress", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "DownloadProgress") {
      useDownloadStore.getState().updateProgress(
        data.payload.id,
        data.payload.downloaded,
        data.payload.total ?? null,
        data.payload.speed,
        data.payload.eta
      );
    }
  }));

  // Listen for core errors
  registerListener(listen<CoreEvent>("core-error", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "Error") {
      useUIStore.getState().addConsoleLog({
        level: "error",
        message: data.payload.context
          ? `${data.payload.message} (${data.payload.context})`
          : data.payload.message,
        data: data.payload.context ? { context: data.payload.context } : undefined,
      });
    }
  }));

  // Listen for backend logs (Rust tracing)
  registerListener(listen<{
    level: "info" | "warn" | "error" | "debug";
    message: string;
    target?: string;
    module?: string | null;
    file?: string | null;
    line?: number | null;
    fields?: Record<string, unknown>;
  }>("backend-log", (event) => {
    if (isCleanedUp) return;
    const p = event.payload;
    useUIStore.getState().addConsoleLog({
      level: p.level,
      message: p.target ? `[${p.target}] ${p.message}` : p.message,
      data: {
        module: p.module,
        file: p.file,
        line: p.line,
        fields: p.fields,
      },
    });
  }));

  // Listen for segment progress
  registerListener(listen<CoreEvent>("segment-progress", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "SegmentProgress") {
      useDownloadStore.getState().updateSegmentProgress(
        data.payload.downloadId,
        data.payload.segmentIndex,
        data.payload.downloaded
      );
    }
  }));

  // Listen for status changes
  registerListener(listen<CoreEvent>("download-status", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "DownloadStatusChanged") {
      useDownloadStore.getState().updateStatus(
        data.payload.id,
        data.payload.status,
        data.payload.error
      );
      
      // Update app badge when download status changes
      updateAppBadge();
      
      // Show toast notification for completed/failed downloads
      if (data.payload.status === "completed") {
        const download = useDownloadStore.getState().downloads.get(data.payload.id);
        const filename = download?.filename || i18n.t('toasts.unknownFile');
        toast.success(i18n.t('toasts.downloadCompletedNamed', { filename }));
        // Also send OS notification if app not focused
        if (document.hidden && download) {
          notifyDownloadComplete(filename, download.destination);
        }
      } else if (data.payload.status === "failed" && data.payload.error) {
        const download = useDownloadStore.getState().downloads.get(data.payload.id);
        const filename = download?.filename || i18n.t('toasts.unknownFile');
        toast.error(i18n.t('toasts.downloadFailedNamed', { filename }), {
          description: data.payload.error,
        });
        // Also send OS notification if app not focused
        if (document.hidden) {
          notifyDownloadFailed(filename, data.payload.error);
        }
      }

      // The last download of a queue may also fail. Cancelling one by hand does
      // not trigger the queue's action, which could shut down the computer.
      if (data.payload.status === "completed" || data.payload.status === "failed") {
        const download = useDownloadStore.getState().downloads.get(data.payload.id);
        if (download) checkQueueCompletion(download.queue_id);
      }
    }
  }));

  // Listen for new downloads
  registerListener(listen<CoreEvent>("download-added", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "DownloadAdded") {
      useDownloadStore.getState().addDownload(data.payload.download);
    }
  }));

  // Listen for updated downloads
  registerListener(listen<CoreEvent>("download-updated", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "DownloadUpdated") {
      useDownloadStore.getState().updateDownload(data.payload.download.id, data.payload.download);
    }
  }));

  // Listen for removed downloads
  registerListener(listen<CoreEvent>("download-removed", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "DownloadRemoved") {
      useDownloadStore.getState().removeDownload(data.payload.id);
    }
  }));

  // Listen for queue started events (scheduled starts)
  registerListener(listen<CoreEvent>("queue-started", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "QueueStarted") {
      const queues = useQueueStore.getState().queues;
      const queue = queues.get(data.payload.id);
      if (queue) {
        toast.info(i18n.t('toasts.queueStarted', { name: queue.name }));
        // Send OS notification
        notifyQueueStarted(queue.name);
      }
    }
  }));

  // Listen for queue completed events
  registerListener(listen<CoreEvent>("queue-completed", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "QueueCompleted") {
      const queues = useQueueStore.getState().queues;
      const queue = queues.get(data.payload.id);
      if (queue) {
        toast.success(i18n.t('toasts.queueStopped', { name: queue.name }));
        // Send OS notification if app not focused
        if (document.hidden) {
          notifyQueueComplete(queue.name);
        }
      }
    }
  }));

  // Listen for credential required events (401/403 from server)
  registerListener(listen<CoreEvent>("credential-required", (event) => {
    if (isCleanedUp) return;
    const data = event.payload;
    if (data.type === "CredentialRequired") {
      toast.info(i18n.t('toasts.authRequiredFor', { domain: data.payload.domain }), {
        description: i18n.t('toasts.authRequiredDesc'),
      });
      // Set the pending request to open the credential prompt dialog
      useCredentialsStore.getState().setPendingRequest(data.payload);
    }
  }));

  // Note: there is intentionally no `tauri://drop` listener. The window is
  // configured with `dragDropEnabled: false`, so the webview handles drops via
  // native HTML5 DnD (see DropZoneOverlay + lib/url-intake). A Tauri file-drop
  // listener here would never fire and only invite confusion.

  // Listen for show-new-download-dialog event (from deep links / extension)
  // Payload can be a plain URL string (legacy) or structured object with url, referrer, filename, cookies
  // For HLS/DASH media, also includes media_protocol, media_master_url, etc.
  type DownloadDialogPayload = string | { url: string; handoff_id?: string; final_url?: string; user_agent?: string; size?: number; is_file?: boolean; referrer?: string; filename?: string; cookies?: string; media_protocol?: string; media_master_url?: string; media_page_title?: string; variant_index?: number; youtube_selection?: YoutubeSelection; web_media_selection?: WebMediaSelection; media_quality?: WebMediaQualityHint; inspection_id?: string };
  const setPendingDownload = (payload: DownloadDialogPayload) => {
    // Parse payload - can be string (URL) or structured object
    if (typeof payload === 'string') {
      // Legacy: plain URL string
      setPendingClipboardUrls([payload]);
      return;
    }
    // Structured payload from browser extension
    setPendingClipboardUrls([payload.url]);
    pendingCookies = payload.cookies || undefined;
    pendingSourcePage = payload.referrer || undefined;
    pendingIntake = {
      finalUrl: payload.final_url || undefined,
      userAgent: payload.user_agent || undefined,
      isFile: !!payload.is_file,
      // Without a file from the browser this is only a guess from the page's title.
      ...(payload.is_file ? { filename: payload.filename || undefined, size: payload.size || undefined } : {}),
    };
    // Store media metadata if this is an HLS/DASH stream
    if (payload.media_protocol && payload.media_protocol !== 'direct') {
      pendingMediaMeta = {
        protocol: payload.media_protocol,
        master_url: payload.media_master_url || payload.url,
        page_title: payload.media_page_title,
        variant_index: payload.variant_index,
        youtube_selection: payload.youtube_selection,
        web_media_selection: payload.web_media_selection,
        media_quality: payload.media_quality,
        inspection_id: payload.inspection_id,
        referrer: payload.referrer || undefined,
      };
    }
  };

  type BatchDialogPayload = { handoff_id?: string; items: BatchLink[]; user_agent?: string };
  type DialogOffer = { handoffId?: string; count: number; prepare: () => void };
  const withdrawn = new Set<string>();
  let presenting = false;
  const presentDialog = (offer: DialogOffer) => {
    if (isCleanedUp) return;
    if (offer.handoffId && withdrawn.delete(offer.handoffId)) {
      dialogs.closed(); // Continue with the next one.
      return;
    }
    offer.prepare();
    showHandoff(offer.handoffId);
    presenting = true;
    useUIStore.getState().routeUrlIntake(offer.count);
    presenting = false;
    // Also activate queued dialogs when each one is actually presented.
    void showMainWindow();
  };
  // Links from outside wait for the open dialog: replacing its link would lose
  // that download. Only the user's own drop or paste refills an open dialog.
  const dialogOpen = ({ showNewDownloadDialog, showBatchImportDialog } = useUIStore.getState()) =>
    showNewDownloadDialog || showBatchImportDialog;
  const dialogs = createYoutubeDialogQueue<DialogOffer>(presentDialog, () => dialogOpen());
  unlisten.push(() => dialogs.destroy());
  unlisten.push(useUIStore.subscribe((state, previous) => {
    if (presenting || !dialogOpen(previous)) return;
    if (!dialogOpen(state) || state.urlIntakeNonce !== previous.urlIntakeNonce) dismissHandoff();
    if (!dialogOpen(state)) dialogs.closed();
  }));
  const offerDialog = (offer: DialogOffer) => {
    if (offer.handoffId) handoffReceived(offer.handoffId);
    if (dialogOpen()) toast.info(i18n.t('newDownload.browserWaiting'));
    dialogs.offer(offer);
  };
  registerListener(listen<{ id: string }>("browser-handoff-withdraw", (event) => {
    if (isCleanedUp) return;
    const { id } = event.payload;
    if (withdrawHandoff(id)) {
      const ui = useUIStore.getState();
      ui.setShowNewDownloadDialog(false);
      ui.setShowBatchImportDialog(false);
    } else {
      withdrawn.add(id);
    }
  }));
  const openNewDownload = (payload: DownloadDialogPayload | null) => {
    const url = typeof payload === 'string' ? payload : payload?.url;
    if (!payload || !url) {
      if (!dialogOpen()) useUIStore.getState().routeUrlIntake(1);
      void showMainWindow();
      return;
    }
    if (typeof payload === 'string') {
      offerDialog({ count: 1, prepare: () => setPendingDownload(payload) });
      return;
    }
    // The refresh dialog releases an address without the browser's other details.
    const released = payload.handoff_id ? undefined : releasedOffer(url);
    offerDialog({ handoffId: payload.handoff_id ?? released?.id, count: 1,
      prepare: () => setPendingDownload({ ...released?.browser, ...payload }) });
  };
  // A link that starts the app comes before this page listens. The backend keeps
  // it until asked, and what arrives as an event meanwhile is in both places.
  let received: (string | null)[] | null = [];
  const newDownloads = listen<DownloadDialogPayload | null>("show-new-download-dialog", (event) => {
    if (isCleanedUp) return;
    if (event.payload === null || typeof event.payload === 'string') received?.push(event.payload);
    openNewDownload(event.payload);
  });
  registerListener(newDownloads);
  void newDownloads.then(async () => {
    if (isCleanedUp) return;
    const links = await invoke<(string | null)[]>("take_pending_dialogs");
    const shown = received ?? [];
    received = null;
    for (const link of links ?? []) {
      const index = shown.indexOf(link);
      if (index >= 0) shown.splice(index, 1);
      else openNewDownload(link);
    }
  }).catch(console.error);

  // Listen for show-batch-download-dialog event (from extension bulk download)
  registerListener(listen<BatchDialogPayload>(
    "show-batch-download-dialog",
    (event) => {
      if (isCleanedUp) return;
      const { handoff_id: handoffId, items, user_agent: userAgent } = event.payload;
      if (!items?.length) return;
      offerDialog({ handoffId, count: items.length, prepare: () => {
        setPendingDropUrls(items.map((item) => item.url));
        pendingBatch = { links: items, userAgent: userAgent || undefined };
      } });
    }
  ));

  // Cleanup function - marks as cleaned up and unsubscribes all already-resolved listeners
  return () => {
    isCleanedUp = true;
    unlisten.forEach((fn) => fn());
  };
}

/**
 * Check if all downloads in a queue are complete and execute post-action if so
 */
async function checkQueueCompletion(queueId: string) {
  const downloadStore = useDownloadStore.getState();
  const queueStore = useQueueStore.getState();
  const downloads = Array.from(downloadStore.downloads.values());
  const queueDownloads = downloads.filter((d) => d.queue_id === queueId);
  
  // Check if there are any downloads that may still run
  const pendingDownloads = queueDownloads.filter(
    (d) => !['completed', 'failed', 'cancelled'].includes(d.status)
  );
  
  if (pendingDownloads.length > 0 || queueDownloads.length === 0) {
    return; // Still have pending downloads or no downloads in queue
  }
  
  // All downloads complete/failed - check for post-action
  const queue = queueStore.queues.get(queueId);
  if (!queue) return;
  
  const postAction = queue.post_action;
  if (!postAction || postAction === 'none') return;
  
  // Notify about queue completion
  notifyQueueComplete(queue.name);
  
  // Execute the post-action
  try {
    // The backend runs the queue's saved action, and only once it is finished.
    if (typeof postAction === 'object' && 'run_command' in postAction) {
      await invoke('execute_post_action', { queue_id: queueId });
      toast.info(i18n.t('toasts.executedCommand', { name: queue.name }));
    } else if (postAction !== 'notify') {
      // Sleep, shutdown, hibernate
      toast.info(i18n.t('toasts.executingAction', { action: postAction }), { duration: 5000 });
      await invoke('execute_post_action', { queue_id: queueId });
    }
  } catch (err) {
    console.error('Failed to execute post-action:', err);
    toast.error(i18n.t('toasts.executeActionFailed', { action: postAction, error: String(err) }));
  }
}
