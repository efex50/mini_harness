<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { useRoute } from 'vue-router';
import { ApiError, fetchApprovals, resolveApproval } from '@/api/http';
import EnrollWorkerModal from '@/components/EnrollWorkerModal.vue';
import SecretCard from '@/components/SecretCard.vue';
import Sparkline from '@/components/Sparkline.vue';
import StatusPill from '@/components/StatusPill.vue';
import WorkerConsoleDrawer from '@/components/WorkerConsoleDrawer.vue';
import WorkerFilesDrawer from '@/components/WorkerFilesDrawer.vue';
import WorkerProcessLogDrawer from '@/components/WorkerProcessLogDrawer.vue';
import WorkerSessionsDrawer from '@/components/WorkerSessionsDrawer.vue';
import WorkerShellDrawer from '@/components/WorkerShellDrawer.vue';
import { formatDuration, formatRelativeTime, formatTimestamp } from '@/lib/format';
import { evaluateWorkerHealth, type EvaluatedWorkerHealth } from '@/lib/workerHealth';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import { useWorkerConsoleStore } from '@/stores/workerConsole';
import type {
  EnrollWorkerResponse,
  FleetApproval,
  WorkerControlAction,
  WorkerInventoryView,
} from '@/types/api';

const fleet = useFleetStore();
const session = useSessionStore();
const toasts = useToastsStore();
const consoleStore = useWorkerConsoleStore();

const pendingApprovals = ref<FleetApproval[]>([]);
const resolvingApprovalIds = ref<Set<string>>(new Set());

const statusFilter = ref<'all' | 'online' | 'offline' | 'mismatch'>('all');
const route = useRoute();
const query = ref('');
// The command palette links here as `/workers?q=<id>`.
watch(
  () => route.query.q,
  (q) => {
    if (typeof q === 'string') query.value = q;
  },
  { immediate: true }
);
const busyIds = ref<Set<string>>(new Set());
const nowSecs = ref(Math.floor(Date.now() / 1000));
let ticker: number | null = null;

const editingId = ref<string | null>(null);
const editExtra = ref('');
const editRemoved = ref('');
const editNotes = ref('');
const enrollModalOpen = ref(false);
const reactivateModal = ref<{ workerId: string; response: EnrollWorkerResponse } | null>(null);
const shellWorkerId = ref<string | null>(null);
const processesWorkerId = ref<string | null>(null);
const sessionsWorkerId = ref<string | null>(null);
const filesWorkerId = ref<string | null>(null);

onMounted(() => {
  void fleet.refreshWorkers();
  if (session.canOperate) {
    void refreshApprovals();
  }
  ticker = window.setInterval(() => {
    nowSecs.value = Math.floor(Date.now() / 1000);
    // Health samples arrive with heartbeats, which emit no fleet event.
    if (nowSecs.value % 15 === 0) {
      void fleet.refreshWorkers().catch(() => {});
    }
  }, 1000);
});

onBeforeUnmount(() => {
  if (ticker !== null) window.clearInterval(ticker);
  consoleStore.close();
  closeShell();
  closeProcesses();
  closeSessions();
  closeFiles();
});

const activeConsoleWorker = computed(() =>
  consoleStore.workerId
    ? fleet.workers.find((w) => w.id === consoleStore.workerId) ?? null
    : null
);

const activeShellWorker = computed(() =>
  shellWorkerId.value
    ? fleet.workers.find((w) => w.id === shellWorkerId.value) ?? null
    : null
);

const activeProcessesWorker = computed(() =>
  processesWorkerId.value
    ? fleet.workers.find((w) => w.id === processesWorkerId.value) ?? null
    : null
);

const activeSessionsWorker = computed(() =>
  sessionsWorkerId.value
    ? fleet.workers.find((w) => w.id === sessionsWorkerId.value) ?? null
    : null
);

const activeFilesWorker = computed(() =>
  filesWorkerId.value
    ? fleet.workers.find((w) => w.id === filesWorkerId.value) ?? null
    : null
);

function openConsole(w: WorkerInventoryView, tab: 'exec' | 'prompt' = 'exec'): void {
  if (!w.online || !session.canOperate) return;
  closeShell();
  closeProcesses();
  closeSessions();
  closeFiles();
  consoleStore.open(w.id, tab);
}

