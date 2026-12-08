<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import { apiUsage } from '@/api/http';
import { formatBytes, formatDuration, formatTimestamp } from '@/lib/format';
import { useToastsStore } from '@/stores/toasts';
import type { UsageCounters, UsageGroupBy, UsageRateLimit, UsageRow } from '@/types/api';

type RangePreset = '24h' | '7d' | '30d' | 'all';

const PRESETS: ReadonlyArray<{ id: RangePreset; label: string; secs?: number }> = [
  { id: '24h', label: '24h', secs: 86_400 },
  { id: '7d', label: '7d', secs: 7 * 86_400 },
  { id: '30d', label: '30d', secs: 30 * 86_400 },
  { id: 'all', label: 'All' },
];

const toasts = useToastsStore();

const groupBy = ref<UsageGroupBy>('worker');
const range = ref<RangePreset>('7d');
const loading = ref(false);
const error = ref('');

const rows = ref<UsageRow[]>([]);
const total = ref<UsageCounters>({
  rpc_count: 0,
  exec_secs: 0,
  bytes_in: 0,
  bytes_out: 0,
  prompt_tokens_in: 0,
  prompt_tokens_out: 0,
  cache_read_tokens: 0,
});
const timeline = ref<[number, UsageCounters][]>([]);
const rateLimit = ref<UsageRateLimit>({ rpm: 0, burst: 0 });

const sortedRows = computed(() =>
  [...rows.value].sort(
    (a, b) =>
      b.total.rpc_count - a.total.rpc_count ||
      b.total.exec_secs - a.total.exec_secs ||
      a.id.localeCompare(b.id)
  )
);

const timelineDesc = computed(() => [...timeline.value].reverse());

const maxTimelineRpc = computed(() => {
  let max = 1;
  for (const [, c] of timeline.value) {
    if (c.rpc_count > max) max = c.rpc_count;
  }
  return max;
});

function formatInt(n: number | undefined | null): string {
  return (n ?? 0).toLocaleString();
}

function barWidthPct(rpc: number): string {
  const pct = Math.max(2, Math.min(100, Math.round((rpc / maxTimelineRpc.value) * 100)));
  return `${pct}%`;
}

async function loadUsage(): Promise<void> {
  if (loading.value) return;
  loading.value = true;
  error.value = '';
  try {
    const preset = PRESETS.find((p) => p.id === range.value);
    const nowSecs = Math.floor(Date.now() / 1000);
    const from = preset?.secs ? Math.max(0, nowSecs - preset.secs) : undefined;
    const to = preset?.secs ? nowSecs : undefined;

    const res = await apiUsage({
      group_by: groupBy.value,
      from,
      to,
    });
    rows.value = res.usage ?? [];
    total.value = res.total ?? {
      rpc_count: 0,
      exec_secs: 0,
      bytes_in: 0,
      bytes_out: 0,
      prompt_tokens_in: 0,
      prompt_tokens_out: 0,
      cache_read_tokens: 0,
    };
    timeline.value = res.timeline ?? [];
    rateLimit.value = res.rate_limit ?? { rpm: 0, burst: 0 };
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to load usage metrics';
    error.value = msg;
    toasts.pushToast('Usage load failed', msg, 'error');
  } finally {
    loading.value = false;
  }
}

function setGroupBy(next: UsageGroupBy): void {
  if (groupBy.value === next) return;
  groupBy.value = next;
  void loadUsage();
}

function setRange(next: RangePreset): void {
  if (range.value === next) return;
  range.value = next;
  void loadUsage();
}

