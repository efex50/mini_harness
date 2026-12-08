<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import StatusPill from '@/components/StatusPill.vue';
import { apiInventory, apiInventoryCsvUrl, apiRefreshWorkerInventory } from '@/api/http';
import { formatBytes, formatDuration, formatRelativeTime, formatTimestamp } from '@/lib/format';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type {
  DetailedInventory,
  InventoryEntry,
  InventoryViewMode,
  WorkerInventoryView,
} from '@/types/api';

const fleet = useFleetStore();
const session = useSessionStore();
const toasts = useToastsStore();

const selectorInput = ref('');
const appliedSelector = ref('');
const viewMode = ref<InventoryViewMode>('host');
const softwareQuery = ref('');
const softwareLimit = ref(250);

const entries = ref<InventoryEntry[]>([]);
const loading = ref(false);
const error = ref('');
const refreshingWorkers = ref<Set<string>>(new Set());
const expandedWorkers = ref<Set<string>>(new Set());

const workerMap = computed(() => {
  const map = new Map<string, WorkerInventoryView>();
  for (const w of fleet.workers) {
    map.set(w.id, w);
  }
  return map;
});

const csvUrl = computed(() =>
  apiInventoryCsvUrl({
    selector: appliedSelector.value || undefined,
    view: viewMode.value,
  })
);

const missingOnlineWorkers = computed(() => {
  const present = new Set(entries.value.map((e) => e.worker_id));
  return fleet.workers.filter((w) => w.online && !present.has(w.id));
});

const summary = computed(() => {
  let totalCores = 0;
  let totalRam = 0;
  let totalDisk = 0;
  let totalPackages = 0;
  for (const entry of entries.value) {
    totalCores += entry.inventory.hw.cores || 0;
    totalRam += entry.inventory.hw.ram_bytes || 0;
    totalDisk += totalDiskBytes(entry.inventory);
    totalPackages += entry.inventory.software.length;
  }
  return {
    workers: entries.value.length,
    totalCores,
    totalRam,
    totalDisk,
    totalPackages,
  };
});

interface SoftwareRow {
  worker_id: string;
  name: string;
  version: string;
  source: string;
}

const allSoftwareRows = computed<SoftwareRow[]>(() => {
  const rows: SoftwareRow[] = [];
  for (const entry of entries.value) {
    for (const pkg of entry.inventory.software) {
      rows.push({
        worker_id: entry.worker_id,
        name: pkg.name,
        version: pkg.version,
        source: pkg.source,
      });
    }
  }
  return rows;
});

const filteredSoftwareRows = computed<SoftwareRow[]>(() => {
  const q = softwareQuery.value.trim().toLowerCase();
  if (!q) return allSoftwareRows.value;
  return allSoftwareRows.value.filter(
    (r) =>
      r.worker_id.toLowerCase().includes(q) ||
      r.name.toLowerCase().includes(q) ||
      r.version.toLowerCase().includes(q) ||
      r.source.toLowerCase().includes(q)
  );
});

const visibleSoftwareRows = computed(() =>
  filteredSoftwareRows.value.slice(0, softwareLimit.value)
);

function totalDiskBytes(inv: DetailedInventory): number {
  return inv.hw.disks.reduce((acc, d) => acc + (d.size_bytes || 0), 0);
}

function workerTags(workerId: string): string[] {
  return workerMap.value.get(workerId)?.tags ?? [];
}

function workerGroups(workerId: string): string[] {
  return workerTags(workerId)
    .filter((t) => t.startsWith('group:') || t.startsWith('env:') || t.startsWith('dept:'))
    .map((t) => t);
}

function workerOtherTags(workerId: string): string[] {
  const groups = new Set(workerGroups(workerId));
  return workerTags(workerId).filter((t) => !groups.has(t));
}

function toggleExpanded(workerId: string): void {
  const next = new Set(expandedWorkers.value);
  if (next.has(workerId)) next.delete(workerId);
  else next.add(workerId);
  expandedWorkers.value = next;
}

async function loadInventory(): Promise<void> {
  if (loading.value) return;
  loading.value = true;
  error.value = '';
  try {
    const res = await apiInventory({
      selector: appliedSelector.value || undefined,
      view: viewMode.value,
    });
    entries.value = res.inventory ?? [];
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to load inventory';
    error.value = msg;
    toasts.pushToast('Inventory load failed', msg, 'error');
  } finally {
    loading.value = false;
  }
}

function applySelector(): void {
  appliedSelector.value = selectorInput.value.trim();
  softwareLimit.value = 250;
  void loadInventory();
}

