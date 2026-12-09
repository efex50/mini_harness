export function formatDuration(totalSecs: number): string {
  const secs = Math.max(0, Math.floor(totalSecs));
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  const remSecs = secs % 60;
  if (mins < 60) return `${mins}m ${remSecs}s`;
  const hours = Math.floor(mins / 60);
  const remMins = mins % 60;
  if (hours < 24) return `${hours}h ${remMins}m`;
  const days = Math.floor(hours / 24);
  const remHours = hours % 24;
  return `${days}d ${remHours}h`;
}

export function formatDurationMs(ms: number): string {
  const safeMs = Math.max(0, ms);
  if (safeMs < 1000) return `${Math.round(safeMs)}ms`;
  if (safeMs < 60_000) return `${(safeMs / 1000).toFixed(1)}s`;
  return formatDuration(safeMs / 1000);
}

export function formatElapsedClock(ms: number): string {
  const totalSecs = Math.max(0, Math.floor(ms / 1000));
  const mins = Math.floor(totalSecs / 60);
  const secs = totalSecs % 60;
  return `${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
}

export function formatTimestamp(epochSecsOrMs: number | null | undefined): string {
  if (!epochSecsOrMs) return 'Never';
  const ms = epochSecsOrMs < 1e12 ? epochSecsOrMs * 1000 : epochSecsOrMs;
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return '—';
  return d.toLocaleString(undefined, {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
  });
}

export function formatRelativeTime(epochSecs: number | null | undefined): string {
  if (!epochSecs) return 'Never';
  const nowSecs = Math.floor(Date.now() / 1000);
  const secs = epochSecs > 1e12 ? Math.floor(epochSecs / 1000) : epochSecs;
  const diff = nowSecs - secs;
  if (diff < 5) return 'just now';
  if (diff < 60) return `${diff}s ago`;
  if (diff < 3600) return `${Math.floor(diff / 60)}m ago`;
  if (diff < 86400) return `${Math.floor(diff / 3600)}h ago`;
  return `${Math.floor(diff / 86400)}d ago`;
}

/** Relative expiry: "in 3d", "expired 2h ago", or "Never" when there is no expiry. */
export function formatExpiry(epochSecs: number | null | undefined): string {
  if (!epochSecs) return 'Never';
  const diff = epochSecs - Math.floor(Date.now() / 1000);
  const abs = Math.abs(diff);
  let span: string;
  if (abs < 60) span = `${abs}s`;
  else if (abs < 3600) span = `${Math.floor(abs / 60)}m`;
  else if (abs < 86400) span = `${Math.floor(abs / 3600)}h`;
  else span = `${Math.floor(abs / 86400)}d`;
  return diff > 0 ? `in ${span}` : `expired ${span} ago`;
}

/**
 * Time remaining until an ISO-8601 timestamp, e.g. "2d 3h", "2h 15m", "45m", "<1m".
 * Returns "" when the value is missing, unparseable, or not in the future.
 * Mirrors the Rust `format_reset_in` layout, except sub-minute remainders show "<1m".
 */
export function formatResetIn(isoOrNull?: string | null): string {
  if (!isoOrNull) return '';
  const resetMs = Date.parse(isoOrNull.trim());
  if (Number.isNaN(resetMs)) return '';
  const remainingSecs = Math.floor((resetMs - Date.now()) / 1000);
  if (remainingSecs <= 0) return '';
  if (remainingSecs < 60) return '<1m';
  const days = Math.floor(remainingSecs / 86_400);
  const hours = Math.floor((remainingSecs % 86_400) / 3600);
  const mins = Math.floor((remainingSecs % 3600) / 60);
  if (days > 0) return `${days}d ${hours}h`;
  if (hours > 0) return `${hours}h ${mins}m`;
  return `${mins}m`;
}

export function formatJson(value: unknown): string {
  if (typeof value === 'string') return value;
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

export function formatBytes(bytes: number): string {
  const safe = Math.max(0, bytes);
  if (safe < 1024) return `${safe} B`;
  const kib = safe / 1024;
  if (kib < 1024) return `${kib.toFixed(1)} KiB`;
  const mib = kib / 1024;
  if (mib < 1024) return `${mib.toFixed(1)} MiB`;
  const gib = mib / 1024;
  if (gib < 1024) return `${gib.toFixed(1)} GiB`;
  const tib = gib / 1024;
  return `${tib.toFixed(1)} TiB`;
}
