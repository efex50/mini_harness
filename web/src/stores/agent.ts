import { defineStore } from 'pinia';
import { computed, ref, watch } from 'vue';
import { apiGet, apiPost } from '@/api/http';
import type {
  AdminLevel,
  AgentConfigResponse,
  AgentStatus,
  AgentStreamEnvelope,
  BackendInfo,
  ChatMessage,
  MessagePart,
  ModelInfo,
  PendingApproval,
} from '@/types/api';
import { useToastsStore } from './toasts';

let msgSeq = 0;

export const useAgentStore = defineStore('agent', () => {
  const backends = ref<BackendInfo[]>([]);
  const selectedBackend = ref('');
  const selectedModel = ref('');
  const selectedReasoning = ref('');
  const availableModels = ref<ModelInfo[]>([]);

  const liveBackend = ref('');
  const liveModel = ref<string | null>(null);
  const liveAvailableReasoning = ref<ModelInfo[]>([]);
  const liveHasConfig = ref(false);

  const busy = ref(false);
  const turnStartedAt = ref<number | null>(null);
  const activity = ref('');
  const messages = ref<ChatMessage[]>([]);
  const pendingApprovals = ref<PendingApproval[]>([]);
  const sseConnected = ref(false);
  const lastEventId = ref(-1);
  const configError = ref('');
  const sending = ref(false);

  let eventSource: EventSource | null = null;
  let fallbackTurn = 0;
  let configInitialized = false;

  const activeBackendInfo = computed<BackendInfo | undefined>(() =>
    backends.value.find((b) => b.id === selectedBackend.value)
  );

  const modelOptions = computed<ModelInfo[]>(() => {
    const preset = activeBackendInfo.value?.models ?? [];
    if (
      availableModels.value.length > 0 &&
      selectedBackend.value !== '' &&
      selectedBackend.value === liveBackend.value
    ) {
      const presetById = new Map(preset.map((m) => [m.id, m]));
      const seen = new Set<string>();
      const merged: ModelInfo[] = [];
      for (const m of availableModels.value) {
        if (seen.has(m.id)) continue;
        seen.add(m.id);
        const p = presetById.get(m.id);
        merged.push({
          ...m,
          reasoning_levels: m.reasoning_levels ?? p?.reasoning_levels,
        });
      }
      for (const m of preset) {
        if (seen.has(m.id)) continue;
        seen.add(m.id);
        merged.push(m);
      }
      return merged;
    }
    return preset;
  });

  const reasoningLevels = computed<string[]>(() => {
    const activeBackend = activeBackendInfo.value;
    const effectiveModel =
      selectedModel.value ||
      (selectedBackend.value === liveBackend.value ? (liveModel.value ?? '') : '');

    if (
      selectedBackend.value !== '' &&
      selectedBackend.value === liveBackend.value &&
      liveHasConfig.value &&
      (effectiveModel === (liveModel.value ?? '') || !selectedModel.value)
    ) {
      return liveAvailableReasoning.value.map((r) => r.id);
    }

    if (effectiveModel) {
      const m = modelOptions.value.find((x) => x.id === effectiveModel);
      if (m && Array.isArray(m.reasoning_levels)) {
        return m.reasoning_levels;
      }
    }

    if (activeBackend && Array.isArray(activeBackend.default_reasoning_levels)) {
      return activeBackend.default_reasoning_levels;
    }

    return [];
  });

  function reconcileSelection(): void {
    if (
      selectedModel.value &&
      !modelOptions.value.some((m) => m.id === selectedModel.value)
    ) {
      selectedModel.value = '';
    }

    const levels = reasoningLevels.value;
    if (levels.length === 0) {
      selectedReasoning.value = '';
    } else if (!levels.includes(selectedReasoning.value)) {
      if (levels.includes('default')) {
        selectedReasoning.value = 'default';
      } else if (levels.includes('medium')) {
        selectedReasoning.value = 'medium';
      } else if (levels.includes('high')) {
        selectedReasoning.value = 'high';
      } else {
        selectedReasoning.value = levels[0] ?? '';
      }
    }
  }

  watch(selectedBackend, () => {
    reconcileSelection();
  });

  watch([selectedBackend, selectedModel, reasoningLevels], () => {
    reconcileSelection();
  });

  function applyStatusSnapshot(st: AgentStatus, initializeSelection: boolean): void {
    liveBackend.value = st.backend ?? '';
    liveModel.value = st.model ?? null;
    availableModels.value = Array.isArray(st.available_models) ? st.available_models : [];
    liveAvailableReasoning.value = Array.isArray(st.available_reasoning)
      ? st.available_reasoning
      : [];
    liveHasConfig.value = Boolean(st.has_live_config);
    pendingApprovals.value = Array.isArray(st.pending_approvals) ? st.pending_approvals : [];

    busy.value = Boolean(st.busy);
    if (busy.value) {
      if (typeof st.turn_started_at_ms === 'number' && st.turn_started_at_ms > 0) {
        turnStartedAt.value = st.turn_started_at_ms;
      } else if (!turnStartedAt.value) {
        turnStartedAt.value = Date.now();
      }
      if (!activity.value) {
        activity.value = `Running ${st.backend || 'agent'}...`;
      }
    } else {
      turnStartedAt.value = null;
      activity.value = '';
    }

    if (initializeSelection) {
      selectedBackend.value = st.backend || backends.value[0]?.id || '';
      selectedModel.value = st.model ?? '';
      selectedReasoning.value = st.reasoning ?? '';
      configInitialized = true;
    }

    reconcileSelection();
  }

  function ensureOpenAssistantMessage(turn: number, tsMs: number): ChatMessage {
    const last = messages.value[messages.value.length - 1];
    if (last && last.role === 'assistant' && last.open && last.turn === turn) {
      return last;
    }
    if (last && last.role === 'assistant' && last.open) {
      last.open = false;
    }
    const msg: ChatMessage = {
      uid: `msg-${++msgSeq}`,
      role: 'assistant',
      turn,
      tsMs,
      open: true,
      parts: [],
    };
    messages.value.push(msg);
    return msg;
  }

  function closeOpenAssistantMessage(): void {
    for (let i = messages.value.length - 1; i >= 0; i -= 1) {
      const m = messages.value[i];
      if (m && m.role === 'assistant' && m.open) {
        m.open = false;
      }
    }
  }

  function currentTurnNumber(evTurn?: number): number {
    if (typeof evTurn === 'number' && Number.isFinite(evTurn)) {
      fallbackTurn = Math.max(fallbackTurn, evTurn);
      return evTurn;
    }
    return fallbackTurn;
  }

  function parseLevel(v: unknown): AdminLevel | undefined {
    return v === 'viewer' || v === 'operator' || v === 'admin' ? v : undefined;
  }

  function markApprovalResolved(reqId: string, allowed: boolean): void {
    pendingApprovals.value = pendingApprovals.value.filter((p) => p.req_id !== reqId);
    for (const msg of messages.value) {
      for (const part of msg.parts) {
        if (part.kind === 'approval_request' && part.req_id === reqId) {
          part.resolved = true;
          part.allowed = allowed;
        }
      }
    }
  }

  function handleStreamEvent(ev: AgentStreamEnvelope): void {
    if (typeof ev.id === 'number') {
      if (ev.id <= lastEventId.value) return;
      lastEventId.value = ev.id;
    }

    const payload = ev.payload;
    if (!payload || typeof payload !== 'object') return;
    const tsMs = typeof ev.ts_ms === 'number' && ev.ts_ms > 0 ? ev.ts_ms : Date.now();
    const toasts = useToastsStore();

    switch (payload.kind) {
      case 'reset': {
        messages.value = [];
        pendingApprovals.value = [];
        busy.value = false;
        turnStartedAt.value = null;
        activity.value = '';
        fallbackTurn = 0;
        break;
      }

      case 'user': {
        closeOpenAssistantMessage();
        const turn = currentTurnNumber(ev.turn);
        const text = typeof payload.text === 'string' ? payload.text : '';
        messages.value.push({
          uid: `msg-${++msgSeq}`,
          role: 'user',
          turn,
          tsMs,
          open: false,
          parts: [{ kind: 'text', text }],
        });
        break;
      }

      case 'turn_start': {
        if (typeof ev.turn === 'number') {
          fallbackTurn = ev.turn;
        } else {
          fallbackTurn += 1;
        }
        const turn = currentTurnNumber(ev.turn);
        busy.value = true;
        turnStartedAt.value = tsMs;
        const backendName = typeof payload.backend === 'string' && payload.backend ? payload.backend : 'agent';
        activity.value = `Starting ${backendName}...`;
        ensureOpenAssistantMessage(turn, tsMs);
        break;
      }

      case 'agent': {
        const text = typeof payload.text === 'string' ? payload.text : '';
        if (!text) break;
        const turn = currentTurnNumber(ev.turn);
        const msg = ensureOpenAssistantMessage(turn, tsMs);
        const lastPart = msg.parts[msg.parts.length - 1];
        if (lastPart && lastPart.kind === 'text') {
          lastPart.text += text;
        } else {
          msg.parts.push({ kind: 'text', text });
        }
        if (!activity.value || activity.value.startsWith('Starting ') || activity.value === 'Thinking...') {
          activity.value = 'Writing response...';
        }
        break;
      }

      case 'thought': {
        const text = typeof payload.text === 'string' ? payload.text : '';
        if (!text) break;
        const turn = currentTurnNumber(ev.turn);
        const msg = ensureOpenAssistantMessage(turn, tsMs);
        const lastPart = msg.parts[msg.parts.length - 1];
        if (lastPart && lastPart.kind === 'thought') {
          lastPart.text += text;
        } else {
          msg.parts.push({ kind: 'thought', text });
        }
        activity.value = 'Thinking...';
        break;
      }

      case 'tool_call':
      case 'tool_update': {
        const id = typeof payload.id === 'string' ? payload.id : '';
        if (!id) break;
        const turn = currentTurnNumber(ev.turn);
        const msg = ensureOpenAssistantMessage(turn, tsMs);
        const title = typeof payload.title === 'string' && payload.title ? payload.title : undefined;
        const status = typeof payload.status === 'string' && payload.status ? payload.status : undefined;
        const output =
          'output' in payload && typeof payload.output === 'string' ? payload.output : undefined;

        const existing = msg.parts.find(
          (p): p is Extract<MessagePart, { kind: 'tool_call' }> => p.kind === 'tool_call' && p.id === id
        );
        if (existing) {
          if (title) existing.title = title;
          if (status) existing.status = status;
          if (output !== undefined) existing.output = output;
        } else {
          msg.parts.push({
            kind: 'tool_call',
            id,
            title: title ?? 'Tool call',
            status: status ?? 'running',
            output: output ?? null,
          });
        }

        const effectiveTitle = existing?.title ?? title ?? 'tool';
        const effectiveStatus = (status ?? existing?.status ?? '').toLowerCase();
        if (
          effectiveStatus === 'pending' ||
          effectiveStatus === 'in_progress' ||
          effectiveStatus === 'running'
        ) {
          activity.value = `Running ${effectiveTitle}...`;
        }
        break;
      }

      case 'tool': {
        const turn = currentTurnNumber(ev.turn);
        const msg = ensureOpenAssistantMessage(turn, tsMs);
        msg.parts.push({
          kind: 'tool',
          name: typeof payload.name === 'string' ? payload.name : 'tool',
          summary: typeof payload.summary === 'string' ? payload.summary : '',
          is_error: Boolean(payload.is_error),
        });
        break;
      }

      case 'approval_request': {
        const reqId = typeof payload.req_id === 'string' ? payload.req_id : '';
        if (!reqId) break;
        const tool = typeof payload.tool === 'string' ? payload.tool : 'tool';
        const summary = typeof payload.summary === 'string' ? payload.summary : '';
        const args = payload.args ?? {};
        const requiredLevel = parseLevel(payload.required_level);
        const turn = currentTurnNumber(ev.turn);
        const msg = ensureOpenAssistantMessage(turn, tsMs);

        const exists = msg.parts.some(
          (p) => p.kind === 'approval_request' && p.req_id === reqId
        );
        if (!exists) {
          msg.parts.push({
            kind: 'approval_request',
            req_id: reqId,
            tool,
            summary,
            args,
            required_level: requiredLevel,
            resolved: false,
          });
        }
        if (!pendingApprovals.value.some((p) => p.req_id === reqId)) {
          pendingApprovals.value.push({
            req_id: reqId,
            tool,
            summary,
            args,
            required_level: requiredLevel,
          });
        }
        activity.value = `Awaiting approval for ${tool}...`;
        break;
      }

      case 'approval_resolved': {
        const reqId = typeof payload.req_id === 'string' ? payload.req_id : '';
        if (!reqId) break;
        markApprovalResolved(reqId, Boolean(payload.allowed));
        break;
      }

      case 'token_secret': {
        const turn = currentTurnNumber(ev.turn);
        const msg = ensureOpenAssistantMessage(turn, tsMs);
        const id = typeof payload.id === 'string' ? payload.id : '';
        const name = typeof payload.name === 'string' ? payload.name : '';
        const role = typeof payload.role === 'string' ? payload.role : '';
        const secret = typeof payload.secret === 'string' ? payload.secret : undefined;
        const redacted = Boolean(payload.redacted) || !secret;

        msg.parts.push({
          kind: 'token_secret',
          id,
          name,
          role,
          secret: redacted ? undefined : secret,
          redacted,
        });

        if (!redacted && secret) {
          toasts.pushSecret({ id, name, role, secret });
        }
        break;
      }

      case 'blocked': {
        const turn = currentTurnNumber(ev.turn);
        const msg = ensureOpenAssistantMessage(turn, tsMs);
        msg.parts.push({
          kind: 'blocked',
          title: typeof payload.title === 'string' ? payload.title : 'Blocked tool',
        });
        break;
      }

      case 'status': {
        const text = typeof payload.text === 'string' ? payload.text : '';
        if (!text) break;
        const turn = currentTurnNumber(ev.turn);
        const msg = ensureOpenAssistantMessage(turn, tsMs);
        msg.parts.push({ kind: 'status', text });
        break;
      }

      case 'config_updated': {
        if ('status' in payload && payload.status && typeof payload.status === 'object') {
          applyStatusSnapshot(payload.status as AgentStatus, !configInitialized);
        }
        break;
      }

      case 'error': {
        const text =
          (typeof payload.text === 'string' && payload.text) ||
          (typeof payload.message === 'string' && payload.message) ||
          (typeof payload.error === 'string' && payload.error) ||
          'Agent error';
        const turn = currentTurnNumber(ev.turn);
        const msg = ensureOpenAssistantMessage(turn, tsMs);
        msg.parts.push({ kind: 'error', text });
        break;
      }

      case 'turn_done': {
        const turn = currentTurnNumber(ev.turn);
        if (payload.ok === false && typeof payload.error === 'string' && payload.error) {
          const msg = ensureOpenAssistantMessage(turn, tsMs);
          msg.parts.push({ kind: 'error', text: payload.error });
        }
        closeOpenAssistantMessage();
        busy.value = false;
        turnStartedAt.value = null;
        activity.value = '';
        void loadConfig();
        break;
      }

      default:
        break;
    }
  }

  async function loadConfig(): Promise<void> {
    configError.value = '';
    try {
      const cfg = await apiGet<AgentConfigResponse>('/api/agent/config');
      backends.value = cfg.backends ?? [];
      if (cfg.status) {
        applyStatusSnapshot(cfg.status, !configInitialized);
      } else if (!configInitialized) {
        selectedBackend.value = backends.value[0]?.id ?? '';
        selectedModel.value = '';
        selectedReasoning.value = '';
        configInitialized = true;
        reconcileSelection();
      }
    } catch (err) {
      configError.value = err instanceof Error ? err.message : 'Failed to load agent config';
    }
  }

  function connectStream(): void {
    if (typeof window === 'undefined' || eventSource) return;

    const es = new EventSource('/api/agent/stream');
    eventSource = es;

    es.onopen = () => {
      sseConnected.value = true;
    };

    es.onerror = () => {
      sseConnected.value = false;
    };

    es.onmessage = (rawEvent: MessageEvent<string>) => {
      try {
        const parsed = JSON.parse(rawEvent.data) as AgentStreamEnvelope;
        handleStreamEvent(parsed);
      } catch {
        // Ignore malformed frame.
      }
    };
  }

  function disconnectStream(): void {
    if (eventSource) {
      eventSource.close();
      eventSource = null;
    }
    sseConnected.value = false;
  }

  async function sendPrompt(text: string): Promise<void> {
    const trimmed = text.trim();
    if (!trimmed) return;
    sending.value = true;
    try {
      await apiPost('/api/agent/prompt', {
        text: trimmed,
        backend: selectedBackend.value || undefined,
        model: selectedModel.value || undefined,
        reasoning:
          reasoningLevels.value.length > 0 && selectedReasoning.value
            ? selectedReasoning.value
            : undefined,
      });
    } finally {
      sending.value = false;
    }
  }

  async function cancel(): Promise<void> {
    const toasts = useToastsStore();
    try {
      await apiPost('/api/agent/cancel', {});
      toasts.pushToast('Cancellation requested', 'Signaled the active agent turn to stop.', 'info');
    } catch (err) {
      toasts.pushToast(
        'Cancel failed',
        err instanceof Error ? err.message : 'Could not cancel active turn',
        'error'
      );
    }
  }

  async function resetAgent(): Promise<void> {
    const toasts = useToastsStore();
    try {
      await apiPost('/api/agent/reset', {});
      toasts.pushToast('Agent session reset', 'Conversation and ACP session cleared.', 'info');
    } catch (err) {
      toasts.pushToast(
        'Reset failed',
        err instanceof Error ? err.message : 'Could not reset agent session',
        'error'
      );
    }
  }

  async function approve(reqId: string, allow: boolean): Promise<void> {
    const toasts = useToastsStore();
    try {
      await apiPost('/api/agent/approve', { req_id: reqId, allow });
      markApprovalResolved(reqId, allow);
    } catch (err) {
      toasts.pushToast(
        'Approval failed',
        err instanceof Error ? err.message : 'Could not submit decision',
        'error'
      );
    }
  }

  function clearLocal(): void {
    disconnectStream();
    messages.value = [];
    pendingApprovals.value = [];
    busy.value = false;
    turnStartedAt.value = null;
    activity.value = '';
    lastEventId.value = -1;
    fallbackTurn = 0;
    configInitialized = false;
    liveBackend.value = '';
    liveModel.value = null;
    liveAvailableReasoning.value = [];
    liveHasConfig.value = false;
    availableModels.value = [];
    selectedBackend.value = '';
    selectedModel.value = '';
    selectedReasoning.value = '';
  }

  return {
    backends,
    reasoningLevels,
    selectedBackend,
    selectedModel,
    selectedReasoning,
    modelOptions,
    busy,
    turnStartedAt,
    activity,
    messages,
    pendingApprovals,
    sseConnected,
    lastEventId,
    configError,
    sending,
    loadConfig,
    connectStream,
    disconnectStream,
    sendPrompt,
    cancel,
    resetAgent,
    approve,
    clearLocal,
  };
});
