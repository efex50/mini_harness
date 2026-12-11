<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import AccountQuotaCard from '@/components/AccountQuotaCard.vue';
import { formatRelativeTime } from '@/lib/format';
import { useAccountsStore } from '@/stores/accounts';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { AccountStrategy } from '@/types/api';

const store = useAccountsStore();
const session = useSessionStore();
const toasts = useToastsStore();

const canEdit = computed(() => session.isAdmin);
const selectedStrategy = ref<AccountStrategy>(store.strategy);

const STRATEGY_META: Record<AccountStrategy, { label: string; description: string }> = {
  failover: {
    label: 'Failover',
    description: 'Prefer primary accounts by priority; fail over only on cooldown or error.',
  },
  least_loaded: {
    label: 'Least Loaded',
    description: 'Pick the eligible account with the fewest active requests.',
  },
  round_robin: {
    label: 'Round Robin',
    description: 'Rotate evenly across eligible accounts.',
  },
  highest_quota: {
    label: 'Highest Quota',
    description: 'Prefer the eligible account with the highest remaining quota.',
  },
  cache_robin: {
    label: 'Cache Robin',
    description: 'Stick to the last used account to maximize prompt cache hits; rotate on cooldown.',
  },
};

const selectedDescription = computed(
  () => STRATEGY_META[selectedStrategy.value]?.description ?? ''
);

watch(
  () => store.strategy,
  (val) => {
    if (!store.savingStrategy) {
      selectedStrategy.value = val;
    }
  },
  { immediate: true }
);

function syncPolling(isAdmin: boolean): void {
  if (isAdmin) {
    store.startPolling();
  } else {
    store.stopPolling();
  }
}

watch(canEdit, syncPolling);

async function onStrategyChange(event: Event): Promise<void> {
  const selectEl = event.target as HTMLSelectElement;
  if (!canEdit.value || store.savingStrategy) {
    selectedStrategy.value = store.strategy;
    selectEl.value = store.strategy;
    return;
  }
  const next = selectedStrategy.value;
  if (next === store.strategy) return;

  const ok = await store.setStrategy(next);
  selectedStrategy.value = store.strategy;
  selectEl.value = store.strategy;

  if (ok) {
    const label = STRATEGY_META[store.strategy]?.label ?? store.strategy;
    toasts.pushToast('Account strategy saved', label, 'success');
  } else {
    toasts.pushToast(
      'Strategy update failed',
      store.strategyError ?? 'Failed to update account strategy',
      'error'
    );
  }
}

onMounted(() => syncPolling(canEdit.value));
onBeforeUnmount(() => store.stopPolling());
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Accounts &amp; Quotas</h1>
        <p class="page-subtitle">
          Agent account profiles, quota usage, cooldowns, and selection strategy.
          <template v-if="canEdit">
            Strategy changes ask for step-up re-authentication.
          </template>
          <template v-if="store.lastFetched">
            Updated {{ formatRelativeTime(Math.floor(store.lastFetched / 1000)) }}.
          </template>
        </p>
        <p v-if="!canEdit" class="perm-note">
          Read-only: your {{ session.level ?? 'current' }} role cannot view accounts or change selection strategy (requires admin).
        </p>
      </div>
      <div class="page-actions">
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="!canEdit || store.loading"
          @click="store.refresh(true)"
        >
          {{ store.loading ? 'Refreshing...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <section v-if="!canEdit" class="card">
      <div class="empty-state">
        Admin role required to view account quotas and configure selection strategy.
      </div>
    </section>

    <template v-else>
      <div v-if="store.error" class="alert-error" role="alert">{{ store.error }}</div>

      <section class="card strategy-card">
        <div class="strategy-row">
          <div>
            <h2 class="card-title">Selection Strategy</h2>
            <p class="text-sm text-muted">{{ selectedDescription }}</p>
          </div>
          <div class="strategy-control">
            <select
              id="account-strategy-select"
              v-model="selectedStrategy"
              class="select strategy-select"
              :disabled="!canEdit || store.savingStrategy || store.loading"
              aria-label="Account selection strategy"
              @change="onStrategyChange"
            >
              <option v-for="opt in store.availableStrategies" :key="opt" :value="opt">
                {{ STRATEGY_META[opt]?.label ?? opt }} ({{ opt }})
              </option>
            </select>
          </div>
        </div>
        <div v-if="store.strategyError" class="alert-error strategy-error" role="alert">
          {{ store.strategyError }}
        </div>
      </section>

      <div v-if="store.accounts.length === 0 && !store.loading && !store.error" class="empty-state-sm">
        No accounts configured.
      </div>

      <section class="accounts-grid">
        <AccountQuotaCard v-for="acc in store.accounts" :key="acc.name" :account="acc" />
      </section>

      <section class="card manage-hint">
        <h2 class="card-title">Managing accounts</h2>
        <p class="text-sm text-muted">
          Account changes are human-only and not available from the Web UI. Use the CLI:
        </p>
        <pre class="mono text-sm hint-code">mini_harness account add|priority|enable|disable|remove ...</pre>
        <p class="text-sm text-muted">
          or Telegram (private admin DM, with step-up): <span class="mono">/accounts ...</span>
        </p>
      </section>
    </template>
  </div>
</template>

<style scoped>
.accounts-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(320px, 1fr));
  gap: 16px;
}
.strategy-card {
  margin-bottom: 16px;
}
.strategy-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}
.strategy-select {
  min-width: 240px;
}
.strategy-error {
  margin-top: 10px;
}
.manage-hint {
  margin-top: 20px;
}
.hint-code {
  margin: 8px 0;
  padding: 8px 10px;
  border-radius: 6px;
  background: rgba(128, 128, 128, 0.12);
  overflow-x: auto;
}
</style>
