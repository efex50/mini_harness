<script setup lang="ts">
import { onBeforeUnmount, onMounted } from 'vue';
import AccountQuotaCard from '@/components/AccountQuotaCard.vue';
import { formatRelativeTime } from '@/lib/format';
import { useAccountsStore } from '@/stores/accounts';

const store = useAccountsStore();

onMounted(() => store.startPolling());
onBeforeUnmount(() => store.stopPolling());
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Accounts &amp; Quotas</h1>
        <p class="page-subtitle">
          Read-only view of agent account profiles, quota usage and cooldowns.
          <template v-if="store.lastFetched">
            Updated {{ formatRelativeTime(Math.floor(store.lastFetched / 1000)) }}.
          </template>
        </p>
      </div>
      <div class="page-actions">
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="store.loading"
          @click="store.refresh(true)"
        >
          {{ store.loading ? 'Refreshing...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <div v-if="store.error" class="alert-error">{{ store.error }}</div>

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
  </div>
</template>

<style scoped>
.accounts-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(320px, 1fr));
  gap: 16px;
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