function clearSelector(): void {
  selectorInput.value = '';
  appliedSelector.value = '';
  softwareLimit.value = 250;
  void loadInventory();
}

function switchMode(mode: InventoryViewMode): void {
  if (viewMode.value === mode) return;
  viewMode.value = mode;
  softwareLimit.value = 250;
  void loadInventory();
}

async function refreshWorker(workerId: string): Promise<void> {
  if (refreshingWorkers.value.has(workerId)) return;
  const next = new Set(refreshingWorkers.value);
  next.add(workerId);
  refreshingWorkers.value = next;
  try {
    const res = await apiRefreshWorkerInventory(workerId);
    if (res.inventory) {
      const idx = entries.value.findIndex((e) => e.worker_id === workerId);
      const updated: InventoryEntry = { worker_id: workerId, inventory: res.inventory };
      if (idx >= 0) {
        const copy = [...entries.value];
        copy[idx] = updated;
        entries.value = copy;
      } else {
        await loadInventory();
      }
    }
    toasts.pushToast(
      'Inventory refreshed',
      res.changed ? `${workerId}: hardware/software inventory updated.` : `${workerId}: unchanged.`,
      'success'
    );
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Inventory refresh failed';
    toasts.pushToast(`Refresh failed (${workerId})`, msg, 'error');
  } finally {
    const after = new Set(refreshingWorkers.value);
    after.delete(workerId);
    refreshingWorkers.value = after;
  }
}

