import { DlmanClient } from './api-client';
import { holdBrowserDownload, reviewHandoff, type HandoffOutcome, type PendingHandoff } from './download-handoff';

const PREFIX = 'browser-handoff:';
const INTERVAL = 1000;
/** The app answers at once while it runs; it may be restarting, though. */
const UNREACHABLE_AFTER = 5;
const followed = new Set<number>();

// Session storage survives an MV3 service-worker restart. Older Firefox versions
// use local storage; the records contain no addresses or cookies.
const recordStorage = () => browser.storage.session ?? browser.storage.local;
const key = (record: PendingHandoff) => `${PREFIX}${record.id}`;
const save = (record: PendingHandoff) => recordStorage().set({ [key(record)]: record }).catch(() => {});

// Firefox pauses by ending the request, which loses the download if the server
// cannot resume it. There, the browser simply continues until DLMan has data.
const canPause = () => typeof (browser.runtime as { getBrowserInfo?: unknown }).getBrowserInfo !== 'function';

type Report = (outcome: HandoffOutcome) => void;

/** Keep the browser's copy until the desktop took the download over. */
export async function awaitHandoff(offer: Omit<PendingHandoff, 'paused' | 'offered'>, report: Report): Promise<void> {
  const record: PendingHandoff = { ...offer, offered: Date.now(), paused: canPause() };
  followed.add(record.id);
  try {
    // Stored first: a worker stopped in between must still find what it paused.
    await save(record);
    if (record.paused && !await holdBrowserDownload(record.id, browser.downloads)) {
      record.paused = false;
      await save(record);
    }
  } finally {
    followed.delete(record.id);
  }
  await follow(record, report);
}

/** Continue with the downloads that waited when the worker was stopped. */
export async function resumeHandoffs(report: Report): Promise<void> {
  const stored = await recordStorage().get(null);
  for (const [name, value] of Object.entries(stored)) {
    if (name.startsWith(PREFIX)) void follow(value as PendingHandoff, report);
  }
}

async function follow(record: PendingHandoff, report: Report): Promise<void> {
  if (followed.has(record.id)) return;
  followed.add(record.id);
  try {
    let failures = 0;
    // Asks the app that got the offer, even if the configured port has changed.
    const client = new DlmanClient({ port: record.port });
    const desktop = {
      status: async () => {
        const status = await client.handoffStatus(record.handoff);
        failures = status ? 0 : failures + 1;
        return status;
      },
      withdraw: () => client.withdrawHandoff(record.handoff),
    };
    for (;;) {
      const outcome = await reviewHandoff(record, browser.downloads, desktop, { unreachable: failures >= UNREACHABLE_AFTER });
      if (outcome) {
        await recordStorage().remove(key(record));
        report(outcome);
        return;
      }
      await new Promise((resolve) => setTimeout(resolve, INTERVAL));
    }
  } finally {
    followed.delete(record.id);
  }
}
