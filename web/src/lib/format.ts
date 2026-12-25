const SECOND = 1_000;
const MINUTE = 60 * SECOND;
const HOUR = 60 * MINUTE;

const pad2 = (n: number): string => String(n).padStart(2, '0');

/** Compact duration for tables: `42s`, `27m 14s`, `1h 05m`. */
export function formatDuration(ms: number): string {
  const safe = Math.max(0, ms);
  if (safe < MINUTE) return `${Math.floor(safe / SECOND)}s`;
  if (safe < HOUR) {
    const m = Math.floor(safe / MINUTE);
    const s = Math.floor((safe % MINUTE) / SECOND);
    return `${m}m ${pad2(s)}s`;
  }
  const h = Math.floor(safe / HOUR);
  const m = Math.floor((safe % HOUR) / MINUTE);
  return `${h}h ${pad2(m)}m`;
}

/** Coarse duration for labels: `14m`, `2h`, `45s`. */
export function formatSpan(ms: number): string {
  const safe = Math.max(0, ms);
  if (safe < MINUTE) return `${Math.floor(safe / SECOND)}s`;
  if (safe < HOUR) return `${Math.floor(safe / MINUTE)}m`;
  const h = Math.floor(safe / HOUR);
  const m = Math.floor((safe % HOUR) / MINUTE);
  return m === 0 ? `${h}h` : `${h}h ${m}m`;
}

export function formatAgo(ms: number): string {
  if (ms < SECOND) return 'just now';
  return `${formatSpan(ms)} ago`;
}

/** `1.2M`, `86k`, `8.4k`, `980`. */
export function formatTokens(n: number): string {
  if (n < 1_000) return String(n);
  if (n < 10_000) return `${(n / 1_000).toFixed(1)}k`;
  if (n < 1_000_000) return `${Math.round(n / 1_000)}k`;
  return `${(n / 1_000_000).toFixed(1)}M`;
}

export function formatExactNumber(n: number): string {
  return n.toLocaleString('en-US');
}

const clockFormat = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit', hour12: false });
const clockSecondsFormat = new Intl.DateTimeFormat('en-GB', {
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  hour12: false,
});

/** `12 KB`, `1.4 MB`. */
export function formatBytes(bytes: number): string {
  if (bytes < 1_000) return `${bytes} B`;
  if (bytes < 1_000_000) return `${Math.round(bytes / 1_000)} KB`;
  return `${(bytes / 1_000_000).toFixed(1)} MB`;
}

/** Local wall-clock time, `15:42`. */
export function formatClock(iso: string | number): string {
  return clockFormat.format(new Date(iso));
}

/** Local wall-clock time with seconds, `15:42:07`. */
export function formatClockSeconds(iso: string | number): string {
  return clockSecondsFormat.format(new Date(iso));
}

/** `15:42` today, otherwise `Dec 20 15:42`. */
export function formatStarted(iso: string, now: number): string {
  const date = new Date(iso);
  const today = new Date(now);
  if (date.toDateString() === today.toDateString()) return formatClock(iso);
  const day = date.toLocaleDateString('en-US', { month: 'short', day: 'numeric' });
  return `${day} ${formatClock(iso)}`;
}

/** First meaningful line of a Markdown document, without heading or emphasis markers. */
export function firstLine(markdown: string): string {
  const line = markdown
    .split('\n')
    .map((l) => l.trim())
    .find((l) => l.length > 0);
  if (!line) return '';
  return line
    .replace(/^#{1,6}\s+/, '')
    .replace(/[*_`]/g, '')
    .trim();
}

export function lineCount(text: string): number {
  return text.length === 0 ? 0 : text.split('\n').length;
}
