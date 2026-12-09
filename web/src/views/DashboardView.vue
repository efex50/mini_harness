<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted } from 'vue';
import { RouterLink } from 'vue-router';
import StatusPill from '@/components/StatusPill.vue';
import { useAccountsStore } from '@/stores/accounts';
import { formatDuration, formatRelativeTime } from '@/lib/format';
import { evaluateWorkerHealth } from '@/lib/workerHealth';
import { useAgentStore } from '@/stores/agent';
import { useFleetStore } from '@/stores/fleet';

const fleet = useFleetStore();
const agent = useAgentStore();
const accounts = useAccountsStore();

onMounted(() => accounts.startPolling());
onBeforeUnmount(() => accounts.stopPolling());

const enabledAccountCount = computed(() => accounts.accounts.filter((a) => a.enabled).length);

const acpPercent = computed(() => {
  const max = fleet.overview.acp.max;
  if (!max || max <= 0) return 0;
  return Math.min(100, Math.round((fleet.overview.acp.active / max) * 100));
});

const previewConnections = computed(() => fleet.connections.slice(0, 6));
const activeTokens = computed(() =>
  fleet.tokens.filter((t) => t.status === 'active').slice(0, 6)
);

const healthSummary = computed(() => {
  let warn = 0;
  let crit = 0;
  let pending = 0;
  for (const w of fleet.workers) {
    if (w.approved === false) pending += 1;
    const level = evaluateWorkerHealth(w).level;
    if (level === 'warn') warn += 1;
    else if (level === 'crit') crit += 1;
  }
  return { warn, crit, alerts: warn + crit, pending };
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Fleet Overview</h1>
        <p class="page-subtitle">Real-time health of connected workers, clients, tokens, and the server agent.</p>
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
        <RouterLink to="/agent" class="btn btn-primary btn-sm">
          Open Server Agent
        </RouterLink>
      </div>
    </header>

    <div v-if="fleet.error" class="alert-error">{{ fleet.error }}</div>

    <section class="kpi-grid">
      <div class="kpi-card">
        <span class="kpi-label">Workers</span>
        <strong class="kpi-value text-emerald">{{ fleet.overview.workers }}</strong>
        <span class="kpi-meta">Connected execution nodes</span>
      </div>

      <div class="kpi-card" data-testid="kpi-worker-health">
        <span class="kpi-label">Worker Health</span>
        <strong
          class="kpi-value"
          :class="
            healthSummary.crit > 0
              ? 'text-rose'
              : healthSummary.warn > 0
                ? 'text-amber'
                : 'text-emerald'
          "
        >
          {{ healthSummary.alerts }}
        </strong>
        <span class="kpi-meta">
          {{ healthSummary.warn }} warn · {{ healthSummary.crit }} crit
          <template v-if="healthSummary.pending > 0"> · {{ healthSummary.pending }} pending</template>
        </span>
      </div>

      <div class="kpi-card">
        <span class="kpi-label">Clients</span>
        <strong class="kpi-value text-indigo">{{ fleet.overview.clients }}</strong>
        <span class="kpi-meta">Attached interactive clients</span>
      </div>

      <div class="kpi-card">
        <span class="kpi-label">Controllers</span>
        <strong class="kpi-value">{{ fleet.overview.controllers }}</strong>
        <span class="kpi-meta">CLI / API controllers</span>
      </div>

      <div class="kpi-card">
        <span class="kpi-label">Tokens</span>
        <strong class="kpi-value">{{ fleet.overview.tokens_active }}</strong>
        <span class="kpi-meta">
          {{ fleet.overview.tokens_frozen }} frozen · {{ fleet.overview.tokens_revoked }} revoked
        </span>
      </div>

      <div class="kpi-card kpi-card-wide">
        <div class="kpi-row">
          <span class="kpi-label">ACP Capacity</span>
          <strong class="mono text-sm">
            {{ fleet.overview.acp.active }} / {{ fleet.overview.acp.max }}
          </strong>
        </div>
        <div class="progress-track" role="progressbar" :aria-valuenow="acpPercent" aria-valuemin="0" aria-valuemax="100">
          <div class="progress-fill" :style="{ width: `${acpPercent}%` }"></div>
        </div>
        <span class="kpi-meta">{{ acpPercent }}% concurrent ACP slots in use</span>
      </div>
    </section>

    <section class="card agent-banner">
      <div class="agent-banner-left">
        <div class="agent-banner-head">
          <h2 class="card-title">Server Main Agent</h2>
          <StatusPill :status="agent.busy ? 'busy' : 'idle'" :label="agent.busy ? 'Busy' : 'Ready'" />
          <span v-if="agent.pendingApprovals.length > 0" class="badge-amber">
            {{ agent.pendingApprovals.length }} pending approval{{ agent.pendingApprovals.length === 1 ? '' : 's' }}
          </span>
        </div>
        <p class="text-sm text-muted">
          Backend: <strong class="mono">{{ agent.selectedBackend }}</strong>
          <template v-if="agent.selectedModel"> · Model: <strong class="mono">{{ agent.selectedModel }}</strong></template>
          <template v-if="agent.activity"> · {{ agent.activity }}</template>
        </p>
      </div>
      <RouterLink to="/agent" class="btn btn-primary">
        {{ agent.busy || agent.pendingApprovals.length > 0 ? 'Inspect Agent Turn' : 'Chat with Agent' }}
      </RouterLink>
    </section>

    <section class="card" data-testid="accounts-summary">
      <div class="card-head">
        <h2 class="card-title">Accounts &amp; Quotas</h2>
        <RouterLink to="/accounts" class="text-link text-sm">
          View all ({{ accounts.accounts.length }})
        </RouterLink>
      </div>
      <div v-if="accounts.error" class="text-sm text-rose">{{ accounts.error }}</div>
      <div v-else-if="accounts.accounts.length === 0" class="empty-state-sm">
        No accounts configured.
      </div>
      <p v-else class="text-sm">
        <span class="text-muted">{{ enabledAccountCount }} of {{ accounts.accounts.length }} enabled</span>
        <template v-if="accounts.compactSummary">
          · <strong class="mono" :class="accounts.quotaWarn ? 'text-amber' : ''">{{ accounts.compactSummary }}</strong>
        </template>
        <span v-if="accounts.quotaWarn" class="badge-amber"> low quota</span>
      </p>
    </section>

    <div class="dashboard-split">
      <section class="card">
        <div class="card-head">
          <h2 class="card-title">Live Connections</h2>
          <RouterLink to="/connections" class="text-link text-sm">View all ({{ fleet.connections.length }})</RouterLink>
        </div>
        <div v-if="previewConnections.length === 0" class="empty-state-sm">
          No active connections right now.
        </div>
        <div v-else class="table-wrap">
          <table class="data-table">
            <thead>
              <tr>
                <th>Label</th>
                <th>Kind</th>
                <th>Token</th>
                <th>Status</th>
                <th>Uptime</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="conn in previewConnections" :key="conn.conn_id">
                <td>
                  <div class="cell-primary">{{ conn.label }}</div>
                  <div class="cell-sub mono">{{ conn.peer }}</div>
                </td>
                <td><span class="badge-subtle">{{ conn.kind }}</span></td>
                <td>
                  <div>{{ conn.token_name }}</div>
                  <div class="cell-sub mono">{{ conn.token_id }}</div>
                </td>
                <td><StatusPill :status="conn.status" /></td>
                <td class="mono text-sm">{{ formatDuration(conn.connected_secs) }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </section>

      <section class="card">
        <div class="card-head">
          <h2 class="card-title">Active Tokens</h2>
          <RouterLink to="/tokens" class="text-link text-sm">Manage tokens ({{ fleet.tokens.length }})</RouterLink>
        </div>
        <div v-if="activeTokens.length === 0" class="empty-state-sm">
          No active tokens issued.
        </div>
        <div v-else class="table-wrap">
          <table class="data-table">
            <thead>
              <tr>
                <th>Name</th>
                <th>Role</th>
                <th>Active Conns</th>
                <th>Last Used</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="tok in activeTokens" :key="tok.id">
                <td>
                  <div class="cell-primary">{{ tok.name }}</div>
                  <div class="cell-sub mono">{{ tok.id }}</div>
                </td>
                <td><span class="badge-subtle">{{ tok.role }}</span></td>
                <td class="mono">{{ tok.active_connections }}</td>
                <td class="text-sm text-muted">{{ formatRelativeTime(tok.last_used_at) }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </section>
    </div>
  </div>
</template>
