// Downloads that answer a form submission.
//
// Only the browser can repeat such a request, and the download itself does not
// tell its method. Requesting the address again with GET would yield an error
// or a web page instead of the export, report or invoice.

interface Submission {
  /** Addresses requested with a method other than GET. */
  addresses: string[];
  /** A 303 (usually also 301/302) redirect led to an ordinary address. */
  redirected: boolean;
  time: number;
}
interface RequestDetails { requestId: string; method: string; url: string }

const KEY = 'form-downloads';
// Generating a report can take minutes before the download appears.
const LIFETIME = 10 * 60_000;
const LIMIT = 32;
let submissions: Record<string, Submission> = {};
let ready: Promise<void> = Promise.resolve();

const withoutFragment = (url: string) => url.split('#')[0];

async function restore(): Promise<void> {
  const stored = await browser.storage.session?.get(KEY).catch(() => undefined);
  submissions = { ...stored?.[KEY] as typeof submissions, ...submissions };
}

function store(): void {
  // Without session storage (older Firefox) the background page is never stopped.
  void browser.storage.session?.set({ [KEY]: submissions }).catch(() => {});
}

function remember({ requestId, method, url }: RequestDetails): void {
  const address = withoutFragment(url);
  const known = submissions[requestId];
  if (method !== 'GET' && method !== 'HEAD') {
    submissions[requestId] = { addresses: [...known?.addresses ?? [], address], redirected: false, time: Date.now() };
    for (const id of Object.keys(submissions).slice(0, -LIMIT)) delete submissions[id];
  } else if (known) {
    known.redirected = true;
  } else {
    // An ordinary request for the same address is a download of its own.
    const repeated = Object.keys(submissions).filter((id) => submissions[id].addresses.includes(address));
    if (!repeated.length) return;
    for (const id of repeated) delete submissions[id];
  }
  store();
}

/** Register synchronously: the submission may be what wakes the worker. */
export function trackFormDownloads(): void {
  ready = restore();
  browser.webRequest.onBeforeRequest.addListener((details) => {
    const { requestId, method, url } = details;
    ready = ready.then(() => remember({ requestId, method, url }));
    return undefined;
  }, { urls: ['<all_urls>'], types: ['main_frame', 'sub_frame', 'other'] });
}

/**
 * The address under which the desktop can request this download, or undefined
 * if it belongs to the browser. `address` is where redirects started.
 */
export async function requestableAddress(address: string, finalAddress = address): Promise<string | undefined> {
  await ready;
  const matching = Object.values(submissions).filter(({ addresses, time }) => Date.now() - time < LIFETIME
    && (addresses.includes(withoutFragment(address)) || addresses.includes(withoutFragment(finalAddress))));
  if (!matching.length) return address;
  const latest = matching.reduce((a, b) => b.time >= a.time ? b : a);
  return latest.redirected && !latest.addresses.includes(withoutFragment(finalAddress)) ? finalAddress : undefined;
}
