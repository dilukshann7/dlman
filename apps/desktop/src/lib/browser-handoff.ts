// Tells the backend what became of the downloads the browser extension offers.
//
// The browser keeps its own copy of a download until this window reports that
// DLMan took it over, so every offer needs an answer: also one that the user
// dismisses, replaces with another link, or never gets to see.

import { emit } from '@tauri-apps/api/event';

type Report =
  | { status: 'reset' }
  | { status: 'received' | 'rejected'; id: string }
  | { status: 'added'; id: string; download_id: string; queued: boolean };

function report(payload: Report): void {
  emit('browser-handoff', payload).catch((error) => console.error('Failed to report a browser download:', error));
}

/** This window knows nothing about offers made before it (re)loaded. */
export const forgetEarlierHandoffs = () => report({ status: 'reset' });
export const handoffReceived = (id: string) => report({ status: 'received', id });
export const handoffRejected = (id: string) => report({ status: 'rejected', id });
/** The backend still waits for a started download to receive data. */
export const handoffAdded = (id: string, downloadId: string, queued: boolean) =>
  report({ status: 'added', id, download_id: downloadId, queued });

/** The offer in the open dialog, and whether the user already works with it. */
let shown: { id: string; touched: boolean } | undefined;

export function showHandoff(id: string | undefined): void {
  dismissHandoff();
  shown = id ? { id, touched: false } : undefined;
}

/** The dialog no longer offers this download, and it was not added. */
export function dismissHandoff(): void {
  if (shown) handoffRejected(shown.id);
  shown = undefined;
}

export function touchHandoff(): void {
  if (shown) shown.touched = true;
}

/** Take the offer out of the dialog; the caller reports what becomes of it. */
export function takeHandoff(): string | undefined {
  const id = shown?.id;
  shown = undefined;
  return id;
}

/** Handle a withdrawn offer. Returns whether to close the dialog that shows it. */
export function withdrawHandoff(id: string): boolean {
  if (shown?.id !== id) return false;
  const { touched } = shown;
  shown = undefined;
  return !touched;
}
