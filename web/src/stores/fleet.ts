import { defineStore } from 'pinia';
import { computed, ref } from 'vue';
import {
  fetchPairings,
  apiDelete,
  apiGet,
  apiPatch,
  apiPost,
  approveWorker as apiApproveWorker,
  enrollWorker as apiEnrollWorker,
  freezeWorker as apiFreezeWorker,
  reactivateWorker as apiReactivateWorker,
  rejectWorker as apiRejectWorker,
  revokeWorker as apiRevokeWorker,
  unfreezeWorker as apiUnfreezeWorker,
} from '@/api/http';
import type {
  ConnView,
  CreateTokenOptions,
  CreateTokenResponse,
  EnrollWorkerRequest,
  EnrollWorkerResponse,
  FleetAlertEvent,
  Overview,
  PairingPublicView,
  TokenActionResponse,
  TokenRole,
  TokenView,
  WorkerControlAction,
  WorkerFreezeResponse,
  WorkerInventoryView,
  WorkerRevokeResponse,
  WorkersResponse,
  WorkerUnfreezeResponse,
} from '@/types/api';
import { useNotificationsStore } from './notifications';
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
  const workers = ref<WorkerInventoryView[]>([]);
  const pairings = ref<PairingPublicView[]>([]);
  const pendingPairingsCount = computed(() => pairings.value.length);
  const serverVersion = ref('');
  const inventoryPersistent = ref(true);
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

  async function refreshWorkers(): Promise<void> {
    const res = await apiGet<WorkersResponse>('/api/workers');
    workers.value = res.workers ?? [];
    serverVersion.value = res.server_version ?? '';
    inventoryPersistent.value = res.persistent ?? true;
  }

  async function refreshPairings(): Promise<void> {
    const res = await fetchPairings();
    pairings.value = res.pairings ?? [];
  }

  async function refreshAll(): Promise<void> {
    loading.value = true;
    error.value = '';
    try {
      await Promise.all([
        refreshOverview(),
        refreshConnections(),
        refreshTokens(),
        refreshWorkers(),
      ]);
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

    for (const name of ['pairing.pending', 'pairing.approved', 'pairing.denied', 'pairing.expired']) {
      es.addEventListener(name, () => {
        void refreshPairings().catch(() => {
          // Pairing list may be unavailable for non-admin roles.
        });
      });
    }

    es.addEventListener('alert', (ev) => {
      try {
        const raw = (ev as MessageEvent<string>).data;
        if (!raw) return;
        const parsed = JSON.parse(raw) as FleetAlertEvent;
        useNotificationsStore().handleAlert(parsed);
      } catch {
        // Ignore malformed SSE alert payloads.
      }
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

  async function controlWorker(id: string, action: WorkerControlAction): Promise<void> {
    const toasts = useToastsStore();
    try {
      await apiPost(`/api/workers/${encodeURIComponent(id)}/control`, { action });
      toasts.pushToast('Worker control', `${action} sent to ${id}`, 'success');
    } catch (err) {
      const msg = err instanceof Error ? err.message : `${action} failed`;
      toasts.pushToast(`Worker ${action} failed`, msg, 'error');
      throw err;
    } finally {
      await refreshAll();
    }
  }

  async function patchWorker(
    id: string,
    patch: {
      extra_tags?: string[];
      removed_tags?: string[];
      notes?: string;
      approved_tags?: string[];
    }
  ): Promise<void> {
    const toasts = useToastsStore();
    try {
      await apiPatch(`/api/workers/${encodeURIComponent(id)}`, patch);
      toasts.pushToast('Worker updated', id, 'success');
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Update failed';
      toasts.pushToast('Worker update failed', msg, 'error');
      throw err;
    } finally {
      await refreshAll();
    }
  }

  async function forgetWorker(id: string): Promise<void> {
    const toasts = useToastsStore();
    try {
      await apiDelete(`/api/workers/${encodeURIComponent(id)}`);
      toasts.pushToast('Worker forgotten', id, 'info');
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Forget failed';
      toasts.pushToast('Forget worker failed', msg, 'error');
      throw err;
    } finally {
      await refreshAll();
    }
  }

  async function enrollWorker(payload: EnrollWorkerRequest): Promise<EnrollWorkerResponse> {
    const res = await apiEnrollWorker(payload);
    await refreshAll();
    return res;
  }

  async function approveWorker(id: string): Promise<void> {
    const toasts = useToastsStore();
    try {
      await apiApproveWorker(id);
      toasts.pushToast('Worker approved', id, 'success');
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Approval failed';
      toasts.pushToast('Approve worker failed', msg, 'error');
      throw err;
    } finally {
      await refreshAll();
    }
  }

  async function rejectWorker(id: string): Promise<void> {
    const toasts = useToastsStore();
    try {
      await apiRejectWorker(id);
      toasts.pushToast('Worker rejected', id, 'info');
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Rejection failed';
      toasts.pushToast('Reject worker failed', msg, 'error');
      throw err;
    } finally {
      await refreshAll();
    }
  }

  async function freezeWorker(id: string): Promise<WorkerFreezeResponse> {
    const toasts = useToastsStore();
    try {
      const res = await apiFreezeWorker(id);
      const kickedNote =
        typeof res.kicked === 'number' && res.kicked > 0
          ? ` (${res.kicked} connection${res.kicked === 1 ? '' : 's'} closed)`
          : '';
      toasts.pushToast('Worker frozen', `${id}${kickedNote}`, 'success');
      return res;
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Freeze failed';
      toasts.pushToast('Freeze worker failed', msg, 'error');
      throw err;
    } finally {
      await refreshAll();
    }
  }

  async function unfreezeWorker(id: string): Promise<WorkerUnfreezeResponse> {
    const toasts = useToastsStore();
    try {
      const res = await apiUnfreezeWorker(id);
      toasts.pushToast('Worker unfrozen', id, 'success');
      return res;
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Unfreeze failed';
      toasts.pushToast('Unfreeze worker failed', msg, 'error');
      throw err;
    } finally {
      await refreshAll();
    }
  }

  async function revokeWorker(id: string): Promise<WorkerRevokeResponse> {
    const toasts = useToastsStore();
    try {
      const res = await apiRevokeWorker(id);
      const kickedNote =
        typeof res.kicked === 'number' && res.kicked > 0
          ? ` (${res.kicked} connection${res.kicked === 1 ? '' : 's'} closed)`
          : '';
      toasts.pushToast('Worker identity revoked', `${id}${kickedNote}`, 'success');
      return res;
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Revoke failed';
      toasts.pushToast('Revoke worker failed', msg, 'error');
      throw err;
    } finally {
      await refreshAll();
    }
  }

  async function reactivateWorker(
    id: string,
    ttlSecs?: number
  ): Promise<EnrollWorkerResponse> {
    const toasts = useToastsStore();
    try {
      const res = await apiReactivateWorker(id, ttlSecs);
      await refreshAll();
      return res;
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Reactivation failed';
      toasts.pushToast('Reactivate worker failed', msg, 'error');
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
    workers.value = [];
    pairings.value = [];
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
    workers,
    pairings,
    pendingPairingsCount,
    refreshPairings,
    serverVersion,
    inventoryPersistent,
    loading,
    error,
    sseConnected,
    lastUpdatedAt,
    refreshOverview,
    refreshConnections,
    refreshTokens,
    refreshWorkers,
    controlWorker,
    patchWorker,
    forgetWorker,
    enrollWorker,
    approveWorker,
    rejectWorker,
    freezeWorker,
    unfreezeWorker,
    revokeWorker,
    reactivateWorker,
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
