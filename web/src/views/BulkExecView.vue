<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import BulkWorkerOutput from '@/components/BulkWorkerOutput.vue';
import StatusPill from '@/components/StatusPill.vue';
import { formatBytes, formatDurationMs, formatRelativeTime, formatTimestamp } from '@/lib/format';
import {
  collectKnownTags,
  matchOnlineWorkers,
  parseSelectorTokens,
  toggleSelectorToken,
} from '@/lib/selector';
import { useBulkExecStore, type BulkRowState } from '@/stores/bulkExec';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';
import type { BulkCounts, BulkExecRequest, BulkSummary } from '@/types/api';

const route = useRoute();
const router = useRouter();
const session = useSessionStore();
const fleet = useFleetStore();
const bulkStore = useBulkExecStore();

const selector = ref('all');
const command = ref('');
const cwd = ref('');
const timeoutSecs = ref('');
const maxParallel = ref<number>(16);
const expandedWorkers = ref<Set<string>>(new Set());

const knownTags = computed(() => collectKnownTags(fleet.workers));
const activeTokens = computed(() => new Set(parseSelectorTokens(selector.value)));
const matchedWorkers = computed(() => matchOnlineWorkers(fleet.workers, selector.value));
const outsideWorkspaceWorkers = computed(() =>
  matchedWorkers.value.filter((w) => Boolean(w.allow_outside_workspace))
);

const run = computed(() => bulkStore.activeRun);

const totalWorkers = computed(() => run.value?.rows.length ?? 0);

const finishedWorkers = computed(() => {
  if (!run.value) return 0;
  let count = 0;
  for (const row of run.value.rows) {
    if (row.status !== 'queued' && row.status !== 'running') {
      count += 1;
    }
  }
  return count;
});

const progressPct = computed(() => {
  if (totalWorkers.value === 0) return run.value?.done ? 100 : 0;
  return Math.min(100, Math.round((finishedWorkers.value / totalWorkers.value) * 100));
});

const inFlightCounts = computed(() => {
  let queued = 0;
  let running = 0;
  if (run.value) {
    for (const row of run.value.rows) {
      if (row.status === 'queued') queued += 1;
      else if (row.status === 'running') running += 1;
    }
  }
  return { queued, running };
});

interface CountChip {
  key: string;
  label: string;
  count: number;
  toneClass: string;
}

const countChips = computed<CountChip[]>(() => {
  const current = run.value;
  if (!current) return [];
  const c: BulkCounts = current.counts;
  const chips: CountChip[] = [];

  if (!current.done && inFlightCounts.value.running > 0) {
    chips.push({
      key: 'running',
      label: 'running',
      count: inFlightCounts.value.running,
      toneClass: 'tone-blue',
    });
  }
  if (!current.done && inFlightCounts.value.queued > 0) {
    chips.push({
      key: 'queued',
      label: 'queued',
      count: inFlightCounts.value.queued,
      toneClass: 'tone-slate',
    });
  }

  const defs: Array<{ key: keyof BulkCounts; label: string; toneClass: string; always?: boolean }> = [
    { key: 'ok', label: 'ok', toneClass: 'tone-emerald', always: true },
    { key: 'failed', label: 'failed', toneClass: 'tone-rose' },
    { key: 'timeout', label: 'timeout', toneClass: 'tone-amber' },
    { key: 'cancelled', label: 'cancelled', toneClass: 'tone-slate' },
    { key: 'denied', label: 'denied', toneClass: 'tone-rose' },
    { key: 'busy', label: 'busy', toneClass: 'tone-amber' },
    { key: 'offline', label: 'offline', toneClass: 'tone-rose' },
  ];

  for (const def of defs) {
    const val = c[def.key] ?? 0;
    if (val > 0 || (def.always && current.done)) {
      chips.push({
        key: def.key,
        label: def.label,
        count: val,
        toneClass: def.toneClass,
      });
    }
  }
  return chips;
});

watch(
  () => run.value?.bulkId,
  () => {
    expandedWorkers.value = new Set();
  }
);

onMounted(() => {
  if (!session.canOperate) return;
  void fleet.refreshWorkers();
  void bulkStore.loadRecent();
  const runId = typeof route.query.run === 'string' ? route.query.run.trim() : '';
  if (runId) {
    void bulkStore.openRun(runId);
  }
});

watch(
  () => route.query.run,
  (nextRun) => {
    if (!session.canOperate) return;
    const runId = typeof nextRun === 'string' ? nextRun.trim() : '';
    if (runId && bulkStore.activeRun?.bulkId !== runId) {
      void bulkStore.openRun(runId);
    }
  }
);

