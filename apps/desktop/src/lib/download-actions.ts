// Actions on downloads and queues. The backend goes first and the lists follow
// only when it succeeded, so the screen never shows something that did not happen.

import { invoke } from '@tauri-apps/api/core';
import i18n from '@/i18n';
import { requestSync, syncFromBackend } from '@/lib/backend-sync';
import { toast } from '@/lib/toast';
import { useDownloadStore } from '@/stores/downloads';
import { DEFAULT_QUEUE_ID, useQueueStore } from '@/stores/queues';

const isTauri = () => typeof window !== 'undefined' && window.__TAURI_INTERNALS__ !== undefined;

/** The backend has no such download, so nothing is left to delete there. */
const isMissing = (err: unknown) => String(err).startsWith('Download not found');

async function deleteDownload(id: string, deleteFile: boolean): Promise<void> {
  if (isTauri()) {
    try {
      await invoke('delete_download', { id, delete_file: deleteFile });
    } catch (err) {
      if (!isMissing(err)) throw err;
    }
  }
  useDownloadStore.getState().removeDownload(id);
}

/** Delete one download and tell the user how it went. */
export async function deleteDownloadWithToast(id: string, deleteFile: boolean): Promise<void> {
  try {
    await deleteDownload(id, deleteFile);
    toast.success(i18n.t(deleteFile ? 'toasts.downloadRemovedWithFile' : 'toasts.downloadRemoved'));
  } catch (err) {
    console.error('Failed to delete download:', err);
    toast.error(i18n.t('toasts.removeFailed'));
  }
}

/** Delete several downloads one after another; failed ones stay in the list. */
export async function deleteDownloads(
  ids: string[],
  deleteFile: (id: string) => boolean = () => false
): Promise<{ removed: number; files: number; failed: number }> {
  const result = { removed: 0, files: 0, failed: 0 };
  for (const id of ids) {
    const withFile = deleteFile(id);
    try {
      await deleteDownload(id, withFile);
      result.removed += 1;
      if (withFile) result.files += 1;
    } catch (err) {
      console.error(`Failed to delete download ${id}:`, err);
      result.failed += 1;
    }
  }
  if (result.failed > 0) toast.error(i18n.t('toasts.removeFailedN', { n: result.failed }));
  return result;
}

/** Move downloads to another queue, which also applies that queue's limits to them. */
export async function moveDownloadsToQueue(ids: string[], queueId: string): Promise<void> {
  const { downloads, moveToQueue } = useDownloadStore.getState();
  const moving = ids.filter((id) => downloads.has(id) && downloads.get(id)?.queue_id !== queueId);
  if (moving.length === 0) return;
  try {
    if (isTauri()) await invoke('move_downloads', { ids: moving, queue_id: queueId });
  } catch (err) {
    console.error('Failed to move downloads:', err);
    // One that cannot be moved does not keep the others back: see which did move.
    await syncFromBackend().catch(console.error);
    const rows = useDownloadStore.getState().downloads;
    const failed = moving.filter((id) => rows.get(id)?.queue_id !== queueId);
    toast.error(
      failed.length > 0 && failed.length < moving.length
        ? i18n.t('toasts.moveToQueueFailedN', { n: failed.length })
        : i18n.t('toasts.moveToQueueFailed')
    );
    return;
  }
  moveToQueue(moving, queueId);
  toast.success(
    moving.length === 1
      ? i18n.t('toasts.movedToQueue')
      : i18n.t('toasts.movedToQueueN', { n: moving.length })
  );
}

/** Stop a download for good. Rejects if the backend could not. */
export async function cancelDownload(id: string): Promise<void> {
  if (isTauri()) {
    // The backend reports the new status itself; a transfer that finished
    // just before stays completed.
    await invoke('cancel_download', { id });
  } else {
    useDownloadStore.getState().updateStatus(id, 'cancelled', null);
  }
}

/**
 * Start several downloads, as many at a time as the limits allow; the others
 * wait in line. The backend reports the new status of each.
 */
export async function resumeDownloads(ids: string[]): Promise<void> {
  if (ids.length === 0) return;
  try {
    if (isTauri()) await invoke('resume_downloads', { ids });
    else ids.forEach((id) => useDownloadStore.getState().updateStatus(id, 'downloading', null));
    toast.success(i18n.t('toasts.resumedN', { n: ids.length }));
  } catch (err) {
    console.error('Failed to resume downloads:', err);
    toast.error(i18n.t('toasts.resumeSomeFailed'));
  }
}

/** Start the waiting downloads of a queue. */
export async function startQueue(id: string, name: string): Promise<void> {
  try {
    await invoke('start_queue', { id });
    toast.success(i18n.t('toasts.queueStarted', { name }));
  } catch (err) {
    console.error('Failed to start queue:', err);
    toast.error(i18n.t('toasts.queueStartFailed'));
  }
}

/** Pause the running downloads of a queue. */
export async function pauseQueue(id: string, name: string): Promise<void> {
  try {
    await invoke('stop_queue', { id });
    toast.success(i18n.t('toasts.queueStopped', { name }));
  } catch (err) {
    console.error('Failed to stop queue:', err);
    toast.error(i18n.t('toasts.queueStopFailed'));
  }
}

/** Delete a queue; its downloads move to the default queue. */
export async function deleteQueue(id: string): Promise<boolean> {
  if (id === DEFAULT_QUEUE_ID) return false;
  try {
    if (isTauri()) await invoke('delete_queue', { id });
  } catch (err) {
    console.error('Failed to delete queue:', err);
    toast.error(i18n.t('toasts.queueDeleteFailed', { error: String(err) }));
    // Some of its downloads may have been moved before the failure.
    requestSync();
    return false;
  }
  const downloads = useDownloadStore.getState();
  for (const download of downloads.downloads.values()) {
    if (download.queue_id === id) downloads.updateDownload(download.id, { queue_id: DEFAULT_QUEUE_ID });
  }
  useQueueStore.getState().removeQueue(id);
  return true;
}