function openShell(w: WorkerInventoryView): void {
  if (!w.online || w.shell_pty !== true || !session.isAdmin) return;
  consoleStore.close();
  closeProcesses();
  closeSessions();
  closeFiles();
  shellWorkerId.value = w.id;
}

function closeShell(): void {
  shellWorkerId.value = null;
}

function openProcesses(w: WorkerInventoryView): void {
  if (!w.online || w.introspect !== true || !session.canOperate) return;
  consoleStore.close();
  closeShell();
  closeSessions();
  closeFiles();
  processesWorkerId.value = w.id;
}

function closeProcesses(): void {
  processesWorkerId.value = null;
}

function openSessions(w: WorkerInventoryView): void {
  if (!w.online || w.sessions === false || !session.canOperate) return;
  consoleStore.close();
  closeShell();
  closeProcesses();
  closeFiles();
  sessionsWorkerId.value = w.id;
}

function closeSessions(): void {
  sessionsWorkerId.value = null;
}

function openFiles(w: WorkerInventoryView): void {
  if (!w.online || w.files === false || !session.canOperate) return;
  consoleStore.close();
  closeShell();
  closeProcesses();
  closeSessions();
  filesWorkerId.value = w.id;
}

function closeFiles(): void {
  filesWorkerId.value = null;
}

const pendingWorkers = computed(() =>
  fleet.workers.filter((w) => w.approved === false)
);

const healthById = computed(() => {
  const map = new Map<string, EvaluatedWorkerHealth>();
  for (const w of fleet.workers) {
    map.set(w.id, evaluateWorkerHealth(w));
  }
  return map;
});

function healthFor(w: WorkerInventoryView): EvaluatedWorkerHealth {
  return healthById.value.get(w.id) ?? evaluateWorkerHealth(w);
}

const counts = computed(() => {
  const all = fleet.workers.length;
  const online = fleet.workers.filter((w) => w.online).length;
  const mismatch = fleet.workers.filter((w) => w.version_mismatch).length;
  return { all, online, offline: all - online, mismatch };
});

const filtered = computed(() => {
  const q = query.value.trim().toLowerCase();
  return fleet.workers.filter((w) => {
    if (statusFilter.value === 'online' && !w.online) return false;
    if (statusFilter.value === 'offline' && w.online) return false;
    if (statusFilter.value === 'mismatch' && !w.version_mismatch) return false;
    if (!q) return true;
    return [w.id, w.hostname, w.os, w.arch, w.version, w.notes, w.last_peer, ...w.tags]
      .join(' ')
      .toLowerCase()
      .includes(q);
  });
});

function offlineFor(w: WorkerInventoryView): string {
  return formatDuration(Math.max(0, nowSecs.value - w.last_seen));
}

function splitList(raw: string): string[] {
  return raw
    .split(/[\s,]+/)
    .map((t) => t.trim())
    .filter((t) => t.length > 0);
}

function startEdit(w: WorkerInventoryView): void {
  editingId.value = w.id;
  editExtra.value = w.extra_tags.join(', ');
  editRemoved.value = w.removed_tags.join(', ');
  editNotes.value = w.notes;
}

function cancelEdit(): void {
  editingId.value = null;
}

async function withBusy(id: string, fn: () => Promise<void>): Promise<void> {
  if (busyIds.value.has(id)) return;
  busyIds.value = new Set(busyIds.value).add(id);
  try {
    await fn();
  } catch {
    // Errors are surfaced as toasts by the store.
  } finally {
    const next = new Set(busyIds.value);
    next.delete(id);
    busyIds.value = next;
  }
}

async function saveEdit(w: WorkerInventoryView): Promise<void> {
  if (!session.canOperate) return;
  await withBusy(w.id, async () => {
    await fleet.patchWorker(
      w.id,
      session.isAdmin
        ? {
            extra_tags: splitList(editExtra.value),
            removed_tags: splitList(editRemoved.value),
            notes: editNotes.value,
          }
        : { notes: editNotes.value },
    );
    editingId.value = null;
  });
}

async function control(w: WorkerInventoryView, action: WorkerControlAction): Promise<void> {
  if (action === 'shutdown' || action === 'restart') {
    if (!session.isAdmin) return;
    if (!window.confirm(`${action} worker ${w.id}? Running tasks will be cancelled.`)) return;
  } else if (!session.canOperate) {
    return;
  }
  await withBusy(w.id, () => fleet.controlWorker(w.id, action));
}