onBeforeUnmount(() => {
  bulkStore.closeStream();
});

function handleChipClick(token: string): void {
  selector.value = toggleSelectorToken(selector.value, token);
}

function toggleWorkerExpand(workerId: string): void {
  const next = new Set(expandedWorkers.value);
  if (next.has(workerId)) next.delete(workerId);
  else next.add(workerId);
  expandedWorkers.value = next;
}

function expandWorker(workerId: string): void {
  if (!expandedWorkers.value.has(workerId)) {
    expandedWorkers.value = new Set(expandedWorkers.value).add(workerId);
  }
}

function rowDurationLabel(row: BulkRowState): string {
  if (row.durationMs !== null) return formatDurationMs(row.durationMs);
  if (row.status === 'running') return 'Running...';
  return '—';
}

function summaryTotal(item: BulkSummary): number {
  const c = item.counts;
  return (
    (c.ok ?? 0) +
    (c.failed ?? 0) +
    (c.timeout ?? 0) +
    (c.cancelled ?? 0) +
    (c.denied ?? 0) +
    (c.busy ?? 0) +
    (c.offline ?? 0)
  );
}

function summaryFailed(item: BulkSummary): number {
  const c = item.counts;
  return (c.failed ?? 0) + (c.timeout ?? 0) + (c.denied ?? 0) + (c.busy ?? 0) + (c.offline ?? 0);
}

function groupHeaderText(workerCount: number, exitCode: number | null, status: string): string {
  const workerWord = workerCount === 1 ? 'worker' : 'workers';
  const exitPart = exitCode !== null && exitCode !== undefined ? `exit ${exitCode}` : 'exit —';
  return `${workerCount} ${workerWord} — ${exitPart} — ${status}`;
}

async function handleSubmit(): Promise<void> {
  if (!session.canOperate || bulkStore.submitting) return;
  const trimmedSelector = selector.value.trim();
  const trimmedCommand = command.value.trim();
  if (!trimmedSelector || !trimmedCommand) return;

  const matchCount = matchedWorkers.value.length;
  if (matchCount > 1) {
    const outsideNote =
      outsideWorkspaceWorkers.value.length > 0
        ? `\n\nWarning: ${outsideWorkspaceWorkers.value.length} matched worker(s) allow outside-workspace access.`
        : '';
    const confirmed = window.confirm(
      `Execute command on ${matchCount} online workers matching "${trimmedSelector}"?${outsideNote}`
    );
    if (!confirmed) return;
  }

  const req: BulkExecRequest = {
    selector: trimmedSelector,
    command: trimmedCommand,
  };
  const trimmedCwd = cwd.value.trim();
  if (trimmedCwd) req.cwd = trimmedCwd;

  const parsedTimeout = Number(timeoutSecs.value);
  if (timeoutSecs.value.trim() !== '' && Number.isFinite(parsedTimeout) && parsedTimeout > 0) {
    req.timeout_ms = Math.round(parsedTimeout * 1000);
  }

  const parsedMaxParallel = Number(maxParallel.value);
  if (Number.isFinite(parsedMaxParallel) && parsedMaxParallel >= 1) {
    req.max_parallel = Math.floor(parsedMaxParallel);
  }

  try {
    await bulkStore.submitBulk(req);
  } catch {
    // Error is shown in submitError and toast by the store.
  }
}

