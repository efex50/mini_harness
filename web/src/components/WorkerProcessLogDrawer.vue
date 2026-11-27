<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import StatusPill from '@/components/StatusPill.vue';
import { fetchWorkerLogs, fetchWorkerProcesses, killWorkerProcess } from '@/api/http';
import { formatTimestamp } from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { WorkerInventoryView, WorkerLogLine, WorkerProcess } from '@/types/api';

const POLL_INTERVAL_MS = 3000;
const LOG_BUFFER_MAX = 2000;

const props = defineProps<{
  workerId: string;
  worker: WorkerInventoryView | null;
}>();

const emit = defineEmits<{
  close: [];
}>();

const session = useSessionStore();
const toasts = useToastsStore();

const activeTab = ref<'processes' | 'logs'>('processes');

const processes = ref<WorkerProcess[]>([]);
const loadingProcesses = ref(false);
const killingKey = ref<string | null>(null);
const processesError = ref('');

const logs = ref<WorkerLogLine[]>([]);
const loadingLogs = ref(false);
const logsError = ref('');
const paused = ref(false);
const logFilter = ref('');
const lastTsMs = ref<number | undefined>(undefined);
const logListEl = ref<HTMLElement | null>(null);
const stickToBottom = ref(true);

let pollTimer: number | null = null;
let disposed = false;

const workerOnline = computed(() => props.worker?.online ?? true);

const filteredLogs = computed(() => {
  const q = logFilter.value.trim().toLowerCase();
  if (!q) return logs.value;
  return logs.value.filter(
    (l) => l.msg.toLowerCase().includes(q) || l.level.toLowerCase().includes(q)
  );
});

function procKey(p: WorkerProcess): string {
  return `${p.kind}:${p.id}`;
}

function canKill(p: WorkerProcess): boolean {
  if (p.kind === 'shell') return session.isAdmin;
  return session.canOperate;
}

function levelClass(level: string): string {
  const norm = level.toLowerCase();
  if (norm === 'error' || norm === 'err') return 'log-level-error';
  if (norm === 'warn' || norm === 'warning') return 'log-level-warn';
  return 'log-level-info';
}

function handleLogScroll(): void {
  const el = logListEl.value;
  if (!el) return;
  stickToBottom.value = el.scrollHeight - el.scrollTop - el.clientHeight < 48;
}

async function scrollLogsToBottom(force = false): Promise<void> {
  await nextTick();
  const el = logListEl.value;
  if (!el) return;
  if (force || stickToBottom.value) {
    el.scrollTop = el.scrollHeight;
  }
}

async function refreshProcesses(): Promise<void> {
  if (loadingProcesses.value || !workerOnline.value || disposed) return;
  loadingProcesses.value = true;
  processesError.value = '';
  try {
    const res = await fetchWorkerProcesses(props.workerId);
    if (!disposed) {
      processes.value = res.processes;
    }
  } catch (err) {
    if (!disposed) {
      processesError.value = err instanceof Error ? err.message : String(err);
    }
  } finally {
    loadingProcesses.value = false;
  }
}

async function refreshLogs(): Promise<void> {
  if (loadingLogs.value || !workerOnline.value || disposed) return;
  loadingLogs.value = true;
  logsError.value = '';
  try {
    const res = await fetchWorkerLogs(props.workerId, {
      since: lastTsMs.value,
      limit: 1000,
    });
    if (disposed) return;
    if (res.lines.length > 0) {
      const next = [...logs.value, ...res.lines];
      if (next.length > LOG_BUFFER_MAX) {
        next.splice(0, next.length - LOG_BUFFER_MAX);
      }
      logs.value = next;
      let maxTs = lastTsMs.value ?? 0;
      for (const line of res.lines) {
        if (line.ts_ms > maxTs) maxTs = line.ts_ms;
      }
      lastTsMs.value = maxTs;
      await scrollLogsToBottom(false);
    }
  } catch (err) {
    if (!disposed) {
      logsError.value = err instanceof Error ? err.message : String(err);
    }
  } finally {
    loadingLogs.value = false;
  }
}

async function killProcess(p: WorkerProcess): Promise<void> {
  if (!canKill(p) || killingKey.value !== null) return;
  if (!window.confirm(`Kill ${p.kind} "${p.id}" on worker ${props.workerId}?`)) return;
  const key = procKey(p);
  killingKey.value = key;
  try {
    const res = await killWorkerProcess(props.workerId, { kind: p.kind, id: p.id });
    if (res.killed) {
      toasts.pushToast('Process killed', `${p.kind} ${p.id}`, 'success');
    } else {
      toasts.pushToast('Not found', `${p.kind} ${p.id} already exited`, 'info');
    }
    await refreshProcesses();
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    toasts.pushToast('Kill failed', msg, 'error');
  } finally {
    killingKey.value = null;
  }
}

function togglePause(): void {
  paused.value = !paused.value;
  if (!paused.value && activeTab.value === 'logs') {
    void refreshLogs();
  }
}

function handleKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape') {
    emit('close');
  }
}

function resetAndLoad(): void {
  processes.value = [];
  processesError.value = '';
  logs.value = [];
  logsError.value = '';
  lastTsMs.value = undefined;
  stickToBottom.value = true;
  if (activeTab.value === 'processes') {
    void refreshProcesses();
  } else {
    void refreshLogs();
  }
}

watch(activeTab, (tab) => {
  if (tab === 'processes') {
    void refreshProcesses();
  } else {
    if (!paused.value) void refreshLogs();
    void scrollLogsToBottom(true);
  }
});

watch(
  () => props.workerId,
  () => {
    resetAndLoad();
  }
);

