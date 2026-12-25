// Export and import of the download list, shared by the toolbar and the native menu.

import { invoke } from '@tauri-apps/api/core';
import { open, save } from '@tauri-apps/plugin-dialog';
import { readTextFile, writeTextFile } from '@tauri-apps/plugin-fs';
import i18n from '@/i18n';
import { toast } from '@/lib/toast';
import { useDownloadStore } from '@/stores/downloads';
import { DEFAULT_QUEUE_ID, selectQueuesArray, useQueueStore } from '@/stores/queues';

/** One entry of an exported download list (fields are untrusted). */
interface ImportedDownload {
  url?: unknown;
  filename?: unknown;
  destination?: string;
  status?: string;
  queue_id?: string;
}

const isTauri = () => typeof window !== 'undefined' && window.__TAURI_INTERNALS__ !== undefined;

/** Save every download, whatever the list is filtered by: an export is a backup. */
export async function exportDownloads(): Promise<void> {
  if (!isTauri()) {
    toast.error(i18n.t('toasts.exportDesktopOnly'));
    return;
  }

  try {
    const filePath = await save({
      filters: [{ name: 'JSON', extensions: ['json'] }],
      defaultPath: 'dlman-export.json',
    });
    if (!filePath) return;

    const exportData = {
      version: '1.0',
      exportedAt: new Date().toISOString(),
      downloads: Array.from(useDownloadStore.getState().downloads.values(), (d) => ({
        url: d.url,
        filename: d.filename,
        destination: d.destination,
        status: d.status,
        size: d.size,
        queue_id: d.queue_id,
      })),
      queues: selectQueuesArray(useQueueStore.getState()),
    };

    await writeTextFile(filePath, JSON.stringify(exportData, null, 2));
    toast.success(i18n.t('toasts.dataExported'));
  } catch (error) {
    console.error('Failed to export data:', error);
    toast.error(i18n.t('toasts.exportFailed'));
  }
}

/** Add the unfinished downloads of an exported list. */
export async function importDownloads(): Promise<void> {
  if (!isTauri()) {
    toast.error(i18n.t('toasts.importDesktopOnly'));
    return;
  }

  try {
    const filePath = await open({
      filters: [{ name: 'JSON', extensions: ['json'] }],
      multiple: false,
    });
    if (!filePath) return;

    const importData = JSON.parse(await readTextFile(filePath));
    if (!importData.version || !Array.isArray(importData.downloads)) {
      toast.error(i18n.t('toasts.invalidExportFormat'));
      return;
    }

    // Finished entries are history, not work. The rest arrive queued in
    // their original queue when it exists here, or the default queue.
    const knownQueues = useQueueStore.getState().queues;
    let added = 0;
    let skipped = 0;
    for (const dl of importData.downloads as ImportedDownload[]) {
      if (dl.status === 'completed' || dl.status === 'deleted' || typeof dl.url !== 'string') {
        skipped += 1;
        continue;
      }
      try {
        await invoke('add_download', {
          url: dl.url,
          destination: dl.destination,
          queue_id: dl.queue_id && knownQueues.has(dl.queue_id) ? dl.queue_id : DEFAULT_QUEUE_ID,
          // The file may have changed since the export, so its size is not trusted.
          probed_info: typeof dl.filename === 'string' ? { filename: dl.filename } : null,
          start_later: true,
        });
        added += 1;
      } catch (err) {
        console.error('Failed to import download:', err);
        skipped += 1;
      }
    }

    toast.success(i18n.t('toasts.importedSummary', { n: added, skipped }));
  } catch (error) {
    console.error('Failed to import data:', error);
    toast.error(i18n.t('toasts.importFailed'));
  }
}