onMounted(() => {
  if (fleet.workers.length === 0) {
    void fleet.refreshWorkers();
  }
  void loadInventory();
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Inventory</h1>
        <p class="page-subtitle">
          Collected hardware, operating system, user, and installed software inventory across workers.
        </p>
      </div>
      <div class="page-actions">
        <a :href="csvUrl" download="inventory.csv" class="btn btn-secondary btn-sm">
          Export CSV
        </a>
        <button
          type="button"
          class="btn btn-primary btn-sm"
          :disabled="loading"
          @click="loadInventory"
        >
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <section class="kpi-grid">
      <div class="kpi-card">
        <span class="kpi-label">Workers with Inventory</span>
        <span class="kpi-value">{{ summary.workers }}</span>
        <span class="kpi-meta">{{ fleet.workers.length }} known workers</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">Total CPU Cores</span>
        <span class="kpi-value">{{ summary.totalCores }}</span>
        <span class="kpi-meta">Across matched hosts</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">Total RAM</span>
        <span class="kpi-value">{{ formatBytes(summary.totalRam) }}</span>
        <span class="kpi-meta">Physical memory</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">Total Disk</span>
        <span class="kpi-value">{{ formatBytes(summary.totalDisk) }}</span>
        <span class="kpi-meta">{{ summary.totalPackages.toLocaleString() }} installed packages</span>
      </div>
    </section>

    <div class="toolbar-row">
      <form class="rmm-filter-form" @submit.prevent="applySelector">
        <input
          v-model="selectorInput"
          type="search"
          class="input input-search"
          placeholder="Selector (e.g. tag:prod, worker-1, *)"
          aria-label="Worker selector filter"
        />
        <button type="submit" class="btn btn-secondary btn-sm" :disabled="loading">
          Filter
        </button>
        <button
          v-if="appliedSelector"
          type="button"
          class="btn btn-ghost btn-sm"
          :disabled="loading"
          @click="clearSelector"
        >
          Clear
        </button>
      </form>

      <div class="filter-tabs" role="tablist" aria-label="Inventory view mode">
        <button
          type="button"
          role="tab"
          class="tab-btn"
          :class="{ 'tab-btn-active': viewMode === 'host' }"
          :aria-selected="viewMode === 'host'"
          @click="switchMode('host')"
        >
          Hardware &amp; Host ({{ entries.length }})
        </button>
        <button
          type="button"
          role="tab"
          class="tab-btn"
          :class="{ 'tab-btn-active': viewMode === 'software' }"
          :aria-selected="viewMode === 'software'"
          @click="switchMode('software')"
        >
          Installed Software ({{ summary.totalPackages.toLocaleString() }})
        </button>
      </div>
    </div>

    <div v-if="error" class="alert-error" role="alert">
      {{ error }}
    </div>

    <section
      v-if="session.canOperate && !appliedSelector && missingOnlineWorkers.length > 0"
      class="card rmm-collect-banner"
    >
      <div class="rmm-collect-banner-text">
        <strong>{{ missingOnlineWorkers.length }}</strong>
        online worker{{ missingOnlineWorkers.length === 1 ? '' : 's' }} have not reported detailed inventory yet:
      </div>
      <div class="rmm-chip-row">
        <button
          v-for="w in missingOnlineWorkers"
          :key="w.id"
          type="button"
          class="btn btn-secondary btn-xs mono"
          :disabled="refreshingWorkers.has(w.id)"
          @click="refreshWorker(w.id)"
        >
          {{ refreshingWorkers.has(w.id) ? `Collecting ${w.id}...` : `Collect ${w.id}` }}
        </button>
      </div>
    </section>

    <!-- Host / Hardware Summary Table -->
    <section v-if="viewMode === 'host'" class="card">
      <div v-if="entries.length === 0" class="empty-state">
        {{
          loading
            ? 'Loading inventory...'
            : appliedSelector
              ? `No inventory matched selector "${appliedSelector}".`
              : 'No detailed inventory has been collected yet.'
        }}
      </div>
      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>Worker</th>
              <th>OS / Kernel</th>
              <th>CPU</th>
              <th>RAM</th>
              <th>Disks</th>
              <th>Tags / Group</th>
              <th>Updated</th>
              <th>Actions</th>
            </tr>
          </thead>
          <tbody>
            <template v-for="entry in entries" :key="entry.worker_id">
              <tr>
                <td>
                  <div class="rmm-worker-cell">
                    <span class="cell-primary mono">{{ entry.worker_id }}</span>
                    <StatusPill
                      v-if="workerMap.get(entry.worker_id)"
                      :status="workerMap.get(entry.worker_id)!.status"
                    />
                  </div>
                  <div v-if="entry.inventory.hw.model || entry.inventory.hw.serial" class="cell-sub mono">
                    {{ [entry.inventory.hw.model, entry.inventory.hw.serial].filter(Boolean).join(' · ') }}
                  </div>
                </td>
                <td>
                  <div class="cell-primary">
                    {{ [entry.inventory.os.name, entry.inventory.os.version].filter(Boolean).join(' ') || '—' }}
                  </div>
                  <div class="cell-sub mono">
                    {{ entry.inventory.os.kernel || '—' }}
                    <span v-if="entry.inventory.os.uptime_secs > 0">
                      · up {{ formatDuration(entry.inventory.os.uptime_secs) }}
                    </span>
                  </div>
                </td>
                <td>
                  <div class="cell-primary">
                    {{ entry.inventory.hw.cores ? `${entry.inventory.hw.cores} cores` : '—' }}
                  </div>
                  <div class="cell-sub path-cell" :title="entry.inventory.hw.cpu">
                    {{ entry.inventory.hw.cpu || '—' }}
                  </div>
                </td>
                <td class="mono text-sm">
                  {{ entry.inventory.hw.ram_bytes ? formatBytes(entry.inventory.hw.ram_bytes) : '—' }}
                </td>
                <td>
                  <div class="mono text-sm">
                    {{ entry.inventory.hw.disks.length ? formatBytes(totalDiskBytes(entry.inventory)) : '—' }}
                  </div>
                  <div class="cell-sub">
                    {{ entry.inventory.hw.disks.length }} disk{{ entry.inventory.hw.disks.length === 1 ? '' : 's' }}
                    · {{ entry.inventory.software.length }} pkg{{ entry.inventory.software.length === 1 ? '' : 's' }}
                  </div>
                </td>
                <td>
                  <div v-if="workerTags(entry.worker_id).length === 0" class="text-xs text-muted">—</div>
                  <div v-else class="rmm-chip-row">
                    <span
                      v-for="g in workerGroups(entry.worker_id)"
                      :key="g"
                      class="nav-badge badge-indigo mono"
                    >
                      {{ g }}
                    </span>
                    <span
                      v-for="t in workerOtherTags(entry.worker_id)"
                      :key="t"
                      class="nav-badge mono"
                    >
                      {{ t }}
                    </span>
                  </div>
                </td>
                <td>
                  <div class="text-sm" :title="formatTimestamp(entry.inventory.collected_at_unix)">
                    {{ formatRelativeTime(entry.inventory.collected_at_unix) }}
                  </div>
                  <div class="cell-sub">
                    {{ formatTimestamp(entry.inventory.collected_at_unix) }}
                  </div>
                </td>
                <td>
                  <div class="rmm-action-row">
                    <button
                      type="button"
                      class="btn btn-ghost btn-xs"
                      @click="toggleExpanded(entry.worker_id)"
                    >
                      {{ expandedWorkers.has(entry.worker_id) ? 'Hide' : 'Details' }}
                    </button>
                    <button
                      v-if="session.canOperate"
                      type="button"
                      class="btn btn-secondary btn-xs"
                      :disabled="refreshingWorkers.has(entry.worker_id)"
                      @click="refreshWorker(entry.worker_id)"
                    >
                      {{ refreshingWorkers.has(entry.worker_id) ? 'Refreshing...' : 'Refresh' }}
                    </button>
                  </div>
                </td>
              </tr>

              <tr v-if="expandedWorkers.has(entry.worker_id)" class="rmm-detail-row">
                <td colspan="8">
                  <div class="rmm-detail-grid">
                    <div class="rmm-detail-box">
                      <div class="rmm-detail-title">Disks ({{ entry.inventory.hw.disks.length }})</div>
                      <ul v-if="entry.inventory.hw.disks.length" class="rmm-detail-list mono text-xs">
                        <li v-for="(d, idx) in entry.inventory.hw.disks" :key="`${d.name}-${idx}`">
                          <strong>{{ d.name }}</strong> — {{ formatBytes(d.size_bytes) }}
                          <span v-if="d.model" class="text-muted">({{ d.model }})</span>
                        </li>
                      </ul>
                      <div v-else class="text-xs text-muted">None reported</div>
                    </div>

                    <div class="rmm-detail-box">
                      <div class="rmm-detail-title">Network Interfaces ({{ entry.inventory.hw.nics.length }})</div>
                      <ul v-if="entry.inventory.hw.nics.length" class="rmm-detail-list mono text-xs">
                        <li v-for="(n, idx) in entry.inventory.hw.nics" :key="`${n.name}-${idx}`">
                          <strong>{{ n.name }}</strong>
                          <span v-if="n.mac" class="text-muted"> · {{ n.mac }}</span>
                        </li>
                      </ul>
                      <div v-else class="text-xs text-muted">None reported</div>
                    </div>

                    <div class="rmm-detail-box">
                      <div class="rmm-detail-title">Users &amp; Digest</div>
                      <div class="text-xs">
                        <div>
                          <span class="text-muted">Logged in:</span>
                          <span class="mono">
                            {{ entry.inventory.users.logged_in.length ? entry.inventory.users.logged_in.join(', ') : '—' }}
                          </span>
                        </div>
                        <div>
                          <span class="text-muted">Admins:</span>
                          <span class="mono">
                            {{ entry.inventory.users.admins.length ? entry.inventory.users.admins.join(', ') : '—' }}
                          </span>
                        </div>
                        <div v-if="entry.inventory.sha256">
                          <span class="text-muted">SHA-256:</span>
                          <span class="mono">{{ entry.inventory.sha256.slice(0, 16) }}…</span>
                        </div>
                      </div>
                    </div>
                  </div>
                </td>
              </tr>
            </template>
          </tbody>
        </table>
      </div>
    </section>

    <!-- Installed Software Table -->
    <section v-else class="card">
      <div class="card-head">
        <h2 class="card-title">Installed Software</h2>
        <input
          v-model="softwareQuery"
          type="search"
          class="input input-search"
          placeholder="Search package name, version, source, worker..."
          aria-label="Filter installed software"
        />
      </div>

      <div v-if="filteredSoftwareRows.length === 0" class="empty-state">
        {{
          loading
            ? 'Loading software inventory...'
            : 'No installed software packages match the current filter.'
        }}
      </div>
      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>Worker</th>
              <th>Package</th>
              <th>Version</th>
              <th>Source</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="(row, idx) in visibleSoftwareRows"
              :key="`${row.worker_id}-${row.name}-${row.version}-${idx}`"
            >
              <td class="mono text-sm">{{ row.worker_id }}</td>
              <td class="cell-primary mono">{{ row.name }}</td>
              <td class="mono text-sm">{{ row.version || '—' }}</td>
              <td class="text-xs text-muted mono">{{ row.source || '—' }}</td>
            </tr>
          </tbody>
        </table>
      </div>

      <div v-if="filteredSoftwareRows.length > visibleSoftwareRows.length" class="toolbar-row rmm-table-foot">
        <span class="text-xs text-muted">
          Showing {{ visibleSoftwareRows.length.toLocaleString() }} of
          {{ filteredSoftwareRows.length.toLocaleString() }} packages.
        </span>
        <button
          type="button"
          class="btn btn-secondary btn-xs"
          @click="softwareLimit += 250"
        >
          Show 250 more
        </button>
      </div>
    </section>
  </div>
</template>
