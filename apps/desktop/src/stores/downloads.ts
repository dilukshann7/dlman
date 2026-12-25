import { create } from "zustand";
import { persist, type PersistStorage } from "zustand/middleware";
import type { Download, DownloadStatus } from "@/types";

export interface DownloadWithProgress extends Download {
  speed?: number;
  eta?: number | null;
}

type DownloadRows = Map<string, DownloadWithProgress>;

/** Edits the rows in place; returns whether anything changed. */
type RowChange = (rows: DownloadRows) => boolean;

/** Transfer figures received since the last store update. */
interface PendingProgress {
  progress?: { downloaded: number; total: number | null; speed: number; eta: number | null };
  segments: Map<number, number>;
}

/** How often transfer figures reach the screen. */
const PROGRESS_INTERVAL_MS = 250;

interface DownloadState {
  // State
  downloads: DownloadRows;
  /** Whether the list was read from the backend yet. */
  loaded: boolean;
  selectedIds: Set<string>;
  lastSelectedId: string | null;
  focusedId: string | null; // Currently focused download for keyboard navigation
  filter: DownloadFilter;
  searchQuery: string;
  sortBy: SortField;
  sortOrder: "asc" | "desc";

  // Actions
  addDownload: (download: Download) => void;
  removeDownload: (id: string) => void;
  updateDownload: (id: string, updates: Partial<Download>) => void;
  updateProgress: (
    id: string,
    downloaded: number,
    total: number | null,
    speed: number,
    eta: number | null
  ) => void;
  updateSegmentProgress: (
    id: string,
    segmentIndex: number,
    downloaded: number
  ) => void;
  /** Show the collected transfer figures now instead of at the next interval. */
  flushProgress: () => void;
  updateStatus: (
    id: string,
    status: DownloadStatus,
    error: string | null
  ) => void;
  setSelected: (ids: string[]) => void;
  toggleSelected: (id: string, shiftKey?: boolean) => void;
  selectRange: (fromId: string, toId: string) => void;
  selectAll: (ids?: string[]) => void;
  clearSelection: () => void;
  setFocusedId: (id: string | null) => void;
  setFilter: (filter: DownloadFilter) => void;
  setSearchQuery: (query: string) => void;
  setSortBy: (field: SortField) => void;
  setSortOrder: (order: "asc" | "desc") => void;
  moveToQueue: (ids: string[], queue_id: string) => void;
  /** Replace the list with the backend's, which is the source of truth. */
  reconcile: (load: () => Promise<Download[]>) => Promise<void>;
  clearAllDownloads: () => void;
}

export type DownloadFilter =
  | "all"
  | "active"
  | "completed"
  | "failed"
  | "queued"
  | "paused";

export type SortField = "name" | "size" | "progress" | "date" | "status";

function withProgress(
  row: DownloadWithProgress,
  { progress, segments }: PendingProgress
): DownloadWithProgress {
  // A finished download is final: a late event must not move it back.
  if (row.status === "completed") return row;
  let next = row;

  if (progress) {
    const active = row.status === "downloading";
    // Update size from total if we got a value and don't have one yet (or it's different)
    const size = progress.total ?? row.size;
    const speed = active ? progress.speed : row.speed;
    const eta = active ? progress.eta : row.eta;
    if (
      progress.downloaded !== row.downloaded ||
      size !== row.size ||
      speed !== row.speed ||
      eta !== row.eta
    ) {
      next = { ...row, downloaded: progress.downloaded, size, speed, eta };
    }
  }

  let updated: Download["segments"] | null = null;
  for (const [index, downloaded] of segments) {
    const position = row.segments.findIndex((segment) => segment.index === index);
    if (position < 0) continue;
    const segment = row.segments[position];
    const unknownSize = segment.end > Number.MAX_SAFE_INTEGER / 2;
    const size = segment.end - segment.start + 1;
    const accepted = unknownSize ? downloaded : Math.min(downloaded, size);
    const complete = !unknownSize && accepted === size;
    if (accepted === segment.downloaded && complete === segment.complete) continue;
    updated ??= [...row.segments];
    updated[position] = { ...segment, downloaded: accepted, complete };
  }
  return updated ? { ...next, segments: updated } : next;
}

