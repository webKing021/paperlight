const UNITS = ["B", "KB", "MB", "GB", "TB"];

export function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  let value = bytes;
  let unit = 0;
  // Judged by the rounded value, so 1023.9 KB reads "1.0 MB" and never "1024 KB".
  while (Math.round(value) >= 1024 && unit < UNITS.length - 1) {
    value /= 1024;
    unit++;
  }
  return `${value < 9.95 ? value.toFixed(1) : Math.round(value)} ${UNITS[unit]}`;
}

/** "1 document", "2,300 documents". */
export function plural(n: number, one: string): string {
  return `${n.toLocaleString()} ${one}${n === 1 ? "" : "s"}`;
}

const rtf = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });
const dateFmt = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short", year: "numeric" });

/** Midnight of the day `ms` falls on, as this computer's calendar sees it. */
const dayOf = (ms: number) => new Date(ms).setHours(0, 0, 0, 0);

/** "just now", "5 minutes ago", "yesterday", "3 days ago", then an absolute date after a month. */
export function formatRelative(ms: number | null | undefined, now = Date.now()): string {
  if (!ms) return "—";
  const diff = (ms - now) / 1000;
  const abs = Math.abs(diff);
  const sign = Math.sign(diff);
  if (abs < 45) return "just now";
  if (abs < 3600) return rtf.format(sign * Math.max(1, Math.floor(abs / 60)), "minute");
  if (abs < 86400) return rtf.format(sign * Math.floor(abs / 3600), "hour");
  // Rounded, because a day on which the clocks change is an hour longer or shorter.
  if (abs < 86400 * 30) return rtf.format(Math.round((dayOf(ms) - dayOf(now)) / 86_400_000), "day");
  return dateFmt.format(ms);
}

export function formatDateTime(ms: number | null | undefined): string {
  if (!ms) return "—";
  return new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" }).format(ms);
}
