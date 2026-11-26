import { defineStore } from 'pinia';
import { ref } from 'vue';
import { apiGet, apiPost } from '@/api/http';
import type {
  ConnView,
  CreateTokenOptions,
  CreateTokenResponse,
  Overview,
  TokenActionResponse,
  TokenRole,
  TokenView,
} from '@/types/api';
import { useToastsStore } from './toasts';

export const useFleetStore = defineStore('fleet', () => {
  const overview = ref<Overview>({
    workers: 0,
    clients: 0,
    controllers: 0,
    tokens_active: 0,
    tokens_frozen: 0,
    tokens_revoked: 0,
    acp: { active: 0, max: 0 },
  });
  const connections = ref<ConnView[]>([]);
  const tokens = ref<TokenView[]>([]);
  const loading = ref(false);
  const error = ref('');
  const sseConnected = ref(false);
  const lastUpdatedAt = ref<number | null>(null);

  let eventSource: EventSource | null = null;
  let refreshTimer: number | null = null;

  async function refreshOverview(): Promise<void> {
    overview.value = await apiGet<Overview>('/api/overview');
  }

  async function refreshConnections(): Promise<void> {
    const res = await apiGet<{ connections: ConnView[] }>('/api/connections');
    connections.value = res.connections ?? [];
  }

  async function refreshTokens(): Promise<void> {
    const res = await apiGet<{ tokens: TokenView[] }>('/api/tokens');
    tokens.value = res.tokens ?? [];
  }

  async function refreshAll(): Promise<void> {
    loading.value = true;
    error.value = '';
    try {
      await Promise.all([refreshOverview(), refreshConnections(), refreshTokens()]);
      lastUpdatedAt.value = Date.now();
    } catch (err) {
      error.value = err instanceof Error ? err.message : 'Failed to refresh fleet data';
    } finally {
      loading.value = false;
    }
  }

  function scheduleRefresh(): void {
    if (typeof window === 'undefined') return;
    if (refreshTimer !== null) {
      window.clearTimeout(refreshTimer);
    }
    refreshTimer = window.setTimeout(() => {
      refreshTimer = null;
      void refreshAll();
    }, 120);
  }

  function connectSse(): void {
    if (typeof window === 'undefined' || eventSource) return;

    const es = new EventSource('/api/events');
    eventSource = es;

    es.onopen = () => {
      sseConnected.value = true;
    };

    es.onerror = () => {
      sseConnected.value = false;
    };

    es.addEventListener('conn', () => {
      scheduleRefresh();
    });

    es.addEventListener('token', () => {
      scheduleRefresh();
    });
  }

  function disconnectSse(): void {
    if (refreshTimer !== null && typeof window !== 'undefined') {
      window.clearTimeout(refreshTimer);
      refreshTimer = null;
    }
    if (eventSource) {
      eventSource.close();
      eventSource = null;
    }
    sseConnected.value = false;
  }

  async function disconnectConnection(connId: number): Promise<boolean> {
    const toasts = useToastsStore();
    try {
      const res = await apiPost<{ disconnected: boolean }>(
        `/api/connections/${encodeURIComponent(String(connId))}/disconnect`,
        {}
      );
      if (res.disconnected) {
        toasts.pushToast('Connection disconnected', `Connection #${connId} closed.`, 'info');
      } else {
        toasts.pushToast('Connection already closed', `Connection #${connId} was not active.`, 'warning');
      }
      await refreshAll();
      return res.disconnected;
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Disconnect failed';
      toasts.pushToast('Disconnect failed', msg, 'error');
      throw err;
    }
  }

  async function createToken(
    name: string,
    role: TokenRole,
    opts: CreateTokenOptions = {}
  ): Promise<CreateTokenResponse> {
    const toasts = useToastsStore();
    const res = await apiPost<CreateTokenResponse>('/api/tokens', {
      name: name.trim(),
      role,
      ...opts,
    });
    toasts.pushSecret({
      id: res.token.id,
      name: res.token.name,
      role: String(res.token.role),
      secret: res.secret,
    });
    await refreshAll();
    return res;
  }

  async function runTokenAction(
    id: string,
    action: 'freeze' | 'unfreeze' | 'revoke'
  ): Promise<TokenActionResponse> {
    const toasts = useToastsStore();
    const res = await apiPost<TokenActionResponse>(
      `/api/tokens/${encodeURIComponent(id)}/${action}`,
      {}
    );
    const kickedNote =
      typeof res.kicked === 'number' && res.kicked > 0
        ? ` (${res.kicked} active connection${res.kicked === 1 ? '' : 's'} closed)`
        : '';
    const past = action === 'freeze' ? 'frozen' : action === 'unfreeze' ? 'unfrozen' : 'revoked';
    toasts.pushToast(`Token ${past}`, `${res.token.name} (${res.token.id})${kickedNote}`, 'success');
    await refreshAll();
    return res;
  }

  function reset(): void {
    disconnectSse();
    connections.value = [];
    tokens.value = [];
    error.value = '';
    lastUpdatedAt.value = null;
    overview.value = {
      workers: 0,
      clients: 0,
      controllers: 0,
      tokens_active: 0,
      tokens_frozen: 0,
      tokens_revoked: 0,
      acp: { active: 0, max: 0 },
    };
  }

  return {
    overview,
    connections,
    tokens,
    loading,
    error,
    sseConnected,
    lastUpdatedAt,
    refreshOverview,
    refreshConnections,
    refreshTokens,
    refreshAll,
    connectSse,
    disconnectSse,
    disconnectConnection,
    createToken,
    freezeToken: (id: string) => runTokenAction(id, 'freeze'),
    unfreezeToken: (id: string) => runTokenAction(id, 'unfreeze'),
    revokeToken: (id: string) => runTokenAction(id, 'revoke'),
    reset,
  };
});
