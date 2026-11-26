<script setup lang="ts">
import { computed, ref } from 'vue';
import StatusPill from '@/components/StatusPill.vue';
import { formatDuration } from '@/lib/format';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';

const fleet = useFleetStore();
const session = useSessionStore();

const kindFilter = ref<'all' | 'worker' | 'client' | 'ctl'>('all');
const query = ref('');
const disconnectingIds = ref<Set<number>>(new Set());

const counts = computed(() => {
  let worker = 0;
  let client = 0;
  let ctl = 0;
  for (const c of fleet.connections) {
    if (c.kind === 'worker') worker += 1;
    else if (c.kind === 'client') client += 1;
    else if (c.kind === 'ctl') ctl += 1;
  }
  return { all: fleet.connections.length, worker, client, ctl };
});

const filteredConnections = computed(() => {
  const q = query.value.trim().toLowerCase();
  return fleet.connections.filter((c) => {
    if (kindFilter.value !== 'all' && c.kind !== kindFilter.value) {
      return false;
    }
    if (!q) return true;
    const haystack = [
      c.label,
      c.peer,
      c.token_name,
      c.token_id,
      c.cwd ?? '',
      c.backend ?? '',
      c.worker_id ?? '',
      c.task_id ?? '',
      ...c.tags,
    ]
      .join(' ')
      .toLowerCase();
    return haystack.includes(q);
  });
});

async function handleDisconnect(connId: number): Promise<void> {
  if (!session.canOperate || disconnectingIds.value.has(connId)) return;
  disconnectingIds.value = new Set(disconnectingIds.value).add(connId);
  try {
    await fleet.disconnectConnection(connId);
  } finally {
    const next = new Set(disconnectingIds.value);
    next.delete(connId);
    disconnectingIds.value = next;
  }
}
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Connections</h1>
        <p class="page-subtitle">Inspect live workers, clients, and controllers bound to issued tokens.</p>
      </div>
      <div class="page-actions">
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="fleet.loading"
          @click="fleet.refreshAll()"
        >
          {{ fleet.loading ? 'Refreshing...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <div class="toolbar-row">
      <div class="filter-tabs" role="tablist" aria-label="Filter connections by kind">
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': kindFilter === 'all' }"
          @click="kindFilter = 'all'"
        >
          All ({{ counts.all }})
        </button>
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': kindFilter === 'worker' }"
          @click="kindFilter = 'worker'"
        >
          Workers ({{ counts.worker }})
        </button>
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': kindFilter === 'client' }"
          @click="kindFilter = 'client'"
        >
          Clients ({{ counts.client }})
        </button>
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': kindFilter === 'ctl' }"
          @click="kindFilter = 'ctl'"
        >
          Controllers ({{ counts.ctl }})
        </button>
      </div>

      <input
        v-model="query"
        type="search"
        class="input input-search"
        placeholder="Filter by label, token, tag, cwd, peer..."
      />
    </div>

    <section class="card">
      <div v-if="filteredConnections.length === 0" class="empty-state">
        No connections match the current filter.
      </div>
      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>ID / Label</th>
              <th>Kind</th>
              <th>Token</th>
              <th>Workspace / Details</th>
              <th>Tags</th>
              <th>Status</th>
              <th>RTT</th>
              <th>Load</th>
              <th>Uptime</th>
              <th class="col-actions">Actions</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="conn in filteredConnections" :key="conn.conn_id">
              <td>
                <div class="cell-primary">
                  <span class="mono text-muted">#{{ conn.conn_id }}</span>
                  {{ conn.label }}
                </div>
                <div class="cell-sub mono">{{ conn.peer }}</div>
                <div v-if="conn.worker_id" class="cell-sub mono">worker: {{ conn.worker_id }}</div>
              </td>
              <td>
                <span class="badge-subtle">{{ conn.kind }}</span>
                <div v-if="conn.backend" class="cell-sub mono">{{ conn.backend }}</div>
              </td>
              <td>
                <div class="cell-primary">{{ conn.token_name }}</div>
                <div class="cell-sub mono">{{ conn.token_id }}</div>
              </td>
              <td>
                <div v-if="conn.cwd" class="mono text-xs path-cell" :title="conn.cwd">{{ conn.cwd }}</div>
                <div v-if="conn.os || conn.arch" class="cell-sub">
                  {{ [conn.os, conn.arch].filter(Boolean).join('/') }}
                  <template v-if="conn.permission"> · {{ conn.permission }}</template>
                </div>
                <div v-if="conn.task_id" class="cell-sub mono">task: {{ conn.task_id }}</div>
              </td>
              <td>
                <div v-if="conn.tags.length > 0" class="tag-list">
                  <span v-for="tag in conn.tags" :key="tag" class="tag-chip">{{ tag }}</span>
                </div>
                <span v-else class="text-muted text-xs">—</span>
              </td>
              <td><StatusPill :status="conn.status" /></td>
              <td class="mono text-sm">
                {{ conn.rtt_ms !== null ? `${conn.rtt_ms}ms` : '—' }}
              </td>
              <td class="mono text-xs">
                <div>tasks: {{ conn.active_tasks }}</div>
                <div class="text-muted">inflight: {{ conn.inflight }}</div>
              </td>
              <td class="mono text-sm">{{ formatDuration(conn.connected_secs) }}</td>
              <td class="col-actions">
                <span v-if="!session.canOperate" class="text-xs text-muted">Operator only</span>
                <button
                  v-else
                  type="button"
                  class="btn btn-rose btn-xs"
                  :disabled="disconnectingIds.has(conn.conn_id)"
                  @click="handleDisconnect(conn.conn_id)"
                >
                  {{ disconnectingIds.has(conn.conn_id) ? 'Closing...' : 'Disconnect' }}
                </button>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>
  </div>
</template>
