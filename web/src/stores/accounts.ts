import { defineStore } from 'pinia';
import { computed, ref } from 'vue';
import {
  fetchAccounts,
  fetchRoleCandidates,
  updateAccountStrategy,
  updateRoleCandidates,
} from '@/api/http';
import type {
  AccountStrategy,
  AccountUsage,
  QuotaBucket,
  RoleCandidatesResponse,
} from '@/types/api';

const POLL_INTERVAL_MS = 60_000;
const WARN_THRESHOLD_PCT = 20;
const MAX_SUMMARY_ENTRIES = 3;

function backendCode(backend: string): string {
  switch (backend.toLowerCase()) {
    case 'claude':
      return 'C';
    case 'agy':
      return 'A';
    case 'opencode':
      return 'DS';
    case 'chatgpt':
      return 'GPT';
    default:
      return backend.slice(0, 2).toUpperCase() || '?';
  }
}

function numericBuckets(account: AccountUsage): QuotaBucket[] {
  return (account.quotas ?? []).filter(
    (b) => !b.disabled && typeof b.remaining_pct === 'number' && Number.isFinite(b.remaining_pct)
  );
}

export const useAccountsStore = defineStore('accounts', () => {
  const accounts = ref<AccountUsage[]>([]);
  const strategy = ref<AccountStrategy>('failover');
  const availableStrategies = ref<AccountStrategy[]>([
    'failover',
    'least_loaded',
    'round_robin',
    'highest_quota',
    'cache_robin',
  ]);
  const savingStrategy = ref(false);
  const loading = ref(false);
  const error = ref<string | null>(null);
  const strategyError = ref<string | null>(null);
  const lastFetched = ref<number | null>(null);

  const roleCandidates = ref<RoleCandidatesResponse | null>(null);
  const loadingRoles = ref(false);
  const savingRoles = ref(false);
  const rolesError = ref<string | null>(null);

  let timer: number | null = null;
  let listening = false;
  let strategyGen = 0;

  async function refresh(force = false): Promise<void> {
    if (loading.value) return;
    loading.value = true;
    const gen = strategyGen;
    try {
      const resp = await fetchAccounts(force);
      accounts.value = Array.isArray(resp.accounts) ? resp.accounts : [];
      if (resp.account_strategy && !savingStrategy.value && gen === strategyGen) {
        strategy.value = resp.account_strategy;
      }
      if (Array.isArray(resp.account_strategies) && resp.account_strategies.length > 0) {
        availableStrategies.value = resp.account_strategies;
      }
      error.value = null;
      lastFetched.value = Date.now();
    } catch (err) {
      error.value = err instanceof Error ? err.message : 'Failed to load accounts';
    } finally {
      loading.value = false;
    }
  }

  async function setStrategy(next: AccountStrategy): Promise<boolean> {
    if (savingStrategy.value) return false;
    const previous = strategy.value;
    savingStrategy.value = true;
    strategyError.value = null;
    strategyGen += 1;
    strategy.value = next;
    try {
      const resp = await updateAccountStrategy(next);
      if (!resp?.account_strategy) {
        throw new Error('Unexpected response from /api/accounts/strategy');
      }
      strategy.value = resp.account_strategy;
      return true;
    } catch (err) {
      strategy.value = previous;
      strategyError.value =
        err instanceof Error ? err.message : 'Failed to update account strategy';
      return false;
    } finally {
      savingStrategy.value = false;
    }
  }

  async function loadRoleCandidates(): Promise<void> {
    if (loadingRoles.value) return;
    loadingRoles.value = true;
    try {
      roleCandidates.value = await fetchRoleCandidates();
      rolesError.value = null;
    } catch (err) {
      rolesError.value = err instanceof Error ? err.message : 'Failed to load role candidates';
    } finally {
      loadingRoles.value = false;
    }
  }

  async function saveRoleCandidates(candidates: Record<string, string[]>): Promise<boolean> {
    if (savingRoles.value) return false;
    savingRoles.value = true;
    rolesError.value = null;
    try {
      roleCandidates.value = await updateRoleCandidates(candidates);
      return true;
    } catch (err) {
      rolesError.value = err instanceof Error ? err.message : 'Failed to save role candidates';
      return false;
    } finally {
      savingRoles.value = false;
    }
  }

  function isVisible(): boolean {
    return typeof document === 'undefined' || document.visibilityState === 'visible';
  }

  function tick(): void {
    if (isVisible()) void refresh();
  }

  function onVisibilityChange(): void {
    if (!isVisible()) return;
    const stale = lastFetched.value === null || Date.now() - lastFetched.value >= POLL_INTERVAL_MS;
    if (stale) void refresh();
  }

  function startPolling(): void {
    if (timer !== null) return;
    if (typeof document !== 'undefined' && !listening) {
      document.addEventListener('visibilitychange', onVisibilityChange);
      listening = true;
    }
    tick();
    timer = window.setInterval(tick, POLL_INTERVAL_MS);
  }

  function stopPolling(): void {
    if (timer !== null) {
      window.clearInterval(timer);
      timer = null;
    }
    if (typeof document !== 'undefined' && listening) {
      document.removeEventListener('visibilitychange', onVisibilityChange);
      listening = false;
    }
  }

  const worstRemaining = computed<number | null>(() => {
    let worst: number | null = null;
    for (const acc of accounts.value) {
      if (!acc.enabled) continue;
      for (const b of numericBuckets(acc)) {
        const pct = b.remaining_pct as number;
        if (worst === null || pct < worst) worst = pct;
      }
    }
    return worst;
  });

  const quotaWarn = computed(
    () => worstRemaining.value !== null && worstRemaining.value < WARN_THRESHOLD_PCT
  );

  /** Short top-bar summary, e.g. "C 72%·5h | A 40% | DS ¥12.3". Empty without data. */
  const compactSummary = computed(() => {
    const parts: string[] = [];
    for (const acc of accounts.value) {
      if (!acc.enabled) continue;
      const code = backendCode(acc.backend);
      const buckets = numericBuckets(acc);
      if (buckets.length > 0) {
        const worst = buckets.reduce((a, b) =>
          (b.remaining_pct as number) < (a.remaining_pct as number) ? b : a
        );
        const label = worst.label && worst.label.length <= 4 ? `·${worst.label}` : '';
        parts.push(`${code} ${Math.round(worst.remaining_pct as number)}%${label}`);
        continue;
      }
      const detail = (acc.quotas ?? []).find((b) => b.detail)?.detail;
      if (detail) {
        const short = detail.length > 12 ? `${detail.slice(0, 11)}…` : detail;
        parts.push(`${code} ${short}`);
      }
      if (parts.length >= MAX_SUMMARY_ENTRIES) break;
    }
    return parts.slice(0, MAX_SUMMARY_ENTRIES).join(' | ');
  });

  return {
    accounts,
    strategy,
    availableStrategies,
    savingStrategy,
    loading,
    error,
    strategyError,
    lastFetched,
    roleCandidates,
    loadingRoles,
    savingRoles,
    rolesError,
    refresh,
    setStrategy,
    loadRoleCandidates,
    saveRoleCandidates,
    startPolling,
    stopPolling,
    worstRemaining,
    quotaWarn,
    compactSummary,
  };
});