/** A row the UI added before the backend answered; only backend rows count retries. */
const isPlaceholder = (row: DownloadWithProgress) => row.retry_count === undefined;

/** The saved progress of a running transfer lags behind the figures already shown. */
function withLiveProgress(
  saved: Download,
  shown: DownloadWithProgress | undefined
): DownloadWithProgress {
  if (saved.status !== "downloading" || shown?.status !== "downloading") return saved;
  return {
    ...saved,
    downloaded: Math.max(saved.downloaded, shown.downloaded),
    speed: shown.speed,
    eta: shown.eta,
  };
}

/** The view options kept between launches. The downloads themselves live in the backend. */
type SavedView = Pick<DownloadState, "filter" | "sortBy" | "sortOrder">;

let savedView = "";
const viewStorage: PersistStorage<SavedView> = {
  getItem: (name) => {
    try {
      return JSON.parse(localStorage.getItem(name) ?? "null");
    } catch {
      return null;
    }
  },
  // Called after every store update, so only write when the view really changed.
  setItem: (name, value) => {
    const text = JSON.stringify(value);
    if (text === savedView) return;
    try {
      localStorage.setItem(name, text);
      savedView = text;
    } catch (err) {
      console.warn("Could not save the list view:", err);
    }
  },
  removeItem: (name) => localStorage.removeItem(name),
};

// Every connection reports its progress several times a second. Collect the
// figures and show them in one update instead of rendering for each event.
const pendingProgress = new Map<string, PendingProgress>();
let progressTimer: ReturnType<typeof setTimeout> | null = null;

function pendingFor(id: string): PendingProgress {
  let pending = pendingProgress.get(id);
  if (!pending) {
    pending = { segments: new Map() };
    pendingProgress.set(id, pending);
  }
  progressTimer ??= setTimeout(
    () => useDownloadStore.getState().flushProgress(),
    PROGRESS_INTERVAL_MS
  );
  return pending;
}

// Changes made while the backend's list is being read. They are newer than
// that list, so they are applied again on top of it.
const replays = new Set<RowChange[]>();

function changeRows(change: RowChange): void {
  for (const replay of replays) replay.push(change);
  useDownloadStore.setState((state) => {
    const downloads = new Map(state.downloads);
    return change(downloads) ? { downloads } : state;
  });
}

/** Change one row, after the progress that was reported before this change. */
function changeRow(
  id: string,
  change: (row: DownloadWithProgress) => DownloadWithProgress
): void {
  const pending = pendingProgress.get(id);
  pendingProgress.delete(id);
  changeRows((rows) => {
    const row = rows.get(id);
    if (!row) return false;
    rows.set(id, change(pending ? withProgress(row, pending) : row));
    return true;
  });
}

