<script setup lang="ts">
import { onMounted, ref } from 'vue';
import StatusPill from '@/components/StatusPill.vue';
import { fetchAudit } from '@/api/http';
import { formatJson, formatTimestamp } from '@/lib/format';
import { useToastsStore } from '@/stores/toasts';
import type { AuditOutcome, AuditRecord } from '@/types/api';

const PAGE_SIZE = 100;
const toasts = useToastsStore();

const records = ref<AuditRecord[]>([]);
const loading = ref(false);
const hasMore = ref(false);
const auditPath = ref<string | null>(null);
const writeErrors = ref(0);
const expanded = ref<Set<number>>(new Set());

const actionPrefix = ref('');
const query = ref('');
const outcome = ref<AuditOutcome | ''>('');

async function load(more: boolean): Promise<void> {
  if (loading.value) return;
  loading.value = true;
  try {
    const before = more && records.value.length > 0 ? records.value[records.value.length - 1].seq : undefined;
    const res = await fetchAudit({
      limit: PAGE_SIZE,
      action: actionPrefix.value.trim(),
      q: query.value.trim(),
      outcome: outcome.value,
      before,
    });
    records.value = more ? [...records.value, ...res.records] : res.records;
    hasMore.value = res.records.length >= PAGE_SIZE;
    auditPath.value = res.path;
    writeErrors.value = res.write_errors;
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    toasts.pushToast('Audit load failed', msg, 'error');
  } finally {
    loading.value = false;
  }
}

function toggle(seq: number): void {
  const next = new Set(expanded.value);
  if (next.has(seq)) next.delete(seq);
  else next.add(seq);
  expanded.value = next;
}

function hasDetail(rec: AuditRecord): boolean {
  return rec.detail !== undefined && rec.detail !== null && Object.keys(rec.detail as object).length > 0;
}

function shortDetail(rec: AuditRecord): string {
  if (rec.error) return rec.error;
  if (!hasDetail(rec)) return '';
  const text = JSON.stringify(rec.detail);
  return text.length > 80 ? `${text.slice(0, 80)}…` : text;
}

onMounted(() => {
  void load(false);
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Audit</h1>
        <p class="page-subtitle">
          Append-only record of who did what.
          <span v-if="auditPath" class="mono text-xs">{{ auditPath }}</span>
          <span v-else class="text-xs">In-memory only (not persisted).</span>
          <span v-if="writeErrors > 0" class="text-xs"> · {{ writeErrors }} write errors</span>
        </p>
      </div>
      <div class="page-actions">
        <button type="button" class="btn btn-secondary btn-sm" :disabled="loading" @click="load(false)">
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <form class="toolbar-row" @submit.prevent="load(false)">
      <input v-model="actionPrefix" type="search" class="input input-search" placeholder="Action prefix (e.g. fleet. or token.)" />
      <input v-model="query" type="search" class="input input-search" placeholder="Search token, target..." />
      <select v-model="outcome" class="input" aria-label="Filter by outcome" @change="load(false)">
        <option value="">All outcomes</option>
        <option value="ok">ok</option>
        <option value="error">error</option>
        <option value="denied">denied</option>
      </select>
      <button type="submit" class="btn btn-secondary btn-sm" :disabled="loading">Apply</button>
    </form>

    <section class="card">
      <div v-if="records.length === 0" class="empty-state">
        {{ loading ? 'Loading...' : 'No audit records match the current filter.' }}
      </div>
      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>Time</th>
              <th>Action</th>
              <th>Outcome</th>
              <th>Actor</th>
              <th>Target</th>
              <th>Detail</th>
            </tr>
          </thead>
          <tbody>
            <template v-for="rec in records" :key="rec.seq">
              <tr>
                <td class="text-sm">
                  {{ formatTimestamp(rec.ts_ms) }}
                  <div class="cell-sub mono">#{{ rec.seq }}</div>
                </td>
                <td class="mono text-sm">{{ rec.action }}</td>
                <td><StatusPill :status="rec.outcome" /></td>
                <td>
                  <div class="cell-primary">{{ rec.actor.token_name ?? rec.actor.role ?? '—' }}</div>
                  <div class="cell-sub mono">
                    {{ [rec.actor.token_name ? rec.actor.role : '', rec.actor.peer].filter(Boolean).join(' · ') }}
                  </div>
                </td>
                <td class="mono text-xs">{{ rec.target ?? '—' }}</td>
                <td>
                  <button
                    v-if="hasDetail(rec) || rec.error"
                    type="button"
                    class="btn btn-secondary btn-xs"
                    @click="toggle(rec.seq)"
                  >
                    {{ expanded.has(rec.seq) ? 'Hide' : 'Show' }}
                  </button>
                  <span class="cell-sub mono path-cell">{{ shortDetail(rec) }}</span>
                </td>
              </tr>
              <tr v-if="expanded.has(rec.seq)">
                <td colspan="6">
                  <pre class="mono text-xs">{{ formatJson({ detail: rec.detail, error: rec.error }) }}</pre>
                </td>
              </tr>
            </template>
          </tbody>
        </table>
      </div>
      <div v-if="hasMore" class="toolbar-row">
        <button type="button" class="btn btn-secondary btn-sm" :disabled="loading" @click="load(true)">
          {{ loading ? 'Loading...' : 'Load more' }}
        </button>
      </div>
    </section>
  </div>
</template>
