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
    void store.loadRoleCandidates();
  } else {
    store.stopPolling();
  }
}

watch(canEdit, syncPolling);

const ROLE_NAMES = ['main', 'coder', 'designer', 'fast', 'advisor', 'research'] as const;
const roleDraft = ref<Record<string, string[]>>({
  main: [],
  coder: [],
  designer: [],
  fast: [],
  advisor: [],
  research: [],
});
const roleInputs = ref<Record<string, string>>({
  main: '',
  coder: '',
  designer: '',
  fast: '',
  advisor: '',
  research: '',
});
const rolesDirty = ref(false);

watch(
  () => store.roleCandidates,
  (val) => {
    if (!val || store.savingRoles) return;
    const next: Record<string, string[]> = {};
    for (const r of ROLE_NAMES) {
      next[r] = [...(val.candidates[r] ?? [])];
    }
    roleDraft.value = next;
    rolesDirty.value = false;
  },
  { immediate: true }
);

function addRoleCandidate(role: string): void {
  const raw = (roleInputs.value[role] ?? '').trim();
  if (!raw) return;
  const list = roleDraft.value[role] ?? [];
  if (!list.some((item) => item.toLowerCase() === raw.toLowerCase())) {
    roleDraft.value[role] = [...list, raw];
    rolesDirty.value = true;
  }
  roleInputs.value[role] = '';
}

function removeRoleCandidate(role: string, idx: number): void {
  const list = roleDraft.value[role] ?? [];
  roleDraft.value[role] = list.filter((_, i) => i !== idx);
  rolesDirty.value = true;
}

function moveRoleCandidate(role: string, idx: number, delta: number): void {
  const list = [...(roleDraft.value[role] ?? [])];
  const nextIdx = idx + delta;
  if (nextIdx < 0 || nextIdx >= list.length) return;
  const [item] = list.splice(idx, 1);
  list.splice(nextIdx, 0, item);
  roleDraft.value[role] = list;
  rolesDirty.value = true;
}

function resetRoleDraft(): void {
  const val = store.roleCandidates;
  const next: Record<string, string[]> = {};
  for (const r of ROLE_NAMES) {
    next[r] = [...(val?.candidates[r] ?? [])];
  }
  roleDraft.value = next;
  rolesDirty.value = false;
}

async function onSaveRoleCandidates(): Promise<void> {
  if (!canEdit.value || store.savingRoles) return;
  const ok = await store.saveRoleCandidates(roleDraft.value);
  if (ok) {
    rolesDirty.value = false;
    toasts.pushToast('Role candidates saved', 'role_candidates.json updated', 'success');
  } else {
    toasts.pushToast(
      'Role candidates update failed',
      store.rolesError ?? 'Failed to save role candidates',
      'error'
    );
  }
}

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

      <section class="card roles-card">
        <div class="roles-header">
          <div>
            <h2 class="card-title">Role Candidates (<code>role_candidates.json</code>)</h2>
            <p class="text-sm text-muted">
              Eligible <code>backend/model[-effort]</code> model pool per role, dynamically ranked
              by priority tier (<code>primary</code> &gt; <code>reserve</code> &gt;
              <code>low</code>) and live <code>cache_robin</code> quota score (pool order breaks
              ties). Saving requires step-up re-authentication.
              <template v-if="store.roleCandidates">
                Source: <code>{{ store.roleCandidates.source }}</code>.
              </template>
            </p>
          </div>
          <div class="roles-actions">
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              :disabled="store.savingRoles || !rolesDirty"
              @click="resetRoleDraft"
            >
              Reset
            </button>
            <button
              type="button"
              class="btn btn-primary btn-sm"
              :disabled="!canEdit || store.savingRoles || !rolesDirty"
              @click="onSaveRoleCandidates"
            >
              {{ store.savingRoles ? 'Saving...' : 'Save Role Candidates' }}
            </button>
          </div>
        </div>

        <div v-if="store.roleCandidates?.warning" class="alert-error roles-alert" role="alert">
          {{ store.roleCandidates.warning }}
        </div>
        <div v-if="store.rolesError" class="alert-error roles-alert" role="alert">
          {{ store.rolesError }}
        </div>

        <div class="roles-grid">
          <div v-for="role in ROLE_NAMES" :key="role" class="role-box">
            <h3 class="role-name">{{ role }}</h3>
            <div v-if="(roleDraft[role] ?? []).length === 0" class="text-sm text-muted role-empty">
              (built-in default pool)
            </div>
            <ol v-else class="role-list">
              <li v-for="(entry, idx) in roleDraft[role]" :key="`${role}-${idx}-${entry}`" class="role-item">
                <code class="role-entry">{{ entry }}</code>
                <span class="role-item-btns">
                  <button
                    type="button"
                    class="btn btn-secondary btn-xs"
                    :disabled="idx === 0 || store.savingRoles"
                    aria-label="Move up"
                    @click="moveRoleCandidate(role, idx, -1)"
                  >
                    ↑
                  </button>
                  <button
                    type="button"
                    class="btn btn-secondary btn-xs"
                    :disabled="idx === (roleDraft[role]?.length ?? 0) - 1 || store.savingRoles"
                    aria-label="Move down"
                    @click="moveRoleCandidate(role, idx, 1)"
                  >
                    ↓
                  </button>
                  <button
                    type="button"
                    class="btn btn-secondary btn-xs"
                    :disabled="store.savingRoles"
                    aria-label="Remove"
                    @click="removeRoleCandidate(role, idx)"
                  >
                    ×
                  </button>
                </span>
              </li>
            </ol>
            <div v-if="(store.roleCandidates?.ranked?.[role] ?? []).length > 0" class="role-ranked">
              <div class="role-ranked-title text-muted">Live dynamic ranking</div>
              <div
                v-for="row in store.roleCandidates?.ranked?.[role] ?? []"
                :key="`${role}-rank-${row.rank}-${row.candidate}`"
                class="role-ranked-row"
                :class="{ 'is-selected': row.selected }"
              >
                <span class="role-rank-num mono">#{{ row.rank }}</span>
                <code class="role-rank-cand">{{ row.candidate }}</code>
                <span class="role-tier-badge" :class="`tier-${row.tier}`">
                  {{ row.tier }}<template v-if="row.priority != null"> p{{ row.priority }}</template>
                </span>
                <span class="role-rank-meta text-muted mono">
                  {{ row.quota_bucket }} ·
                  {{
                    row.tier === 'unavailable' || row.tier === 'missing'
                      ? row.status
                      : `score ${row.score.toFixed(2)}`
                  }}
                </span>
              </div>
            </div>
            <form class="role-add-form" @submit.prevent="addRoleCandidate(role)">
              <input
                v-model="roleInputs[role]"
                type="text"
                class="input role-input"
                placeholder="e.g. agy/sonnet-high"
                :disabled="store.savingRoles"
              />
              <button
                type="submit"
                class="btn btn-secondary btn-sm"
                :disabled="store.savingRoles || !(roleInputs[role] ?? '').trim()"
              >
                Add
              </button>
            </form>
          </div>
        </div>
      </section>

      <section class="card manage-hint">
        <h2 class="card-title">Managing accounts</h2>
        <p class="text-sm text-muted">
          Account changes are human-only and not available from the Web UI. Use the CLI:
        </p>
        <pre class="mono text-sm hint-code">mini_harness account add|priority|enable|disable|remove ...