export const useDownloadStore = create<DownloadState>()(
  persist(
    (set, get) => ({
      // Initial state
      downloads: new Map(),
      loaded: false,
      selectedIds: new Set(),
      lastSelectedId: null,
      focusedId: null,
      filter: "all",
      searchQuery: "",
      sortBy: "date",
      sortOrder: "desc",

      // Actions
      addDownload: (download) => {
        pendingProgress.delete(download.id);
        changeRows((rows) => {
          rows.set(download.id, download);
          return true;
        });
      },

      removeDownload: (id) => {
        pendingProgress.delete(id);
        changeRows((rows) => rows.delete(id));
        set((state) => {
          if (!state.selectedIds.has(id)) return state;
          const selectedIds = new Set(state.selectedIds);
          selectedIds.delete(id);
          return { selectedIds };
        });
      },

      updateDownload: (id, updates) =>
        changeRow(id, (download) => ({ ...download, ...updates })),

      updateProgress: (id, downloaded, total, speed, eta) => {
        pendingFor(id).progress = { downloaded, total, speed, eta };
      },

      updateSegmentProgress: (id, segmentIndex, downloaded) => {
        pendingFor(id).segments.set(segmentIndex, downloaded);
      },

      flushProgress: () => {
        if (progressTimer !== null) clearTimeout(progressTimer);
        progressTimer = null;
        if (pendingProgress.size === 0) return;
        const batch = Array.from(pendingProgress);
        pendingProgress.clear();
        changeRows((rows) => {
          let changed = false;
          for (const [id, pending] of batch) {
            const row = rows.get(id);
            if (!row) continue;
            const next = withProgress(row, pending);
            if (next === row) continue;
            rows.set(id, next);
            changed = true;
          }
          return changed;
        });
      },

      updateStatus: (id, status, error) => {
        const changedAt = new Date().toISOString();
        changeRow(id, (download) => {
          // Reset speed and eta when download is not actively downloading
          const isActivelyDownloading = status === "downloading";
          return {
            ...download,
            status,
            error,
            // Reset speed to 0 when not downloading
            speed: isActivelyDownloading ? download.speed : 0,
            eta: isActivelyDownloading ? download.eta : null,
            // When completed, set downloaded to size to ensure they match
            downloaded: status === "completed" ? (download.size ?? download.downloaded) : download.downloaded,
            completed_at: status === "completed" ? changedAt : download.completed_at,
          };
        });
      },

      setSelected: (ids) => set({ selectedIds: new Set(ids), lastSelectedId: ids[ids.length - 1] ?? null }),

      toggleSelected: (id, shiftKey = false) => {
        const state = get();
        
        // If shift is held and we have a last selected id, select range
        if (shiftKey && state.lastSelectedId && state.lastSelectedId !== id) {
          // Get sorted download IDs
          const sortedIds = selectVisibleDownloads(state, null, null).map(d => d.id);
          const fromIndex = sortedIds.indexOf(state.lastSelectedId);
          const toIndex = sortedIds.indexOf(id);
          
          if (fromIndex !== -1 && toIndex !== -1) {
            const start = Math.min(fromIndex, toIndex);
            const end = Math.max(fromIndex, toIndex);
            const rangeIds = sortedIds.slice(start, end + 1);
            
            const selectedIds = new Set(state.selectedIds);
            rangeIds.forEach(rangeId => selectedIds.add(rangeId));
            
            set({ selectedIds, lastSelectedId: id });
            return;
          }
        }
        
        // Normal toggle
        const selectedIds = new Set(state.selectedIds);
        if (selectedIds.has(id)) {
          selectedIds.delete(id);
        } else {
          selectedIds.add(id);
        }
        set({ selectedIds, lastSelectedId: id });
      },

      selectRange: (fromId, toId) => {
        const state = get();
        const sortedIds = selectVisibleDownloads(state, null, null).map(d => d.id);
        const fromIndex = sortedIds.indexOf(fromId);
        const toIndex = sortedIds.indexOf(toId);
        
        if (fromIndex === -1 || toIndex === -1) return;
        
        const start = Math.min(fromIndex, toIndex);
        const end = Math.max(fromIndex, toIndex);
        const rangeIds = sortedIds.slice(start, end + 1);
        
        const selectedIds = new Set(state.selectedIds);
        rangeIds.forEach(id => selectedIds.add(id));
        
        set({ selectedIds, lastSelectedId: toId });
      },

      selectAll: (ids) =>
        set((state) => ({
          selectedIds: new Set(ids ?? state.downloads.keys()),
        })),

      clearSelection: () => set({ selectedIds: new Set(), lastSelectedId: null, focusedId: null }),

      setFocusedId: (focusedId) => set({ focusedId }),

      setFilter: (filter) => set({ filter }),

      setSearchQuery: (searchQuery) => set({ searchQuery }),

      setSortBy: (sortBy) => set({ sortBy }),

      setSortOrder: (sortOrder) => set({ sortOrder }),

      // Moving also clears a download's own speed limit, so the new queue's applies.
      moveToQueue: (ids, newQueueId) =>
        changeRows((rows) => {
          let changed = false;
          for (const id of ids) {
            const download = rows.get(id);
            if (!download || download.queue_id === newQueueId) continue;
            rows.set(id, { ...download, queue_id: newQueueId, speed_limit: null });
            changed = true;
          }
          return changed;
        }),

      reconcile: async (load) => {
        const replay: RowChange[] = [];
        replays.add(replay);
        try {
          const saved = await load();
          set((state) => {
            const downloads: DownloadRows = new Map();
            for (const download of saved) {
              downloads.set(download.id, withLiveProgress(download, state.downloads.get(download.id)));
            }
            for (const [id, row] of state.downloads) {
              if (isPlaceholder(row)) downloads.set(id, row);
            }
            for (const change of replay) change(downloads);
            return {
              downloads,
              loaded: true,
              selectedIds: new Set(Array.from(state.selectedIds).filter((id) => downloads.has(id))),
            };
          });
        } finally {
          replays.delete(replay);
        }
      },

      // Clear all downloads (for dev mode reset)
      clearAllDownloads: () => {
        pendingProgress.clear();
        set(() => ({
          downloads: new Map(),
          selectedIds: new Set(),
          lastSelectedId: null,
          focusedId: null,
        }));
      },
    }),
    {
      name: "dlman-downloads",
      version: 1,
      storage: viewStorage,
      partialize: ({ filter, sortBy, sortOrder }): SavedView => ({ filter, sortBy, sortOrder }),
      // Version 0 also kept a copy of every download, including its cookies.
      migrate: (saved) => {
        const { filter = "all", sortBy = "date", sortOrder = "desc" } = (saved ?? {}) as Partial<SavedView>;
        return { filter, sortBy, sortOrder };
      },
    }
  )
);