async function openHistoryRun(bulkId: string): Promise<void> {
  if (!session.canOperate) return;
  await bulkStore.openRun(bulkId);
  if (bulkStore.activeRun?.bulkId === bulkId && route.query.run !== bulkId) {
    void router.replace({ query: { ...route.query, run: bulkId } });
  }
}
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Bulk exec</h1>
        <p class="page-subtitle">
          Run a shell command across multiple online workers with bounded concurrency and grouped output.
        </p>
      </div>
      <div v-if="session.canOperate" class="page-actions">
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="bulkStore.loadingRecent"
          @click="bulkStore.loadRecent()"
        >
          {{ bulkStore.loadingRecent ? 'Refreshing...' : 'Refresh history' }}
        </button>
      </div>
    </header>

    <section v-if="!session.canOperate" class="card">
      <div class="alert-error">
        Operator or admin privileges are required to use Bulk exec.
      </div>
    </section>

    <div v-else class="bulk-layout">
      <div class="bulk-main-col">
        <!-- Dispatch Form -->
        <section class="card">
          <div class="card-head">
            <h2 class="card-title">New bulk command</h2>
            <div class="bulk-preview-badges">
              <span
                class="badge-subtle"
                :class="matchedWorkers.length > 0 ? 'badge-emerald' : 'badge-amber'"
                data-testid="bulk-match-preview"
              >
                matches {{ matchedWorkers.length }} online {{ matchedWorkers.length === 1 ? 'worker' : 'workers' }}
              </span>
              <span
                v-if="outsideWorkspaceWorkers.length > 0"
                class="badge-amber"
                :title="`Workers with allow_outside_workspace: ${outsideWorkspaceWorkers.map((w) => w.id).join(', ')}`"
                data-testid="bulk-outside-workspace-warning"
              >
                allow_outside_workspace ({{ outsideWorkspaceWorkers.length }})
              </span>
            </div>
          </div>

          <form class="bulk-form" @submit.prevent="handleSubmit()">
            <div class="field">
              <label class="field-label" for="bulk-selector">Selector</label>
              <input
                id="bulk-selector"
                v-model="selector"
                type="text"
                class="input mono"
                placeholder="all, tag:linux, worker-1"
                :disabled="bulkStore.submitting"
                required
              />
              <div class="bulk-chip-row" aria-label="Selector helper chips">
                <button
                  type="button"
                  class="bulk-helper-chip mono"
                  :class="{ 'bulk-helper-chip-active': activeTokens.has('all') }"
                  @click="handleChipClick('all')"
                >
                  all
                </button>
                <button
                  v-for="tag in knownTags"
                  :key="tag"
                  type="button"
                  class="bulk-helper-chip mono"
                  :class="{ 'bulk-helper-chip-active': activeTokens.has(`tag:${tag}`) }"
                  @click="handleChipClick(`tag:${tag}`)"
                >
                  tag:{{ tag }}
                </button>
              </div>
            </div>

            <div class="field">
              <label class="field-label" for="bulk-command">Command</label>
              <textarea
                id="bulk-command"
                v-model="command"
                class="input mono bulk-command-textarea"
                rows="3"
                placeholder="uname -a && uptime"
                :disabled="bulkStore.submitting"
                required
              ></textarea>
            </div>

            <div class="bulk-options-grid">
              <div class="field">
                <label class="field-label" for="bulk-cwd">Working directory (optional)</label>
                <input
                  id="bulk-cwd"
                  v-model="cwd"
                  type="text"
                  class="input mono"
                  placeholder="Default worker cwd"
                  :disabled="bulkStore.submitting"
                />
              </div>

              <div class="field">
                <label class="field-label" for="bulk-timeout">Timeout (s)</label>
                <input
                  id="bulk-timeout"
                  v-model="timeoutSecs"
                  type="number"
                  min="1"
                  step="1"
                  class="input mono"
                  placeholder="Optional"
                  :disabled="bulkStore.submitting"
                />
              </div>

              <div class="field">
                <label class="field-label" for="bulk-max-parallel">Max parallel</label>
                <input
                  id="bulk-max-parallel"
                  v-model.number="maxParallel"
                  type="number"
                  min="1"
                  step="1"
                  class="input mono"
                  :disabled="bulkStore.submitting"
                />
              </div>
            </div>

            <div v-if="bulkStore.submitError" class="alert-error">
              {{ bulkStore.submitError }}
            </div>

            <div class="bulk-form-footer">
              <span class="text-xs text-muted">
                Comma-separated union of <code class="mono">all</code>, <code class="mono">tag:&lt;t&gt;</code>, or exact worker ID.
              </span>
              <button
                type="submit"
                class="btn btn-primary"
                :disabled="bulkStore.submitting || !selector.trim() || !command.trim()"
              >
                {{ bulkStore.submitting ? 'Starting...' : 'Run bulk exec' }}
              </button>
            </div>
          </form>
        </section>

        <!-- Active / Selected Run -->
        <section v-if="bulkStore.loadingRun && !run" class="card">
          <div class="empty-state-sm">Loading bulk run...</div>
        </section>

        <section v-else-if="bulkStore.runError && !run" class="card">
          <div class="alert-error">{{ bulkStore.runError }}</div>
        </section>

        <template v-else-if="run">
          <!-- Run Header & Progress -->
          <section class="card bulk-run-header-card">
            <div class="bulk-run-top">
              <div class="bulk-run-title-wrap">
                <div class="bulk-run-id-row">
                  <span class="mono text-xs text-muted">{{ run.bulkId }}</span>
                  <StatusPill :status="run.done ? 'completed' : 'running'" :label="run.done ? 'done' : 'running'" />
                  <span v-if="!run.done" class="badge-subtle">
                    <span
                      class="stream-dot"
                      :class="bulkStore.sseConnected ? 'dot-live' : 'dot-off'"
                    ></span>
                    {{ bulkStore.sseConnected ? 'Live' : 'Reconnecting' }}
                  </span>
                </div>
                <pre class="bulk-run-command mono">{{ run.command }}</pre>
                <div class="bulk-run-meta text-xs text-muted">
                  <span>Selector: <code class="mono">{{ run.selector }}</code></span>
                  <span v-if="run.cwd">cwd: <code class="mono">{{ run.cwd }}</code></span>
                  <span>max parallel: <code class="mono">{{ run.maxParallel }}</code></span>
                  <span :title="formatTimestamp(run.startedMs)">Started {{ formatRelativeTime(run.startedMs) }}</span>
                  <span v-if="run.durationMs !== null" class="mono">Duration {{ formatDurationMs(run.durationMs) }}</span>
                </div>
              </div>

              <div v-if="!run.done" class="bulk-run-actions">
                <button
                  type="button"
                  class="btn btn-amber btn-sm"
                  :disabled="bulkStore.cancelling"
                  @click="bulkStore.cancelActive()"
                >
                  {{ bulkStore.cancelling ? 'Cancelling...' : 'Cancel run' }}
                </button>
              </div>
            </div>

            <div class="bulk-progress-wrap">
              <div class="bulk-progress-head text-xs">
                <span class="text-muted">Progress</span>
                <span class="mono">{{ finishedWorkers }} / {{ totalWorkers }} ({{ progressPct }}%)</span>
              </div>
              <div
                class="bulk-progress-track"
                role="progressbar"
                :aria-valuenow="finishedWorkers"
                aria-valuemin="0"
                :aria-valuemax="totalWorkers"
              >
                <div class="bulk-progress-fill" :style="{ width: `${progressPct}%` }"></div>
              </div>
            </div>

            <div v-if="countChips.length > 0" class="bulk-counts-row">
              <span
                v-for="chip in countChips"
                :key="chip.key"
                class="status-pill"
                :class="chip.toneClass"
              >
                <span>{{ chip.label }}:</span>
                <span class="mono">{{ chip.count }}</span>
              </span>
            </div>
          </section>

          <!-- Per-worker rows -->
          <section class="card">
            <div class="card-head">
              <h2 class="card-title">Workers ({{ run.rows.length }})</h2>
              <span class="text-xs text-muted">Click a row to inspect live output (512 KiB cap/worker)</span>
            </div>

            <div v-if="run.rows.length === 0" class="empty-state-sm">
              Waiting for worker rows...
            </div>

            <template v-else>
              <!-- Desktop Table -->
              <div class="table-wrap bulk-desktop-table">
                <table class="data-table">
                  <thead>
                    <tr>
                      <th>Worker</th>
                      <th>Status</th>
                      <th>Exit code</th>
                      <th>Duration</th>
                      <th>Bytes</th>
                      <th class="col-actions">Output</th>
                    </tr>
                  </thead>
                  <tbody>
                    <template v-for="row in run.rows" :key="row.worker">
                      <tr
                        class="tasks-row"
                        :class="{ 'tasks-row-expanded': expandedWorkers.has(row.worker) }"
                        @click="toggleWorkerExpand(row.worker)"
                      >
                        <td class="mono cell-primary">{{ row.worker }}</td>
                        <td>
                          <StatusPill :status="row.status" />
                        </td>
                        <td class="mono">
                          {{ row.exitCode !== null ? row.exitCode : '—' }}
                        </td>
                        <td class="mono">
                          {{ rowDurationLabel(row) }}
                        </td>
                        <td class="mono">
                          {{ formatBytes(row.bytes) }}
                          <span v-if="row.droppedBytes > 0" class="text-xs text-amber">
                            (-{{ formatBytes(row.droppedBytes) }})
                          </span>
                        </td>
                        <td class="col-actions">
                          <button
                            type="button"
                            class="btn btn-ghost btn-xs"
                            :aria-expanded="expandedWorkers.has(row.worker)"
                            @click.stop="toggleWorkerExpand(row.worker)"
                          >
                            {{ expandedWorkers.has(row.worker) ? 'Hide' : 'Show' }}
                          </button>
                        </td>
                      </tr>

                      <tr v-if="expandedWorkers.has(row.worker)" class="tasks-detail-row">
                        <td colspan="6" class="tasks-detail-cell">
                          <BulkWorkerOutput :row="row" />
                        </td>
                      </tr>
                    </template>
                  </tbody>
                </table>
              </div>

              <!-- Mobile Cards -->
              <div class="bulk-mobile-cards">
                <div v-for="row in run.rows" :key="row.worker" class="task-mobile-card">
                  <div
                    class="task-mobile-summary"
                    role="button"
                    tabindex="0"
                    :aria-expanded="expandedWorkers.has(row.worker)"
                    @click="toggleWorkerExpand(row.worker)"
                    @keydown.enter.prevent="toggleWorkerExpand(row.worker)"
                    @keydown.space.prevent="toggleWorkerExpand(row.worker)"
                  >
                    <div class="task-mobile-top">
                      <span class="mono cell-primary">{{ row.worker }}</span>
                      <StatusPill :status="row.status" />
                    </div>
                    <div class="task-mobile-meta mono">
                      <span>exit {{ row.exitCode !== null ? row.exitCode : '—' }}</span>
                      <span>{{ rowDurationLabel(row) }}</span>
                      <span>{{ formatBytes(row.bytes) }}</span>
                    </div>
                  </div>

                  <div v-if="expandedWorkers.has(row.worker)" class="task-mobile-detail">
                    <BulkWorkerOutput :row="row" />
                  </div>
                </div>
              </div>
            </template>
          </section>

          <!-- Grouped results -->
          <section v-if="run.done" class="card" data-testid="bulk-grouped-results">
            <div class="card-head">
              <h2 class="card-title">Grouped results</h2>
              <span class="text-xs text-muted">{{ run.groups.length }} {{ run.groups.length === 1 ? 'group' : 'groups' }}</span>
            </div>

            <div v-if="run.groups.length === 0" class="empty-state-sm">
              No grouped results reported for this run.
            </div>

            <div v-else class="bulk-groups-list">
              <article v-for="group in run.groups" :key="group.key" class="bulk-group-card">
                <header class="bulk-group-head">
                  <div class="bulk-group-title-wrap">
                    <span class="bulk-group-title">
                      {{ groupHeaderText(group.workers.length, group.exit_code, group.status) }}
                    </span>
                    <StatusPill :status="group.status" />
                  </div>
                  <span class="text-xs text-muted mono">{{ formatBytes(group.bytes) }}</span>
                </header>

                <div class="tag-list">
                  <button
                    v-for="workerId in group.workers"
                    :key="workerId"
                    type="button"
                    class="tag-chip mono bulk-worker-chip"
                    title="Expand worker row"
                    @click="expandWorker(workerId)"
                  >
                    {{ workerId }}
                  </button>
                </div>

                <pre v-if="group.sample" class="bulk-sample-pre mono">{{ group.sample }}</pre>
                <div v-else class="text-xs text-muted">(empty output)</div>
              </article>
            </div>
          </section>
        </template>

        <section v-else class="card">
          <div class="empty-state">
            Submit a command above or pick a recent run from the history sidebar to watch live per-worker output.
          </div>
        </section>
      </div>

      <!-- Recent runs sidebar -->
      <aside class="card bulk-history-sidebar" aria-label="Recent bulk runs">
        <div class="card-head">
          <h2 class="card-title">Recent runs</h2>
          <span class="badge-subtle">{{ bulkStore.recentBulks.length }}</span>
        </div>

        <div v-if="bulkStore.loadingRecent && bulkStore.recentBulks.length === 0" class="empty-state-sm">
          Loading recent runs...
        </div>
        <div v-else-if="bulkStore.recentBulks.length === 0" class="empty-state-sm">
          No bulk runs yet.
        </div>
        <div v-else class="bulk-history-list">
          <button
            v-for="item in bulkStore.recentBulks"
            :key="item.bulk_id"
            type="button"
            class="bulk-history-item"
            :class="{ 'bulk-history-item-active': run?.bulkId === item.bulk_id }"
            @click="openHistoryRun(item.bulk_id)"
          >
            <div class="bulk-history-top">
              <StatusPill :status="item.done ? 'completed' : 'running'" :label="item.done ? 'done' : 'running'" />
              <span class="text-xs text-muted" :title="formatTimestamp(item.started_ms)">
                {{ formatRelativeTime(item.started_ms) }}
              </span>
            </div>
            <div class="bulk-history-cmd mono">{{ item.command }}</div>
            <div class="bulk-history-meta text-xs text-muted">
              <span class="mono">{{ item.selector }}</span>
              <span class="mono">
                {{ item.counts.ok }} ok<template v-if="summaryFailed(item) > 0"> · {{ summaryFailed(item) }} err</template>
                <template v-if="summaryTotal(item) > 0"> ({{ summaryTotal(item) }})</template>
              </span>
            </div>
          </button>
        </div>
      </aside>
    </div>
  </div>
</template>
