import { formatBytes, formatDuration } from '@/lib/format';
import type { WorkerHealthLevel, WorkerInventoryView } from '@/types/api';

const GIB = 1024 * 1024 * 1024;

export interface EvaluatedWorkerHealth {
  level: WorkerHealthLevel | null;
  tooltip: string;
  loadLabel: string | null;
  memUsedPct: number | null;
  memDetail: string | null;
  diskFreeLabel: string | null;
  uptimeLabel: string | null;
}

export function evaluateWorkerHealth(w: WorkerInventoryView): EvaluatedWorkerHealth {
  const h = w.health;
  if (!w.online || (!h && !w.health_level)) {
    return {
      level: null,
      tooltip: '',
      loadLabel: null,
      memUsedPct: null,
      memDetail: null,
      diskFreeLabel: null,
      uptimeLabel: null,
    };
  }

  const critReasons: string[] = [];
  const warnReasons: string[] = [];

  let loadLabel: string | null = null;
  const load1 = h?.load?.[0];
  const cpus = h?.cpus;
  if (typeof load1 === 'number' && Number.isFinite(load1)) {
    loadLabel =
      typeof cpus === 'number' && cpus > 0 ? `${load1.toFixed(2)} / ${cpus}` : load1.toFixed(2);
    if (typeof cpus === 'number' && cpus > 0) {
      const ratio = load1 / cpus;
      if (ratio > 2) {
        critReasons.push(`Load ${load1.toFixed(2)}/${cpus} (${ratio.toFixed(2)}x > 2x)`);
      } else if (ratio > 1) {
        warnReasons.push(`Load ${load1.toFixed(2)}/${cpus} (${ratio.toFixed(2)}x > 1x)`);
      }
    }
  }

  let memUsedPct: number | null = null;
  let memDetail: string | null = null;
  if (
    typeof h?.mem_total_bytes === 'number' &&
    h.mem_total_bytes > 0 &&
    typeof h.mem_available_bytes === 'number'
  ) {
    const freeRatio = Math.max(0, Math.min(1, h.mem_available_bytes / h.mem_total_bytes));
    const freePct = freeRatio * 100;
    memUsedPct = Math.round((1 - freeRatio) * 100);
    memDetail = `${memUsedPct}% used (${formatBytes(h.mem_available_bytes)} free of ${formatBytes(h.mem_total_bytes)})`;
    if (freePct < 5) {
      critReasons.push(`Memory free ${freePct.toFixed(1)}% (< 5%)`);
    } else if (freePct < 15) {
      warnReasons.push(`Memory free ${freePct.toFixed(1)}% (< 15%)`);
    }
  }

  let diskFreeLabel: string | null = null;
  if (typeof h?.disk_free_bytes === 'number' && Number.isFinite(h.disk_free_bytes)) {
    diskFreeLabel = formatBytes(h.disk_free_bytes);
    const diskFreePct =
      typeof h.disk_total_bytes === 'number' && h.disk_total_bytes > 0
        ? (h.disk_free_bytes / h.disk_total_bytes) * 100
        : null;
    const pctText = diskFreePct !== null ? ` (${diskFreePct.toFixed(1)}%)` : '';
    if (h.disk_free_bytes < GIB || (diskFreePct !== null && diskFreePct < 5)) {
      critReasons.push(`Disk free ${diskFreeLabel}${pctText} (< 1 GiB or < 5%)`);
    } else if (h.disk_free_bytes < 5 * GIB || (diskFreePct !== null && diskFreePct < 10)) {
      warnReasons.push(`Disk free ${diskFreeLabel}${pctText} (< 5 GiB or < 10%)`);
    }
  }

  let uptimeLabel: string | null = null;
  const uptimeSecs = h?.uptime_secs ?? h?.worker_uptime_secs;
  if (typeof uptimeSecs === 'number' && Number.isFinite(uptimeSecs)) {
    uptimeLabel = formatDuration(uptimeSecs);
  }

  let level: WorkerHealthLevel | null = w.health_level ?? null;
  if (!level) {
    if (critReasons.length > 0) level = 'crit';
    else if (warnReasons.length > 0) level = 'warn';
    else if (h) level = 'ok';
  }

  const reasons = [...critReasons, ...warnReasons];
  const extras: string[] = [];
  if (typeof h?.worker_uptime_secs === 'number' && typeof h?.uptime_secs === 'number') {
    extras.push(`worker up ${formatDuration(h.worker_uptime_secs)}`);
  }
  if (typeof h?.acp_tasks === 'number' || typeof h?.execs === 'number') {
    extras.push(`acp ${h?.acp_tasks ?? 0}, execs ${h?.execs ?? 0}`);
  }
  if (typeof w.health_age_secs === 'number') {
    extras.push(`reported ${formatDuration(w.health_age_secs)} ago`);
  }

  let baseTooltip: string;
  if (reasons.length > 0) {
    baseTooltip = reasons.join('; ');
  } else if (level === 'warn' || level === 'crit') {
    baseTooltip = `Health level: ${level}`;
  } else {
    baseTooltip = 'All metrics within normal thresholds';
  }

  const tooltip = extras.length > 0 ? `${baseTooltip} (${extras.join(' · ')})` : baseTooltip;

  return {
    level,
    tooltip,
    loadLabel,
    memUsedPct,
    memDetail,
    diskFreeLabel,
    uptimeLabel,
  };
}
