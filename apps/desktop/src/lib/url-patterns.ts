/**
 * Batch URL patterns, compatible with curl's range syntax:
 *
 * - `img[1-20].jpg` expands to img1.jpg … img20.jpg
 * - `img[001-120].jpg` keeps the zero padding of the first number
 * - `part[0-100:10].bin` steps by 10
 * - `disk[a-e].iso` expands letters (same case on both ends)
 *
 * Several ranges in one link expand to every combination. Brackets that are
 * not ranges, such as IPv6 hosts (`http://[::1]/`), are left unchanged.
 */

/** Upper bound on links generated from a single pattern. */
export const MAX_PATTERN_LINKS = 10_000;

const RANGE = /\[(?:(\d+)-(\d+)(?::(\d+))?|([a-z])-([a-z])|([A-Z])-([A-Z]))\]/g;

function values(match: RegExpExecArray): string[] | null {
  const [, from, to, step, lowerFrom, lowerTo, upperFrom, upperTo] = match;
  if (from !== undefined && to !== undefined) {
    const start = Number(from);
    const end = Number(to);
    const increment = step === undefined ? 1 : Number(step);
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || increment < 1 || end < start) {
      return null;
    }
    const width = from.length > 1 && from.startsWith('0') ? from.length : 0;
    const out: string[] = [];
    for (let n = start; n <= end && out.length <= MAX_PATTERN_LINKS; n += increment) {
      out.push(String(n).padStart(width, '0'));
    }
    return out;
  }
  const first = (lowerFrom ?? upperFrom)!.charCodeAt(0);
  const last = (lowerTo ?? upperTo)!.charCodeAt(0);
  if (last < first) return null;
  return Array.from({ length: last - first + 1 }, (_, i) => String.fromCharCode(first + i));
}

/** Expand every range in one link; returns the link unchanged if it has none. */
export function expandPattern(link: string): string[] {
  const parts: (string | string[])[] = [];
  let cursor = 0;
  for (const match of link.matchAll(RANGE)) {
    const choices = values(match);
    if (!choices) continue;
    parts.push(link.slice(cursor, match.index), choices);
    cursor = match.index! + match[0].length;
  }
  if (parts.length === 0) return [link];
  parts.push(link.slice(cursor));
  let results = [''];
  for (const part of parts) {
    if (typeof part === 'string') {
      results = results.map(prefix => prefix + part);
      continue;
    }
    const next: string[] = [];
    for (const prefix of results) {
      for (const value of part) {
        if (next.length >= MAX_PATTERN_LINKS) break;
        next.push(prefix + value);
      }
    }
    results = next;
  }
  return results;
}

/** Expand patterns in free text, leaving everything that is not a link alone. */
export function expandUrlPatterns(text: string): string {
  return text.replace(/https?:\/\/\S+/gi, link => expandPattern(link).join('\n'));
}
