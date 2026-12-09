<script setup lang="ts">
import { computed } from 'vue';
import QuotaBar from '@/components/QuotaBar.vue';
import StatusPill from '@/components/StatusPill.vue';
import { formatExpiry } from '@/lib/format';
import type { AccountUsage, UsageWindow } from '@/types/api';

const props = defineProps<{
  account: AccountUsage;
}>();

const cooling = computed(() => {
  const until = props.account.cooldown_until;
  return typeof until === 'number' && until * 1000 > Date.now();
});

const pill = computed(() => {
  if (!props.account.enabled) return { status: 'offline', label: 'Disabled' };
  if (cooling.value) {
    return { status: 'busy', label: `Cooldown ${formatExpiry(props.account.cooldown_until)}` };
  }
  return { status: 'active', label: 'Enabled' };
});

const windows = computed<{ key: string; label: string; w: UsageWindow | undefined }[]>(() => [
  { key: '5h', label: '5h', w: props.account.last_5h },
  { key: '24h', label: '24h', w: props.account.last_day },
  { key: '7d', label: '7d', w: props.account.last_week },
]);

function tokens(w: UsageWindow): string {
  const total = w.input_tokens + w.output_tokens;
  if (total >= 1_000_000) return `${(total / 1_000_000).toFixed(1)}M`;
  if (total >= 1_000) return `${(total / 1_000).toFixed(1)}k`;
  return String(total);
}

function cost(w: UsageWindow): string {
  return `$${w.cost_usd.toFixed(2)}`;
}
</script>

<template>
  <article class="card account-card" :class="{ 'account-disabled': !account.enabled }">
    <header class="account-head">
      <div class="account-title">
        <h3 class="card-title mono">{{ account.name }}</h3>
        <span class="badge-subtle">{{ account.provider_label || account.backend }}</span>
        <span v-if="account.priority !== undefined" class="mono text-sm text-muted">
          #{{ account.priority }}
        </span>
      </div>
      <StatusPill :status="pill.status" :label="pill.label" />
    </header>

    <div v-if="account.tags.length > 0" class="account-tags">
      <span v-for="tag in account.tags" :key="tag" class="badge-subtle">{{ tag }}</span>
    </div>

    <div v-if="account.quotas && account.quotas.length > 0" class="account-quotas">
      <QuotaBar v-for="(b, i) in account.quotas" :key="`${b.label}-${i}`" :bucket="b" />
    </div>
    <p v-else class="text-sm text-muted">No quota data available.</p>

    <table class="usage-table">
      <thead>
        <tr>
          <th></th>
          <th>Turns</th>
          <th>Tokens</th>
          <th>Cost</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="row in windows" :key="row.key">
          <td class="text-muted">{{ row.label }}</td>
          <template v-if="row.w">
            <td class="mono">{{ row.w.turns }}</td>
            <td class="mono">{{ tokens(row.w) }}</td>
            <td class="mono">{{ cost(row.w) }}</td>
          </template>
          <template v-else>
            <td class="mono text-muted">—</td>
            <td class="mono text-muted">—</td>
            <td class="mono text-muted">—</td>
          </template>
        </tr>
      </tbody>
    </table>
  </article>
</template>

<style scoped>
.account-card {
  display: flex;
  flex-direction: column;
  gap: 12px;
}
.account-disabled {
  opacity: 0.7;
}
.account-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
}
.account-title {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.account-tags {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}
.account-quotas {
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.usage-table {
  width: 100%;
  font-size: 0.8rem;
  border-collapse: collapse;
}
.usage-table th {
  text-align: left;
  font-weight: 500;
  opacity: 0.6;
  padding: 2px 4px;
}
.usage-table td {
  padding: 2px 4px;
}
</style>