onMounted(() => {
  void loadUsage();
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Usage</h1>
        <p class="page-subtitle">
          Hourly fleet RPC, execution time, network transfer, and prompt token aggregates.
        </p>
      </div>
      <div class="page-actions">
        <span
          class="nav-badge"
          :class="rateLimit.rpm > 0 ? 'badge-indigo' : 'badge-amber'"
          title="Active per-token authenticated API rate limit"
          data-testid="rate-limit-badge"
        >
          <template v-if="rateLimit.rpm > 0">
            Rate limit: {{ rateLimit.rpm }} req/min · burst {{ rateLimit.burst }}
          </template>
          <template v-else>
            Rate limit: disabled
          </template>
        </span>
        <button
          type="button"
          class="btn btn-primary btn-sm"
          :disabled="loading"
          @click="loadUsage"
        >
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <div class="toolbar-row">
      <div class="filter-tabs" role="tablist" aria-label="Group usage by">
        <button
          type="button"
          role="tab"
          class="tab-btn"
          :class="{ 'tab-btn-active': groupBy === 'worker' }"
          :aria-selected="groupBy === 'worker'"
          @click="setGroupBy('worker')"
        >
          By Worker
        </button>
        <button
          type="button"
          role="tab"
          class="tab-btn"
          :class="{ 'tab-btn-active': groupBy === 'token' }"
          :aria-selected="groupBy === 'token'"
          @click="setGroupBy('token')"
        >
          By Token
        </button>
      </div>

      <div class="filter-tabs" role="tablist" aria-label="Time range preset">
        <button
          v-for="preset in PRESETS"
          :key="preset.id"
          type="button"
          role="tab"
          class="tab-btn"
          :class="{ 'tab-btn-active': range === preset.id }"
          :aria-selected="range === preset.id"
          @click="setRange(preset.id)"
        >
          {{ preset.label }}
        </button>
      </div>
    </div>

    <div v-if="error" class="alert-error" role="alert">
      {{ error }}
    </div>

    <section class="kpi-grid">
      <div class="kpi-card">
        <span class="kpi-label">RPC Requests</span>
        <span class="kpi-value">{{ formatInt(total.rpc_count) }}</span>
        <span class="kpi-meta">{{ rows.length }} {{ groupBy }}{{ rows.length === 1 ? '' : 's' }}</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">Exec Time</span>
        <span class="kpi-value">{{ formatDuration(total.exec_secs) }}</span>
        <span class="kpi-meta">{{ formatInt(total.exec_secs) }} total secs</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">Bytes In</span>
        <span class="kpi-value">{{ formatBytes(total.bytes_in) }}</span>
        <span class="kpi-meta">Inbound payload volume</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">Bytes Out</span>
        <span class="kpi-value">{{ formatBytes(total.bytes_out) }}</span>
        <span class="kpi-meta">Outbound payload volume</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">Prompt Tokens In</span>
        <span class="kpi-value">{{ formatInt(total.prompt_tokens_in) }}</span>
        <span class="kpi-meta">Input tokens</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">Prompt Tokens Out</span>
        <span class="kpi-value">{{ formatInt(total.prompt_tokens_out) }}</span>
        <span class="kpi-meta">Output tokens</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">Cache Read Tokens</span>
        <span class="kpi-value">{{ formatInt(total.cache_read_tokens) }}</span>
        <span class="kpi-meta">Prompt cache hits</span>
      </div>
    </section>

    <section class="card">
      <div class="card-head">
        <h2 class="card-title">
          Breakdown by {{ groupBy === 'worker' ? 'Worker' : 'Token' }}
        </h2>
        <span class="text-xs text-muted">{{ sortedRows.length }} row{{ sortedRows.length === 1 ? '' : 's' }}</span>
      </div>

      <div v-if="sortedRows.length === 0" class="empty-state">
        {{ loading ? 'Loading usage data...' : 'No usage recorded in the selected time range.' }}
      </div>
      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>{{ groupBy === 'worker' ? 'Worker ID' : 'Token ID' }}</th>
              <th>RPCs</th>
              <th>Exec Time</th>
              <th>Bytes In</th>
              <th>Bytes Out</th>
              <th>Prompt In</th>
              <th>Prompt Out</th>
              <th>Cache Read</th>
              <th>Active Hours</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in sortedRows" :key="row.id">
              <td class="cell-primary mono">{{ row.id }}</td>
              <td class="mono">{{ formatInt(row.total.rpc_count) }}</td>
              <td class="mono">{{ formatDuration(row.total.exec_secs) }}</td>
              <td class="mono">{{ formatBytes(row.total.bytes_in) }}</td>
              <td class="mono">{{ formatBytes(row.total.bytes_out) }}</td>
              <td class="mono">{{ formatInt(row.total.prompt_tokens_in) }}</td>
              <td class="mono">{{ formatInt(row.total.prompt_tokens_out) }}</td>
              <td class="mono">{{ formatInt(row.total.cache_read_tokens) }}</td>
              <td class="mono text-muted">{{ row.buckets.length }}</td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>

    <section class="card">
      <div class="card-head">
        <h2 class="card-title">Hourly Timeline</h2>
        <span class="text-xs text-muted">{{ timelineDesc.length }} hourly bucket{{ timelineDesc.length === 1 ? '' : 's' }}</span>
      </div>

      <div v-if="timelineDesc.length === 0" class="empty-state">
        {{ loading ? 'Loading hourly timeline...' : 'No hourly buckets in the selected time range.' }}
      </div>
      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>Hour</th>
              <th>RPCs</th>
              <th>Activity</th>
              <th>Exec Time</th>
              <th>Bytes In</th>
              <th>Bytes Out</th>
              <th>Prompt In</th>
              <th>Prompt Out</th>
              <th>Cache Read</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="[hour, c] in timelineDesc" :key="hour">
              <td class="mono text-xs">{{ formatTimestamp(hour) }}</td>
              <td class="mono text-sm">{{ formatInt(c.rpc_count) }}</td>
              <td class="usage-bar-cell">
                <div class="progress-track usage-mini-track">
                  <div class="progress-fill" :style="{ width: barWidthPct(c.rpc_count) }"></div>
                </div>
              </td>
              <td class="mono text-xs">{{ formatDuration(c.exec_secs) }}</td>
              <td class="mono text-xs">{{ formatBytes(c.bytes_in) }}</td>
              <td class="mono text-xs">{{ formatBytes(c.bytes_out) }}</td>
              <td class="mono text-xs">{{ formatInt(c.prompt_tokens_in) }}</td>
              <td class="mono text-xs">{{ formatInt(c.prompt_tokens_out) }}</td>
              <td class="mono text-xs">{{ formatInt(c.cache_read_tokens) }}</td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>
  </div>
</template>