onMounted(() => {
  window.addEventListener('keydown', handleKeydown);
  resetAndLoad();
  pollTimer = window.setInterval(() => {
    if (!workerOnline.value) return;
    if (activeTab.value === 'processes') {
      void refreshProcesses();
    } else if (!paused.value) {
      void refreshLogs();
    }
  }, POLL_INTERVAL_MS);
});

onBeforeUnmount(() => {
  disposed = true;
  window.removeEventListener('keydown', handleKeydown);
  if (pollTimer !== null) {
    window.clearInterval(pollTimer);
    pollTimer = null;
  }
});
</script>

<template>
  <div class="console-backdrop" @click="emit('close')"></div>
  <aside
    class="console-drawer"
    role="dialog"
    aria-modal="true"
    :aria-label="`Processes and logs for ${workerId}`"
  >
    <header class="console-header">
      <div class="console-title-row">
        <div class="console-title-group">
          <h2 class="console-title mono">{{ workerId }}</h2>
          <StatusPill v-if="worker" :status="worker.status" />
          <span class="badge-subtle">Processes &amp; logs</span>
        </div>
        <div class="console-header-actions">
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            aria-label="Close drawer"
            @click="emit('close')"
          >
            Close
          </button>
        </div>
      </div>

      <div class="console-subbar">
        <div class="tab-bar" role="tablist">
          <button
            type="button"
            role="tab"
            :aria-selected="activeTab === 'processes'"
            class="tab-btn console-tab-btn"
            :class="{ 'tab-btn-active': activeTab === 'processes' }"
            data-testid="worker-processes-tab"
            @click="activeTab = 'processes'"
          >
            Processes
            <span class="badge-subtle">{{ processes.length }}</span>
          </button>
          <button
            type="button"
            role="tab"
            :aria-selected="activeTab === 'logs'"
            class="tab-btn console-tab-btn"
            :class="{ 'tab-btn-active': activeTab === 'logs' }"
            data-testid="worker-logs-tab"
            @click="activeTab = 'logs'"
          >
            Logs
            <span class="badge-subtle">{{ logs.length }}</span>
          </button>
        </div>
        <span class="text-xs text-muted">
          <template v-if="activeTab === 'logs' && paused">Paused</template>
          <template v-else>Auto-refresh 3s</template>
        </span>
      </div>

      <div v-if="!workerOnline" class="alert-error console-offline-alert">
        Worker is offline. Process and log inspection is unavailable until it reconnects.
      </div>
    </header>

    <div v-if="activeTab === 'processes'" class="console-body">
      <div class="process-log-toolbar">
        <button
          type="button"
          class="btn btn-secondary btn-xs"
          :disabled="!workerOnline || loadingProcesses"
          @click="refreshProcesses()"
        >
          {{ loadingProcesses ? 'Refreshing...' : 'Refresh' }}
        </button>
        <span v-if="processesError" class="text-xs log-level-error">{{ processesError }}</span>
      </div>

      <div v-if="processes.length === 0 && !loadingProcesses" class="empty-state">
        No active processes on this worker.
      </div>
      <div v-else-if="processes.length > 0" class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>Kind</th>
              <th>ID</th>
              <th>Started</th>
              <th>PID</th>
              <th>Summary</th>
              <th class="col-actions">Actions</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="p in processes" :key="procKey(p)" :data-testid="`proc-row-${p.kind}-${p.id}`">
              <td>
                <span class="badge-subtle mono">{{ p.kind }}</span>
              </td>
              <td class="mono text-xs">{{ p.id }}</td>
              <td class="text-xs">{{ formatTimestamp(p.started_ms) }}</td>
              <td class="mono text-xs">{{ p.pid !== null ? p.pid : '—' }}</td>
              <td class="mono text-xs proc-summary-cell">{{ p.summary || '—' }}</td>
              <td class="col-actions">
                <button
                  v-if="canKill(p)"
                  type="button"
                  class="btn btn-rose btn-xs"
                  :disabled="!workerOnline || killingKey === procKey(p)"
                  :data-testid="`kill-proc-${p.kind}-${p.id}`"
                  @click="killProcess(p)"
                >
                  {{ killingKey === procKey(p) ? 'Killing...' : 'Kill' }}
                </button>
                <span v-else class="text-xs text-muted">admin only</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div v-else ref="logListEl" class="console-body" @scroll="handleLogScroll">
      <div class="process-log-toolbar">
        <input
          v-model="logFilter"
          type="search"
          class="input input-search"
          placeholder="Filter logs..."
          aria-label="Filter logs"
        />
        <button
          type="button"
          class="btn btn-secondary btn-xs"
          data-testid="worker-logs-pause"
          @click="togglePause()"
        >
          {{ paused ? 'Resume' : 'Pause' }}
        </button>
        <button
          type="button"
          class="btn btn-secondary btn-xs"
          :disabled="!workerOnline || loadingLogs"
          @click="refreshLogs()"
        >
          {{ loadingLogs ? 'Loading...' : 'Refresh' }}
        </button>
        <span class="text-xs text-muted">{{ filteredLogs.length }} / {{ logs.length }}</span>
      </div>

      <div v-if="logsError" class="alert-error console-offline-alert">{{ logsError }}</div>

      <div v-if="filteredLogs.length === 0 && !loadingLogs" class="empty-state">
        No log lines match the current filter.
      </div>
      <div v-else class="worker-log-list mono" data-testid="worker-log-list">
        <div
          v-for="(line, idx) in filteredLogs"
          :key="`${line.ts_ms}-${idx}`"
          class="worker-log-row"
        >
          <span class="worker-log-ts">{{ formatTimestamp(line.ts_ms) }}</span>
          <span class="worker-log-lvl" :class="levelClass(line.level)">{{ line.level }}</span>
          <span class="worker-log-msg">{{ line.msg }}</span>
        </div>
      </div>
    </div>
  </aside>
</template>
