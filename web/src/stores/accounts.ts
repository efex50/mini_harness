import { defineStore } from 'pinia';
import { computed, ref } from 'vue';
import { fetchAccounts } from '@/api/http';
import type { AccountUsage, QuotaBucket } from '@/types/api';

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
  const loading = ref(false);
  const error = ref<string | null>(null);
  const lastFetched = ref<number | null>(null);

  let timer: number | null = null;
  let listening = false;

  async function refresh(force = false): Promise<void> {
    if (loading.value) return;
    loading.value = true;
    try {
      const resp = await fetchAccounts(force);
      accounts.value = resp.accounts ?? [];
      error.value = null;
      lastFetched.value = Date.now();
    } catch (err) {
      error.value = err instanceof Error ? err.message : 'Failed to load accounts';
    } finally {
      loading.value = false;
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
    loading,
    error,
    lastFetched,
    refresh,
    startPolling,
    stopPolling,
    worstRemaining,
    quotaWarn,
    compactSummary,
  };
});
