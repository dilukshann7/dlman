import { isYoutubeHost } from '../../../../shared/youtube.mjs';

/** Where a download was requested, which decides the session it belongs to. */
export interface BrowserSession {
  referrer?: string;
  /** Firefox container */
  storeId?: string;
  incognito?: boolean;
}

/** Possible sites of an address: registrable domains cannot be told without a list. */
function possibleSites(address: string | undefined): string[] {
  try {
    const { protocol, hostname } = new URL(address!);
    if (protocol !== 'https:' && protocol !== 'http:') return [];
    const labels = hostname.split('.');
    if (labels.length < 3 || /^[\d.]+$/.test(hostname)) return [`${protocol}//${hostname}`];
    return labels.slice(0, -1).map((_, index) => `${protocol}//${labels.slice(index).join('.')}`).slice(-4);
  } catch {
    return [];
  }
}

/**
 * Read browser cookies for a URL and format them as HTTP Cookie header.
 * Returns `name1=value1; name2=value2` string, or undefined if no cookies.
 */
export async function getCookiesForUrl(url: string, session: BrowserSession = {}): Promise<string | undefined> {
  // DLMan saves the cookies with a download, so private sessions are not shared.
  if (session.incognito || isYoutubeHost(url)) return undefined;
  const query = { url, ...(session.storeId ? { storeId: session.storeId } : {}) };
  try {
    const jars = await Promise.all([
      browser.cookies.getAll(query),
      // Partitioned cookies exist per site in the address bar: the one of this
      // address after following a link, or that of a page which embeds it.
      ...[...new Set([url, session.referrer].flatMap(possibleSites))].map(async (topLevelSite) => {
        const partition = { ...query, partitionKey: { topLevelSite } } as typeof query;
        try { return await browser.cookies.getAll(partition); } catch { return []; }
      }),
    ]);
    const unique = new Map(jars.flat().map((cookie) => [
      JSON.stringify([cookie.name, cookie.domain, cookie.path, (cookie as { partitionKey?: { topLevelSite?: string } }).partitionKey?.topLevelSite]),
      `${cookie.name}=${cookie.value}`,
    ]));
    return [...unique.values()].join('; ') || undefined;
  } catch {
    console.error('[DLMan] Failed to read browser cookies.');
    return undefined;
  }
}
