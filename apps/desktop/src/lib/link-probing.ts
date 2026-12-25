// Runs the checks of a list of links in parallel, a few at a time.

const MAX_PARALLEL = 6;
/** Links of a batch often share one server, which may refuse too many requests at once. */
const MAX_PER_HOST = 3;

function hostOf(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

/**
 * Call `visit` for every link and wait for all of them. One slow link or server
 * holds up only its own share. Stops starting new ones once `isStopped` is true.
 */
export async function forEachLink(
  urls: string[],
  visit: (url: string) => Promise<void>,
  isStopped: () => boolean
): Promise<void> {
  const waiting = urls.map((url) => ({ url, host: hostOf(url) }));
  const active = new Map<string, number>();

  const work = async () => {
    while (!isStopped()) {
      // When only links of busy servers are left, the workers of those servers take them.
      const next = waiting.findIndex(({ host }) => (active.get(host) ?? 0) < MAX_PER_HOST);
      if (next < 0) return;
      const [{ url, host }] = waiting.splice(next, 1);
      active.set(host, (active.get(host) ?? 0) + 1);
      try {
        await visit(url);
      } finally {
        active.set(host, (active.get(host) ?? 1) - 1);
      }
    }
  };

  await Promise.all(Array.from({ length: MAX_PARALLEL }, work));
}
