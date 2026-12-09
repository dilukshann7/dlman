type NativeRecord = { state: string; paused?: boolean; error?: string };

interface NativeDownloads {
  search(query: { id: number }): Promise<NativeRecord[]>;
  cancel(id: number): Promise<void>;
  erase(query: { id: number }): Promise<unknown>;
}

type HandoffResult =
  | { status: 'browser' | 'redirected' | 'retained' }
  | { status: 'failed'; error?: string };

export function isTransferableUrl(url: string): boolean {
  try {
    const { protocol } = new URL(url);
    return protocol === 'https:' || protocol === 'http:';
  } catch {
    return false;
  }
}

/** Keep the original request alive until the desktop acknowledges it. Never
 * replay the URL: the original may carry POST data or a single-use token. */
export async function handoffBrowserDownload(
  id: number, downloads: NativeDownloads,
  submit: () => Promise<{ success: boolean; error?: string }>,
): Promise<HandoffResult> {
  const lookup = async () => {
    try { return (await downloads.search({ id }))[0]; } catch { return undefined; }
  };
  const isActive = (item?: NativeRecord) => item?.state === 'in_progress' && !item.paused;
  if (!isActive(await lookup())) return { status: 'browser' };

  try {
    const reply = await submit();
    if (reply?.success !== true) return { status: 'failed', error: reply?.error };
  } catch {
    return { status: 'failed' };
  }

  if (!isActive(await lookup())) return { status: 'retained' };
  try { await downloads.cancel(id); } catch { return { status: 'retained' }; }

  // Chrome may resolve cancel() when the item has already finished.
  // Never erase a completed, paused, or independently interrupted entry.
  const after = await lookup();
  if (after?.state !== 'interrupted' || after.error !== 'USER_CANCELED') return { status: 'retained' };
  try { await downloads.erase({ id }); } catch { /* cosmetic cleanup only */ }
  return { status: 'redirected' };
}