mini_harness role coder add agy/sonnet-high</pre>
        <p class="text-sm text-muted">
          or Telegram (private admin DM, with step-up): <span class="mono">/accounts ...</span> or
          <span class="mono">/role ...</span>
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
.roles-card {
  margin-top: 20px;
}
.roles-header {
  display: flex;
  flex-wrap: wrap;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 14px;
}
.roles-actions {
  display: flex;
  gap: 8px;
}
.roles-alert {
  margin-bottom: 12px;
}
.roles-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(280px, 1fr));
  gap: 14px;
}
.role-box {
  border: 1px solid var(--border, rgba(128, 128, 128, 0.25));
  border-radius: 8px;
  padding: 12px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.role-name {
  margin: 0;
  font-size: 0.95rem;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.04em;
}
.role-list {
  margin: 0;
  padding-left: 18px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.role-item {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 6px;
}
.role-entry {
  word-break: break-all;
}
.role-item-btns {
  display: inline-flex;
  gap: 4px;
  flex-shrink: 0;
}
.btn-xs {
  padding: 2px 6px;
  font-size: 0.75rem;
}
.role-add-form {
  display: flex;
  gap: 6px;
  margin-top: auto;
}
.role-input {
  flex: 1;
  min-width: 0;
}
.role-ranked {
  border-top: 1px dashed var(--border, rgba(128, 128, 128, 0.25));
  padding-top: 6px;
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 0.78rem;
}
.role-ranked-title {
  font-size: 0.72rem;
  text-transform: uppercase;
  letter-spacing: 0.04em;
}
.role-ranked-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
  padding: 2px 4px;
  border-radius: 4px;
}
.role-ranked-row.is-selected {
  background: rgba(56, 189, 248, 0.12);
}
.role-rank-num {
  font-weight: 600;
}
.role-tier-badge {
  padding: 1px 5px;
  border-radius: 4px;
  font-size: 0.7rem;
  font-weight: 600;
  background: rgba(128, 128, 128, 0.18);
}
.role-tier-badge.tier-primary {
  background: rgba(34, 197, 94, 0.18);
  color: #4ade80;
}
.role-tier-badge.tier-reserve {
  background: rgba(245, 158, 11, 0.18);
  color: #fbbf24;
}
.role-tier-badge.tier-low,
.role-tier-badge.tier-unavailable,
.role-tier-badge.tier-missing {
  background: rgba(239, 68, 68, 0.16);
  color: #f87171;
}
.role-rank-meta {
  font-size: 0.72rem;
}
</style>
