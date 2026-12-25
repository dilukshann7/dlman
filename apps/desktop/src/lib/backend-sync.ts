// Keeps the lists on screen in line with the backend, which owns them.
//
// Events keep them current while the app runs. A full read is needed at startup
// and whenever events were lost.

import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useDownloadStore } from '@/stores/downloads';
import { useQueueStore } from '@/stores/queues';
import type { Download, Queue } from '@/types';

/** Emitted by the backend when it had to skip events for this window. */
const EVENTS_LOST = 'core-events-lost';

const STARTUP_ATTEMPTS = 5;
const RETRY_DELAY_MS = 1000;
const REQUEST_DELAY_MS = 500;

const isTauri = () => typeof window !== 'undefined' && window.__TAURI_INTERNALS__ !== undefined;

const wait = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function syncQueues(): Promise<void> {
  for (;;) {
    const shown = useQueueStore.getState().queues;
    const saved = await invoke<Queue[]>('get_queues');
    // A queue that was saved or deleted during the read is newer than its result.
    if (useQueueStore.getState().queues !== shown) continue;

    const known = new Set(saved.map((queue) => queue.id));
    for (const queue of shown.values()) {
      if (!known.has(queue.id)) console.warn(`Queue "${queue.name}" no longer exists in the backend`);
    }
    useQueueStore.getState().setQueues(saved);
    return;
  }
}

let running: Promise<void> | null = null;
let runAgain = false;

/** Read queues and downloads from the backend. Calls during a read add one more read after it. */
export function syncFromBackend(): Promise<void> {
  if (running) {
    runAgain = true;
    return running;
  }
  running = (async () => {
    do {
      runAgain = false;
      await syncQueues();
      await useDownloadStore.getState().reconcile(() => invoke<Download[]>('get_downloads'));
    } while (runAgain);
  })().finally(() => {
    running = null;
  });
  return running;
}

let requested: ReturnType<typeof setTimeout> | null = null;

/** Read the lists again soon; bursts of requests cause one read. */
export function requestSync(): void {
  if (!isTauri() || requested !== null) return;
  requested = setTimeout(() => {
    requested = null;
    syncFromBackend().catch((err) => console.error('Failed to reload downloads:', err));
  }, REQUEST_DELAY_MS);
}

/**
 * Load the lists and reload them when events were lost. Call this after the
 * event listeners were set up, so that no change falls between the two.
 */
export function startBackendSync(): () => void {
  if (!isTauri()) {
    useDownloadStore.setState({ loaded: true });
    return () => {};
  }

  let stopped = false;
  let unlisten: (() => void) | undefined;

  void (async () => {
    try {
      // Listeners are registered in order, so once this one is active the
      // earlier ones are too.
      const stop = await listen(EVENTS_LOST, requestSync);
      if (stopped) {
        stop();
        return;
      }
      unlisten = stop;
    } catch (err) {
      console.error('Failed to listen for lost events:', err);
    }

    for (let attempt = 1; !stopped; attempt += 1) {
      try {
        await syncFromBackend();
        return;
      } catch (err) {
        console.error('Failed to load downloads:', err);
        if (attempt >= STARTUP_ATTEMPTS) {
          useDownloadStore.setState({ loaded: true });
          return;
        }
        await wait(RETRY_DELAY_MS);
      }
    }
  })();

  return () => {
    stopped = true;
    unlisten?.();
  };
}