// Selectors
type ListView = Pick<DownloadState, "downloads" | "searchQuery"> & SavedView;

/** Whether a row is on screen: the list filter plus the queue and category picked in the sidebar. */
export const matchesView = (state: ListView, queueId: string | null, categoryId: string | null) => {
  const query = state.searchQuery.toLowerCase();
  return (d: Download): boolean => {
    if (queueId !== null && d.queue_id !== queueId) return false;
    if (categoryId !== null && d.category_id !== categoryId) return false;
    if (query && !d.filename.toLowerCase().includes(query) && !d.url.toLowerCase().includes(query)) {
      return false;
    }
    switch (state.filter) {
      case "active":
        return d.status === "downloading";
      case "completed":
        return d.status === "completed";
      case "failed":
        return d.status === "failed";
      case "queued":
        return d.status === "queued" || d.status === "pending";
      case "paused":
        return d.status === "paused";
      default:
        return true;
    }
  };
};

/** The rows on screen, in the chosen order. */
export const selectVisibleDownloads = (
  state: ListView,
  queueId: string | null,
  categoryId: string | null
) => {
  const downloads = Array.from(state.downloads.values()).filter(
    matchesView(state, queueId, categoryId)
  );

  // Parsing dates inside the comparison would dominate the sort of a long list.
  const createdAt = new Map<string, number>();
  if (state.sortBy === "date") {
    for (const d of downloads) createdAt.set(d.id, Date.parse(d.created_at));
  }

  // Apply sort
  downloads.sort((a, b) => {
    let comparison = 0;
    switch (state.sortBy) {
      case "name":
        comparison = a.filename.localeCompare(b.filename);
        break;
      case "size":
        comparison = (a.size || 0) - (b.size || 0);
        break;
      case "progress":
        const progressA = a.size ? a.downloaded / a.size : 0;
        const progressB = b.size ? b.downloaded / b.size : 0;
        comparison = progressA - progressB;
        break;
      case "date":
        comparison = (createdAt.get(a.id) ?? 0) - (createdAt.get(b.id) ?? 0);
        break;
      case "status":
        comparison = a.status.localeCompare(b.status);
        break;
    }
    return state.sortOrder === "asc" ? comparison : -comparison;
  });

  return downloads;
};