async function forget(w: WorkerInventoryView): Promise<void> {
  if (!session.isAdmin) return;
  if (!window.confirm(`Forget offline worker ${w.id}? Its tags override and notes are deleted.`)) {
    return;
  }
  await withBusy(w.id, () => fleet.forgetWorker(w.id));
}

async function approve(w: WorkerInventoryView): Promise<void> {
  if (!session.isAdmin) return;
  await withBusy(w.id, () => fleet.approveWorker(w.id));
}

async function refreshApprovals(): Promise<void> {
  if (!session.canOperate) {
    pendingApprovals.value = [];
    return;
  }
  try {
    const res = await fetchApprovals();
    pendingApprovals.value = res.approvals ?? [];
  } catch {
    // Keep existing list on transient errors.
  }
}

async function refreshView(): Promise<void> {
  await Promise.all([fleet.refreshAll(), refreshApprovals()]);
}

function canResolveFleetApproval(approval: FleetApproval): boolean {
  if (!session.canOperate) return false;
  if (approval.owner.kind === 'ctl') return session.isAdmin;
  return true;
}

async function handleFleetApproval(approval: FleetApproval, allow: boolean): Promise<void> {
  if (!canResolveFleetApproval(approval)) return;
  const next = new Set(resolvingApprovalIds.value);
  next.add(approval.approval_id);
  resolvingApprovalIds.value = next;
  try {
    await resolveApproval(approval.approval_id, allow);
    pendingApprovals.value = pendingApprovals.value.filter(
      (a) => a.approval_id !== approval.approval_id
    );
    toasts.pushToast(
      allow ? 'Approval granted' : 'Approval denied',
      `${approval.title} on ${approval.worker_id}`,
      allow ? 'success' : 'info'
    );
  } catch (err) {
    if (err instanceof ApiError && err.status === 404) {
      pendingApprovals.value = pendingApprovals.value.filter(
        (a) => a.approval_id !== approval.approval_id
      );
      toasts.pushToast('Approval unavailable', 'approval expired or already resolved', 'warning');
    } else {
      const msg = err instanceof Error ? err.message : 'Could not submit decision';
      toasts.pushToast('Approval failed', msg, 'error');
      await refreshApprovals();
    }
  } finally {
    const after = new Set(resolvingApprovalIds.value);
    after.delete(approval.approval_id);
    resolvingApprovalIds.value = after;
  }
}

function openWorkerConsoleById(workerId: string, tab: 'exec' | 'prompt' = 'exec'): void {
  const w = fleet.workers.find((item) => item.id === workerId);
  if (w) openConsole(w, tab);
}

async function reject(w: WorkerInventoryView): Promise<void> {
  if (!session.isAdmin) return;
  if (!window.confirm(`Reject pending worker ${w.id}? It will be disconnected and removed.`)) {
    return;
  }
  await withBusy(w.id, () => fleet.rejectWorker(w.id));
}

async function freezeIdentity(w: WorkerInventoryView): Promise<void> {
  if (!session.isAdmin || !w.has_identity) return;
  await withBusy(w.id, async () => {
    await fleet.freezeWorker(w.id);
  });
}

async function unfreezeIdentity(w: WorkerInventoryView): Promise<void> {
  if (!session.isAdmin || !w.has_identity) return;
  await withBusy(w.id, async () => {
    await fleet.unfreezeWorker(w.id);
  });
}

async function revokeIdentity(w: WorkerInventoryView): Promise<void> {
  if (!session.isAdmin || !w.has_identity) return;
  if (
    !window.confirm(
      `Revoke Ed25519 identity for worker ${w.id}? It will be disconnected and must be re-activated to reconnect.`
    )
  ) {
    return;
  }
  await withBusy(w.id, async () => {
    await fleet.revokeWorker(w.id);
  });
}

async function reactivateIdentity(w: WorkerInventoryView): Promise<void> {
  if (!session.isAdmin || !w.has_identity) return;
  await withBusy(w.id, async () => {
    const response = await fleet.reactivateWorker(w.id);
    reactivateModal.value = { workerId: w.id, response };
  });
}

