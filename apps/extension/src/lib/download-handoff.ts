import type { HandoffStatus } from '@/types';

export interface NativeRecord {
  state: string;
  paused?: boolean;
  error?: string;
  startTime?: string;
  bytesReceived?: number;
  totalBytes?: number;
}

export interface NativeDownloads {
  search(query: { id: number }): Promise<NativeRecord[]>;
  pause(id: number): Promise<void>;
  resume(id: number): Promise<void>;
  cancel(id: number): Promise<void>;
  erase(query: { id: number }): Promise<unknown>;
}

/** A browser download that waits until the desktop has really taken it over. */
export interface PendingHandoff {
  id: number;
  /** Browsers may reuse download ids after a restart. */
  startTime?: string;
  handoff: string;
  port: number;
  offered: number;
  /** Paused by us, so only then may we continue it. */
  paused: boolean;
}

type HandoffResult =
  | { status: 'browser' | 'redirected' | 'retained' }
  | { status: 'finished'; handoff?: string }
  | { status: 'offered'; handoff: string; startTime?: string }
  | { status: 'failed'; error?: string };

/** `kept`: the user handles the browser's copy; `stopped`: it cannot continue. */
export type HandoffOutcome = 'accepted' | 'finished' | 'kept' | 'returned' | 'stopped';

/** Nobody confirmed the download for this long: the browser continues with it. */
export const HANDOFF_PATIENCE = 10 * 60_000;

export function isTransferableUrl(url: string): boolean {
  try {
    const { protocol } = new URL(url);
    return protocol === 'https:' || protocol === 'http:';
  } catch {
    return false;
  }
}

const isActive = (item?: NativeRecord) => item?.state === 'in_progress' && !item.paused;
const isFinished = (item?: NativeRecord) => item?.state === 'complete'
  || (item?.state === 'in_progress' && !!item.totalBytes && item.totalBytes > 0 && (item.bytesReceived ?? 0) >= item.totalBytes);

async function find(id: number, downloads: NativeDownloads): Promise<NativeRecord | undefined> {
  try { return (await downloads.search({ id }))[0]; } catch { return undefined; }
}

/** Returns whether this ended the transfer, rather than something before it. */
async function cancel(id: number, downloads: NativeDownloads): Promise<boolean> {
  try { await downloads.cancel(id); } catch { return false; }
  // Chrome may resolve cancel() when the item has already finished.
  const after = await find(id, downloads);
  return after?.state === 'interrupted' && after.error === 'USER_CANCELED';
}

/** Keep the original request alive until the desktop acknowledges it. Never
 * replay the URL: the original may carry a single-use token. */
export async function handoffBrowserDownload(
  id: number, downloads: NativeDownloads,
  submit: () => Promise<{ success: boolean; error?: string; handoff_id?: string }>,
): Promise<HandoffResult> {
  if (!isActive(await find(id, downloads))) return { status: 'browser' };

  let handoff: string | undefined;
  try {
    const reply = await submit();
    if (reply?.success !== true) return { status: 'failed', error: reply?.error };
    handoff = reply.handoff_id;
  } catch {
    return { status: 'failed' };
  }

  const item = await find(id, downloads);
  if (isFinished(item)) return { status: 'finished', handoff };
  if (!isActive(item)) return { status: 'retained' };
  if (handoff) return { status: 'offered', handoff, startTime: item?.startTime };
  // Older desktop versions never report whether they really took a download
  // over. Leave the entry in the browser's list, where it can be retried.
  return { status: await cancel(id, downloads) ? 'redirected' : 'retained' };
}

/** Pause the browser's copy, so that only one side transfers at full speed. */
export async function holdBrowserDownload(
  id: number, downloads: NativeDownloads,
): Promise<boolean> {
  try { await downloads.pause(id); return true; } catch { return false; }
}

/** Settle one waiting download. Returns nothing while there is no decision. */
export async function reviewHandoff(
  record: PendingHandoff, downloads: NativeDownloads,
  desktop: { status(): Promise<HandoffStatus | undefined>; withdraw(): Promise<void> },
  { unreachable = false, now = Date.now() } = {},
): Promise<HandoffOutcome | undefined> {
  let item: NativeRecord | undefined;
  try { [item] = await downloads.search({ id: record.id }); } catch { return undefined; }
  if (!item || item.startTime !== record.startTime) return 'kept';
  if (isFinished(item)) {
    await desktop.withdraw();
    // The last bytes arrived with the pause; the browser still has to save them.
    if (item.paused && record.paused) await downloads.resume(record.id).catch(() => {});
    return 'finished';
  }
  const interrupted = item.state === 'interrupted';
  // The user cancelled, paused or continued it in the browser. The desktop's
  // dialog stays open: dismissing "Save as" often means "use DLMan instead".
  if (interrupted ? item.error === 'USER_CANCELED' : !!item.paused !== record.paused) return 'kept';

  let status = await desktop.status();
  if (!status && unreachable) status = 'rejected';
  if (status === 'pending' && now - record.offered >= HANDOFF_PATIENCE) {
    await desktop.withdraw();
    status = 'rejected';
  }
  if (status === 'accepted') {
    // Never erase a completed or independently interrupted entry.
    if (!interrupted && await cancel(record.id, downloads)) {
      try { await downloads.erase({ id: record.id }); } catch { /* cosmetic cleanup only */ }
    }
    return 'accepted';
  }
  if (status !== 'rejected') return undefined;
  if (!record.paused && !interrupted) return 'returned';
  try { await downloads.resume(record.id); return 'returned'; } catch { return 'stopped'; }
}
