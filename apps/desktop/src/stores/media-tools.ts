/**
 * Media tools (yt-dlp, FFmpeg, Deno) are downloaded once, on request, instead of
 * shipping in the installer. The backend owns the pinned URLs and checksums;
 * this store only asks for the install and mirrors its progress.
 */
import { create } from 'zustand';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

export interface MediaToolsStatus {
  supported: boolean;
  ready: boolean;
  bundled: boolean;
  installing: boolean;
  download_size: number;
}

export interface MediaToolsProgress {
  tool: string;
  phase: 'download' | 'extract' | 'done';
  downloaded: number;
  total: number;
}

interface MediaToolsStore {
  status: MediaToolsStatus | null;
  progress: MediaToolsProgress | null;
  error: string | null;
  refresh: () => Promise<MediaToolsStatus | null>;
  install: () => Promise<boolean>;
  cancel: () => Promise<void>;
  remove: () => Promise<void>;
}

const message = (error: unknown) => (error instanceof Error ? error.message : String(error));
let installing: Promise<boolean> | null = null;

/** Backend errors for missing tools start with this text. */
export const MEDIA_TOOLS_MISSING = 'Media tools are not installed.';

export const isMediaToolsMissing = (error: unknown) => message(error).includes(MEDIA_TOOLS_MISSING);

export const useMediaToolsStore = create<MediaToolsStore>()((set, get) => ({
  status: null,
  progress: null,
  error: null,
  refresh: async () => {
    try {
      const status = await invoke<MediaToolsStatus>('media_tools_status');
      set({ status });
      return status;
    } catch (error) {
      set({ error: message(error) });
      return null;
    }
  },
  install: () => {
    if (installing) return installing;
    set({ error: null, progress: null, status: get().status && { ...get().status!, installing: true } });
    installing = (async () => {
      const unlisten = await listen<MediaToolsProgress>('media-tools-progress', (event) => {
        set({ progress: event.payload });
      });
      try {
        const status = await invoke<MediaToolsStatus>('install_media_tools');
        set({ status, progress: null });
        return status.ready;
      } catch (error) {
        set({ error: message(error), progress: null });
        await get().refresh();
        return false;
      } finally {
        unlisten();
        installing = null;
      }
    })();
    return installing;
  },
  cancel: async () => {
    await invoke('cancel_media_tools_install');
  },
  remove: async () => {
    try {
      const status = await invoke<MediaToolsStatus>('remove_media_tools');
      set({ status, error: null });
    } catch (error) {
      set({ error: message(error) });
    }
  },
}));