function closeReactivateModal(): void {
  reactivateModal.value = null;
}
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Workers</h1>
        <p class="page-subtitle">
          Every worker that ever connected, including offline ones.
          <span v-if="fleet.serverVersion">
            Server version <span class="mono">{{ fleet.serverVersion }}</span>.
          </span>
        </p>
        <p v-if="!fleet.inventoryPersistent" class="perm-note">
          Inventory is kept in memory only (no token store configured); it is lost on restart.
        </p>
        <p v-if="!session.canOperate" class="perm-note">
          Read-only: editing notes and lifecycle actions require operator; editing tags requires admin.
        </p>
      </div>
      <div class="page-actions">
        <button
          v-if="session.isAdmin"
          type="button"
          class="btn btn-primary btn-sm"
          data-testid="add-worker-btn"
          @click="enrollModalOpen = true"
        >
          Add worker
        </button>
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="fleet.loading"
          @click="refreshView()"
        >
          {{ fleet.loading ? 'Refreshing...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <section
      v-if="pendingWorkers.length > 0"
      class="card pending-approval-card"
      data-testid="pending-approval-section"
    >
      <div class="card-head">
        <div class="pending-head-title">
          <h2 class="card-title">Pending approval</h2>
          <span class="badge-amber">{{ pendingWorkers.length }}</span>
        </div>
        <span class="text-xs text-muted">Enrolled workers awaiting administrator approval.</span>
      </div>
      <div class="pending-list">
        <div
          v-for="pw in pendingWorkers"
          :key="pw.id"
          class="pending-row"
          :data-testid="`pending-worker-${pw.id}`"
        >
          <div class="pending-info">
            <div class="pending-id-line">
              <strong class="mono">{{ pw.id }}</strong>
              <span class="badge-subtle badge-amber">pending approval</span>
              <span v-if="pw.hostname" class="text-xs text-muted">{{ pw.hostname }}</span>
            </div>
            <div class="text-xs text-muted">
              <span v-if="pw.os || pw.arch">{{ [pw.os, pw.arch].filter(Boolean).join('/') }} · </span>
              <span v-if="pw.last_peer" class="mono">{{ pw.last_peer }} · </span>
              <span>pending {{ formatRelativeTime(pw.pending_since ?? pw.first_seen) }}</span>
            </div>
            <div v-if="pw.tags.length > 0" class="tag-list pending-tags">
              <span v-for="tag in pw.tags" :key="tag" class="tag-chip">{{ tag }}</span>
            </div>
          </div>
          <div v-if="session.isAdmin" class="action-row">
            <button
              type="button"
              class="btn btn-emerald btn-xs"
              :disabled="busyIds.has(pw.id)"
              @click="approve(pw)"
            >
              Approve
            </button>
            <button
              type="button"
              class="btn btn-rose btn-xs"
              :disabled="busyIds.has(pw.id)"
              @click="reject(pw)"
            >
              Reject
            </button>
          </div>
          <span v-else class="text-xs text-muted">Admin only</span>
        </div>
      </div>
    </section>

    <section
      v-if="session.canOperate && pendingApprovals.length > 0"
      class="card pending-approval-card"
      data-testid="pending-tool-approvals-section"
    >
      <div class="card-head">
        <div class="pending-head-title">
          <h2 class="card-title">Pending tool approvals</h2>
          <span class="badge-amber">{{ pendingApprovals.length }}</span>
        </div>
        <span class="text-xs text-muted">Remote worker tool permissions awaiting decision.</span>
      </div>
      <div class="pending-list">
        <div
          v-for="ap in pendingApprovals"
          :key="ap.approval_id"
          class="pending-row"
          :data-testid="`pending-approval-${ap.approval_id}`"
        >
          <div class="pending-info">
            <div class="pending-id-line">
              <strong class="mono">{{ ap.title }}</strong>
              <span v-if="ap.kind" class="badge-subtle">{{ ap.kind }}</span>
              <span class="badge-subtle mono">{{ ap.worker_id }}</span>
              <span v-if="ap.owner.kind === 'ctl'" class="badge-subtle badge-amber">ctl</span>
            </div>
            <div v-if="ap.summary" class="text-xs text-muted">{{ ap.summary }}</div>
            <div class="text-xs text-muted">
              <span class="mono">task {{ ap.task_id }} · </span>
              <span>requested {{ formatRelativeTime(ap.created_ms) }}</span>
            </div>
          </div>
          <div v-if="canResolveFleetApproval(ap)" class="action-row">
            <button
              type="button"
              class="btn btn-emerald btn-xs"
              :disabled="resolvingApprovalIds.has(ap.approval_id)"
              @click="handleFleetApproval(ap, true)"
            >
              Approve
            </button>
            <button
              type="button"
              class="btn btn-rose btn-xs"
              :disabled="resolvingApprovalIds.has(ap.approval_id)"
              @click="handleFleetApproval(ap, false)"
            >
              Deny
            </button>
            <button
              type="button"
              class="btn btn-secondary btn-xs"
              @click="openWorkerConsoleById(ap.worker_id)"
            >
              Console
            </button>
          </div>
          <span v-else class="text-xs text-muted">Admin only</span>
        </div>
      </div>
    </section>

    <div class="toolbar-row">
      <div class="filter-tabs" role="tablist" aria-label="Filter workers by status">
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': statusFilter === 'all' }"
          @click="statusFilter = 'all'"
        >
          All ({{ counts.all }})
        </button>
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': statusFilter === 'online' }"
          @click="statusFilter = 'online'"
        >
          Online ({{ counts.online }})
        </button>
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': statusFilter === 'offline' }"
          @click="statusFilter = 'offline'"
        >
          Offline ({{ counts.offline }})
        </button>
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': statusFilter === 'mismatch' }"
          @click="statusFilter = 'mismatch'"
        >
          Version mismatch ({{ counts.mismatch }})
        </button>
      </div>
      <input
        v-model="query"
        type="search"
        class="input input-search"
        placeholder="Filter by id, host, tag, version, notes..."
      />
    </div>

    <section class="card">
      <div v-if="filtered.length === 0" class="empty-state">No workers match the current filter.</div>
      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>Worker</th>
              <th>Status</th>
              <th>Health</th>
              <th>Version</th>
              <th>Tags</th>
              <th>Notes</th>
              <th>History</th>
              <th class="col-actions">Actions</th>
            </tr>
          </thead>
          <tbody>
            <template v-for="w in filtered" :key="w.id">
              <tr :data-testid="`worker-row-${w.id}`">
                <td>
                  <div class="cell-primary">{{ w.id }}</div>
                  <div class="cell-sub">{{ w.hostname }}</div>
                  <div class="cell-sub">{{ [w.os, w.arch].filter(Boolean).join('/') }}</div>
                  <div class="cell-sub action-row" style="margin-top: 4px; flex-wrap: wrap">
                    <span
                      v-if="w.has_identity"
                      class="badge-subtle badge-emerald"
                      title="Worker authenticates with an Ed25519 keypair"
                      :data-testid="`worker-identity-badge-${w.id}`"
                    >Ed25519</span>
                    <span
                      v-else
                      class="badge-subtle"
                      title="Legacy shared-token worker without per-worker Ed25519 identity"
                      :data-testid="`worker-identity-badge-${w.id}`"
                    >legacy</span>
                    <span
                      v-if="w.has_identity && w.identity_status === 'frozen'"
                      class="badge-subtle badge-amber"
                      :data-testid="`worker-identity-status-${w.id}`"
                    >frozen</span>
                    <span
                      v-else-if="w.has_identity && w.identity_status === 'revoked'"
                      class="badge-subtle badge-rose"
                      :data-testid="`worker-identity-status-${w.id}`"
                    >revoked</span>
                  </div>
                  <div v-if="w.activated_by_token_name" class="cell-sub">
                    via <span class="mono">{{ w.activated_by_token_name }}</span>
                  </div>
                </td>
                <td>
                  <StatusPill :status="w.status" />
                  <div v-if="w.approved === false" class="cell-sub">
                    <span class="badge-subtle badge-amber">pending approval</span>
                  </div>
                  <div v-if="w.draining" class="cell-sub">
                    <span class="badge-subtle badge-amber">draining</span>
                  </div>
                  <div v-if="w.allow_outside_workspace" class="cell-sub">
                    <span
                      class="badge-subtle badge-amber"
                      title="Worker allows file and command access outside its workspace"
                    >outside-ws</span>
                  </div>
                  <div v-if="!w.online" class="cell-sub">offline for {{ offlineFor(w) }}</div>
                  <div v-else class="cell-sub mono">
                    {{ w.rtt_ms !== null ? `${w.rtt_ms}ms` : '—' }} · tasks {{ w.active_tasks }}
                  </div>
                </td>
                <td class="health-cell">
                  <template v-if="healthFor(w).level">
                    <div class="health-head">
                      <span
                        class="health-badge"
                        :class="`health-${healthFor(w).level}`"
                        :title="healthFor(w).tooltip"
                        :data-testid="`worker-health-${w.id}`"
                      >{{ healthFor(w).level }}</span>
                      <span v-if="healthFor(w).loadLabel" class="mono text-xs" title="Load (1m) / CPUs">
                        {{ healthFor(w).loadLabel }}
                      </span>
                    </div>
                    <div
                      v-if="healthFor(w).memUsedPct !== null"
                      class="health-mem-row"
                      :title="healthFor(w).memDetail ?? undefined"
                    >
                      <div class="health-bar-track">
                        <div
                          class="health-bar-fill"
                          :class="`health-fill-${healthFor(w).level}`"
                          :style="{ width: `${healthFor(w).memUsedPct}%` }"
                        ></div>
                      </div>
                      <span class="mono text-xs text-muted">{{ healthFor(w).memUsedPct }}%</span>
                    </div>
                    <div
                      v-if="healthFor(w).diskFreeLabel || healthFor(w).uptimeLabel"
                      class="cell-sub mono health-meta"
                    >
                      <span v-if="healthFor(w).diskFreeLabel" title="Disk free">{{ healthFor(w).diskFreeLabel }}</span>
                      <span v-if="healthFor(w).diskFreeLabel && healthFor(w).uptimeLabel"> · </span>
                      <span v-if="healthFor(w).uptimeLabel" title="Uptime">up {{ healthFor(w).uptimeLabel }}</span>
                    </div>
                    <div
                      v-if="(w.health_history?.length ?? 0) > 1"
                      :data-testid="`worker-sparklines-${w.id}`"
                    >
                      <Sparkline label="cpu" :values="w.health_history!.map((s) => s.cpu_load)" />
                      <Sparkline label="mem" :values="w.health_history!.map((s) => s.mem_pct)" />
                      <Sparkline label="disk" :values="w.health_history!.map((s) => s.disk_pct)" />
                    </div>
                  </template>
                  <span v-else class="text-muted text-xs">—</span>
                </td>
                <td>
                  <div class="mono text-sm">{{ w.version || '—' }}</div>
                  <div v-if="w.version_mismatch" class="cell-sub">
                    <span
                      class="badge-subtle badge-amber"
                      :title="`Server is ${fleet.serverVersion}`"
                      data-testid="version-mismatch"
                    >version mismatch</span>
                  </div>
                </td>
                <td>
                  <div v-if="w.tags.length > 0" class="tag-list">
                    <span
                      v-for="tag in w.tags"
                      :key="tag"
                      class="tag-chip"
                      :title="w.extra_tags.includes(tag) ? 'Added by admin' : 'From worker'"
                    >{{ tag }}{{ w.extra_tags.includes(tag) ? ' +' : '' }}</span>
                  </div>
                  <span v-else class="text-muted text-xs">—</span>
                </td>
                <td class="text-sm notes-cell">
                  <span v-if="w.notes">{{ w.notes }}</span>
                  <span v-else class="text-muted text-xs">—</span>
                </td>
                <td class="text-xs">
                  <div>first seen {{ formatTimestamp(w.first_seen) }}</div>
                  <div>last seen {{ formatTimestamp(w.last_seen) }}</div>
                  <div class="mono">peer {{ w.last_peer || '—' }}</div>
                  <div>total up {{ formatDuration(w.total_connected_secs) }}</div>
                  <div v-if="!w.online && w.last_disconnect_reason" class="text-muted">
                    left: {{ w.last_disconnect_reason }}
                  </div>
                </td>
                <td class="col-actions">
                  <div class="action-stack">
                    <template v-if="w.approved === false && session.isAdmin">
                      <button
                        type="button"
                        class="btn btn-emerald btn-xs"
                        :disabled="busyIds.has(w.id)"
                        @click="approve(w)"
                      >Approve</button>
                      <button
                        type="button"
                        class="btn btn-rose btn-xs"
                        :disabled="busyIds.has(w.id)"
                        @click="reject(w)"
                      >Reject</button>
                    </template>
                    <button
                      v-if="w.online && session.canOperate"
                      type="button"
                      class="btn btn-primary btn-xs"
                      :data-testid="`worker-console-${w.id}`"
                      @click="openConsole(w)"
                    >
                      Console
                    </button>
                    <button
                      v-if="w.online && w.shell_pty === true && session.isAdmin"
                      type="button"
                      class="btn btn-secondary btn-xs"
                      :data-testid="`worker-shell-${w.id}`"
                      @click="openShell(w)"
                    >
                      Shell
                    </button>
                    <button
                      v-if="w.online && w.introspect === true && session.canOperate"
                      type="button"
                      class="btn btn-secondary btn-xs"
                      :data-testid="`worker-processes-${w.id}`"
                      @click="openProcesses(w)"
                    >
                      Processes &amp; logs
                    </button>
                    <button
                      v-if="w.online && w.sessions !== false && session.canOperate"
                      type="button"
                      class="btn btn-secondary btn-xs"
                      :data-testid="`worker-sessions-${w.id}`"
                      @click="openSessions(w)"
                    >
                      Sessions
                    </button>
                    <button
                      v-if="w.online && w.files !== false && session.canOperate"
                      type="button"
                      class="btn btn-secondary btn-xs"
                      :data-testid="`worker-files-${w.id}`"
                      @click="openFiles(w)"
                    >
                      Files
                    </button>
                    <button
                      v-if="session.canOperate"
                      type="button"
                      class="btn btn-secondary btn-xs"
                      :disabled="busyIds.has(w.id)"
                      @click="editingId === w.id ? cancelEdit() : startEdit(w)"
                    >
                      {{ editingId === w.id ? 'Close' : 'Edit' }}
                    </button>
                    <template v-if="w.online && w.control && session.canOperate">
                      <button
                        v-if="!w.draining"
                        type="button"
                        class="btn btn-amber btn-xs"
                        :disabled="busyIds.has(w.id)"
                        @click="control(w, 'drain')"
                      >Drain</button>
                      <button
                        v-else
                        type="button"
                        class="btn btn-emerald btn-xs"
                        :disabled="busyIds.has(w.id)"
                        @click="control(w, 'undrain')"
                      >Undrain</button>
                      <template v-if="session.isAdmin">
                        <button
                          type="button"
                          class="btn btn-secondary btn-xs"
                          :disabled="busyIds.has(w.id)"
                          title="Exit; a supervisor must start the worker again"
                          @click="control(w, 'restart')"
                        >Restart</button>
                        <button
                          type="button"
                          class="btn btn-rose btn-xs"
                          :disabled="busyIds.has(w.id)"
                          @click="control(w, 'shutdown')"
                        >Shutdown</button>
                      </template>
                    </template>
                    <span
                      v-else-if="w.online && !w.control"
                      class="text-xs text-muted"
                      title="Worker is old or was not started with --allow-remote-control"
                    >no remote control</span>
                    <button
                      v-if="!w.online && session.isAdmin"
                      type="button"
                      class="btn btn-rose btn-xs"
                      :disabled="busyIds.has(w.id)"
                      @click="forget(w)"
                    >Forget</button>
                    <template v-if="w.has_identity && session.isAdmin">
                      <button
                        v-if="(w.identity_status ?? 'active') === 'active'"
                        type="button"
                        class="btn btn-amber btn-xs"
                        :disabled="busyIds.has(w.id)"
                        :data-testid="`worker-freeze-${w.id}`"
                        @click="freezeIdentity(w)"
                      >Freeze</button>
                      <button
                        v-if="w.identity_status === 'frozen'"
                        type="button"
                        class="btn btn-emerald btn-xs"
                        :disabled="busyIds.has(w.id)"
                        :data-testid="`worker-unfreeze-${w.id}`"
                        @click="unfreezeIdentity(w)"
                      >Unfreeze</button>
                      <button
                        v-if="w.identity_status !== 'revoked'"
                        type="button"
                        class="btn btn-rose btn-xs"
                        :disabled="busyIds.has(w.id)"
                        :data-testid="`worker-revoke-${w.id}`"
                        @click="revokeIdentity(w)"
                      >Revoke</button>
                      <button
                        type="button"
                        class="btn btn-secondary btn-xs"
                        :disabled="busyIds.has(w.id)"
                        :data-testid="`worker-reactivate-${w.id}`"
                        @click="reactivateIdentity(w)"
                      >Re-activate</button>
                    </template>
                  </div>
                </td>
              </tr>
              <tr v-if="editingId === w.id" class="edit-row">
                <td colspan="8">
                  <form class="worker-edit-form" @submit.prevent="saveEdit(w)">
                    <div v-if="session.isAdmin" class="field-group">
                      <label class="field-label" :for="`extra-${w.id}`">Extra tags</label>
                      <input :id="`extra-${w.id}`" v-model="editExtra" class="input" type="text" placeholder="prod, rack-4" />
                    </div>
                    <div v-if="session.isAdmin" class="field-group">
                      <label class="field-label" :for="`removed-${w.id}`">Hidden worker tags</label>
                      <input
                        :id="`removed-${w.id}`"
                        v-model="editRemoved"
                        class="input"
                        type="text"
                        :placeholder="w.hello_tags.join(', ') || 'tags reported by the worker'"
                      />
                    </div>
                    <div class="field-group field-grow">
                      <label class="field-label" :for="`notes-${w.id}`">Notes</label>
                      <textarea :id="`notes-${w.id}`" v-model="editNotes" class="input" rows="2" maxlength="2000"></textarea>
                    </div>
                    <div class="edit-actions">
                      <button type="submit" class="btn btn-primary btn-sm" :disabled="busyIds.has(w.id)">Save</button>
                      <button type="button" class="btn btn-ghost btn-sm" @click="cancelEdit()">Cancel</button>
                    </div>
                  </form>
                </td>
              </tr>
            </template>
          </tbody>
        </table>
      </div>
    </section>

    <WorkerConsoleDrawer
      v-if="consoleStore.workerId"
      :worker="activeConsoleWorker"
      @close="consoleStore.close(); refreshApprovals()"
    />

    <WorkerShellDrawer
      v-if="shellWorkerId"
      :key="shellWorkerId"
      :worker-id="shellWorkerId"
      :worker="activeShellWorker"
      @close="closeShell()"
    />

    <WorkerProcessLogDrawer
      v-if="processesWorkerId"
      :key="processesWorkerId"
      :worker-id="processesWorkerId"
      :worker="activeProcessesWorker"
      @close="closeProcesses()"
    />

    <WorkerSessionsDrawer
      v-if="sessionsWorkerId"
      :key="sessionsWorkerId"
      :worker-id="sessionsWorkerId"
      :worker="activeSessionsWorker"
      @close="closeSessions()"
      @open-console="openWorkerConsoleById($event, 'prompt')"
    />

    <WorkerFilesDrawer
      v-if="filesWorkerId"
      :key="filesWorkerId"
      :worker-id="filesWorkerId"
      :worker="activeFilesWorker"
      @close="closeFiles()"
    />

    <EnrollWorkerModal
      v-if="enrollModalOpen"
      @close="enrollModalOpen = false"
    />

    <div
      v-if="reactivateModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-labelledby="reactivate-modal-title"
      data-testid="reactivate-worker-modal"
      @click.self="closeReactivateModal"
      @keydown.esc="closeReactivateModal"
    >
      <div class="modal-card modal-card-wide">
        <div class="modal-head">
          <div>
            <h2 id="reactivate-modal-title" class="modal-title">
              Re-activate worker {{ reactivateModal.workerId }}
            </h2>
            <p class="modal-subtitle">
              One-time reactivation command to issue a new Ed25519 identity for this worker.
            </p>
          </div>
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            aria-label="Close modal"
            @click="closeReactivateModal"
          >
            &times;
          </button>
        </div>
        <div class="modal-body">
          <SecretCard
            :id="reactivateModal.response.token.id"
            :name="reactivateModal.response.token.name"
            :role="String(reactivateModal.response.token.role)"
            :secret="reactivateModal.response.command"
            title="One-time Reactivation Command"
            copy-label="Copy Command"
            :hint="reactivateModal.response.expires_at == null ? 'Shown only once. Never expires (DEBUG unlimited).' : `Shown only once. Expires at ${formatTimestamp(reactivateModal.response.expires_at)} unless used.`"
          />
          <p class="text-xs text-amber enroll-warning">
            Run this command on <span class="mono">{{ reactivateModal.workerId }}</span> to rotate/re-activate its Ed25519 keypair. The secret cannot be retrieved after closing this dialog.
          </p>
          <div class="modal-footer">
            <button type="button" class="btn btn-primary btn-sm" @click="closeReactivateModal">
              Done
            </button>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.notes-cell {
  max-width: 18rem;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}
.action-stack {
  display: flex;
  flex-wrap: wrap;
  gap: 0.35rem;
  justify-content: flex-end;
}
.worker-edit-form {
  display: flex;
  flex-wrap: wrap;
  gap: 0.75rem;
  align-items: flex-end;
}
.edit-actions {
  display: flex;
  gap: 0.5rem;
}
</style>
