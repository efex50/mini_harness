<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import {
  fetchMainConfig,
  apiListProvisions,
  apiMainAnswerAsk,
  apiMainApprove,
  apiMainCancel,
  apiMainDesigns,
  apiMainHandoffs,
  apiMainHistory,
  apiMainMemory,
  apiMainPrompt,
  apiMainQueueClear,
  apiMainQueueDrop,
  apiMainStatus,
} from '@/api/http';
import ApprovalCard from '@/components/chat/ApprovalCard.vue';
import ChatMessage from '@/components/chat/ChatMessage.vue';
import ProvisionCard from '@/components/ProvisionCard.vue';
import StatusPill from '@/components/StatusPill.vue';
import { applyMessagePartEvent } from '@/lib/messageParts';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type {
  ChatMessage as Message,
  InboxMessage,
  MainDesign,
  MainEvent,
  MainHandoff,
  MainHistoryEntry,
  MainMemoryEntry,
  MainPendingAsk,
  MainStatusResponse,
  ProvisionRequest,
} from '@/types/api';

const session = useSessionStore();
const toasts = useToastsStore();

const status = ref<MainStatusResponse | null>(null);
const history = ref<MainHistoryEntry[]>([]);
const handoffs = ref<MainHandoff[]>([]);
const designs = ref<MainDesign[]>([]);
const memory = ref<MainMemoryEntry[]>([]);
const provisions = ref<ProvisionRequest[]>([]);
const heldProvisions = ref<string[]>([]);

// History is authoritative for finished turns; `live` holds only the running one.
const live = ref<Message[]>([]);
const turnError = ref('');
const loadError = ref('');
const connected = ref(false);
const tab = ref<'handoffs' | 'designs' | 'memory'>('handoffs');
const promptText = ref('');
const sending = ref(false);
const answering = ref('');
const askText = ref<Record<string, string>>({});
const scroller = ref<HTMLElement | null>(null);

let source: EventSource | null = null;
let liveGen = 0;
let liveSeq = 0;
let lastId = 0;
let lastTs = 0;

const busy = computed(() => status.value?.busy ?? false);
const queuedItems = computed<InboxMessage[]>(() => status.value?.queued_items ?? []);

const pendingProvisions = computed(() =>
  provisions.value.filter(
    (p) =>
      p.status.state === 'pending_human' ||
      p.status.state === 'approved' ||
      heldProvisions.value.includes(p.id)
  )
);

const hasDecisions = computed(
  () =>
    pendingProvisions.value.length > 0 ||
    (status.value?.asks.length ?? 0) > 0 ||
    (status.value?.pending_approvals.length ?? 0) > 0
);

function historyMessages(entries: MainHistoryEntry[]): Message[] {
  const out: Message[] = [];
  entries.forEach((entry, i) => {
    if (entry.kind === 'meta') return;
    const tsMs = entry.ts_secs * 1000;
    const role = entry.kind === 'turn' && entry.role === 'user' ? 'user' : 'assistant';
    let msg = out[out.length - 1];
    if (!msg || role === 'user' || msg.role !== role) {
      msg = { uid: `h-${i}`, role, turn: i, tsMs, open: false, parts: [] };
      out.push(msg);
    }
    if (entry.kind === 'turn') {
      msg.parts.push({ kind: 'text', text: entry.text });
    } else if (entry.kind === 'tool') {
      msg.parts.push({ kind: 'tool', name: entry.name, summary: entry.summary, is_error: entry.is_error });
    } else {
      msg.parts.push({ kind: 'status', text: `Subagent ${entry.backend} (${entry.status}): ${entry.task_summary}` });
    }
  });
  return out;
}

const transcript = computed<Message[]>(() => {
  let entries = history.value;
  const first = live.value[0];
  const part = first?.role === 'user' ? first.parts[0] : undefined;
  if (part?.kind === 'text') {
    // The running turn is already partly persisted; show it from the stream only.
    for (let i = entries.length - 1; i >= 0; i -= 1) {
      const e = entries[i];
      if (e.kind === 'turn' && e.role === 'user') {
        if (e.text === part.text) entries = entries.slice(0, i);
        break;
      }
    }
  }
  return [...historyMessages(entries), ...live.value];
});

/** Runs `load` one at a time; calls made meanwhile collapse into one rerun. */
function coalesced(load: () => Promise<void>): () => Promise<void> {
  let running: Promise<void> | null = null;
  let again = false;
  return () => {
    if (running) {
      again = true;
      return running;
    }
    running = (async () => {
      try {
        do {
          again = false;
          await load();
        } while (again);
        loadError.value = '';
      } catch (err) {
        loadError.value = err instanceof Error ? err.message : 'Failed to load Main Agent data';
      } finally {
        running = null;
      }
    })();
    return running;
  };
}

const approvalMode = ref('');

const loadStatus = coalesced(async () => {
  status.value = await apiMainStatus();
  try {
    approvalMode.value = (await fetchMainConfig()).approval_mode;
  } catch {
    // Mode badge is optional; keep the last known value.
  }
});
const loadHistory = coalesced(async () => {
  history.value = (await apiMainHistory()).entries;
});
const loadProvisions = coalesced(async () => {
  provisions.value = (await apiListProvisions()).requests;
});
const loadSidebar = coalesced(async () => {
  const [h, d, m] = await Promise.all([apiMainHandoffs(), apiMainDesigns(), apiMainMemory()]);
  handoffs.value = h.handoffs;
  designs.value = d.designs;
  memory.value = m.memory;
});

function clearLiveIf(gen: number): void {
  if (gen === liveGen) live.value = [];
}

async function resync(): Promise<void> {
  const gen = liveGen;
  await Promise.all([loadStatus(), loadHistory(), loadProvisions(), loadSidebar()]);
  if (status.value && !status.value.busy) clearLiveIf(gen);
}

function liveAssistant(tsMs: number): Message {
  const last = live.value[live.value.length - 1];
  if (last?.role === 'assistant') return last;
  live.value.push({ uid: `l-${++liveSeq}`, role: 'assistant', turn: liveGen, tsMs, open: true, parts: [] });
  return live.value[live.value.length - 1];
}

function handleEvent(ev: MainEvent): void {
  // Ids restart with the server, so a replay is only an old id with an old timestamp.
  if (ev.id <= lastId && ev.ts_ms <= lastTs) return;
  lastId = ev.id;
  lastTs = ev.ts_ms;
  const payload = ev.payload;

  switch (ev.kind) {
    case 'user':
      liveGen += 1;
      turnError.value = '';
      live.value = [
        {
          uid: `l-${++liveSeq}`,
          role: 'user',
          turn: liveGen,
          tsMs: ev.ts_ms,
          open: false,
          parts: [{ kind: 'text', text: 'text' in payload && typeof payload.text === 'string' ? payload.text : '' }],
        },
      ];
      break;
    case 'turn_start':
      if (status.value) status.value.busy = true;
      void loadStatus();
      break;
    case 'agent':
    case 'thought':
    case 'tool_call':
    case 'tool_update':
    case 'tool':
    case 'blocked':
    case 'status':
    case 'error':
      applyMessagePartEvent(liveAssistant(ev.ts_ms).parts, payload);
      break;
    case 'turn_done': {
      if (payload.kind === 'turn_done' && payload.ok === false) {
        turnError.value = typeof payload.error === 'string' ? payload.error : 'The turn failed';
      }
      const gen = liveGen;
      void loadHistory().then(() => {
        if (!loadError.value) clearLiveIf(gen);
      });
      void loadStatus();
      void loadSidebar();
      break;
    }
    case 'approval_request':
    case 'approval_resolved':
      void loadStatus();
      break;
    case 'queue_updated': {
      const items = (payload as unknown as { items?: InboxMessage[] }).items;
      if (status.value && Array.isArray(items)) {
        status.value.queued_items = items;
        status.value.queued = items.length;
      } else {
        void loadStatus();
      }
      break;
    }
    case 'ask_human':
    case 'ask_resolved':
      void loadStatus();
      void loadSidebar();
      break;
    case 'provision_card':
    case 'provision_resolved':
      void loadProvisions();
      break;
    default:
      if (ev.kind.startsWith('handoff') || ev.kind.startsWith('design')) void loadSidebar();
  }
}

function connect(): void {
  source?.close();
  source = new EventSource('/api/main/stream');
  source.onopen = () => {
    connected.value = true;
    void resync();
  };
  source.onerror = () => {
    connected.value = false;
  };
  source.onmessage = (raw: MessageEvent<string>) => {
    try {
      handleEvent(JSON.parse(raw.data) as MainEvent);
    } catch {
      // Ignore malformed frame.
    }
  };
}

function refresh(): void {
  if (source?.readyState === EventSource.CLOSED) connect();
  void resync();
}

function fail(title: string, err: unknown): void {
  toasts.pushToast(title, err instanceof Error ? err.message : title, 'error');
}

async function submitPrompt(mode: 'queue' | 'steer' = 'queue'): Promise<void> {
  const text = promptText.value.trim();
  if (!text || sending.value) return;
  sending.value = true;
  try {
    const res = await apiMainPrompt(text, mode);
    promptText.value = '';
    if (res.queued) {
      toasts.pushToast(
        mode === 'steer' ? 'Steer sent' : 'Queued',
        mode === 'steer'
          ? `Immediate steer #${res.id ?? ''} delivered to active turn`
          : `Queued at position #${res.position ?? ''}`,
        'info'
      );
    }
    void loadStatus();
  } catch (err) {
    fail('Prompt failed', err);
  } finally {
    sending.value = false;
  }
}

async function dropQueued(id: number): Promise<void> {
  try {
    await apiMainQueueDrop(id);
    void loadStatus();
  } catch (err) {
    fail('Drop failed', err);
  }
}

async function clearQueue(): Promise<void> {
  try {
    await apiMainQueueClear();
    void loadStatus();
  } catch (err) {
    fail('Clear queue failed', err);
  }
}

function handleComposerKeydown(event: KeyboardEvent): void {
  if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) {
    event.preventDefault();
    void submitPrompt(event.ctrlKey || event.metaKey ? 'steer' : 'queue');
  }
}

async function cancel(): Promise<void> {
  try {
    await apiMainCancel();
  } catch (err) {
    fail('Cancel failed', err);
  }
  void loadStatus();
}

async function approve(reqId: string, allow: boolean): Promise<void> {
  try {
    await apiMainApprove(reqId, allow);
  } catch (err) {
    fail('Approval failed', err);
  }
  void loadStatus();
}

async function answer(item: MainPendingAsk, choice?: number): Promise<void> {
  const id = item.ask.ask_id;
  // Only workflow asks take free text; `ask_human` tool asks need a choice.
  const text = item.handoff_id ? askText.value[id]?.trim() : undefined;
  if (answering.value || (choice === undefined && !text)) return;
  answering.value = id;
  try {
    await apiMainAnswerAsk(id, { choice, text: text || undefined });
    delete askText.value[id];
  } catch (err) {
    fail('Answer failed', err);
  } finally {
    answering.value = '';
    void loadStatus();
  }
}

function hold(id: string): void {
  heldProvisions.value.push(id);
}

function release(id: string): void {
  heldProvisions.value = heldProvisions.value.filter((x) => x !== id);
}

watch(
  transcript,
  async () => {
    const el = scroller.value;
    if (!el) return;
    const stick = el.scrollHeight - el.scrollTop - el.clientHeight < 80;
    await nextTick();
    if (stick) el.scrollTop = el.scrollHeight;
  },
  { deep: true }
);

onMounted(() => {
  if (!session.canOperate) return;
  void resync();
  connect();
});

onBeforeUnmount(() => {
  source?.close();
  source = null;
});
</script>

<template>
  <div v-if="!session.canOperate" class="page-container">
    <section class="card">
      <div class="empty-state">The operator role is required to view the Main Agent.</div>
    </section>
  </div>

  <div v-else class="agent-page">
    <header class="agent-toolbar">
      <div class="agent-toolbar-left">
        <h1 class="agent-title">Main Agent</h1>
        <span class="badge-subtle">
          <span class="stream-dot" :class="connected ? 'dot-live' : 'dot-off'"></span>
          {{ connected ? 'Live' : 'Offline' }}
        </span>
        <span v-if="status" class="badge-subtle mono">
          {{ status.backend }}{{ status.model ? ` · ${status.model}` : '' }}
        </span>
        <RouterLink v-if="approvalMode" to="/main/config" title="Modes &amp; Config">
          <StatusPill
            :status="approvalMode === 'auto-all' || approvalMode === 'full-auto' ? 'error' : 'ok'"
            :label="`mode: ${approvalMode}`"
          />
        </RouterLink>
        <RouterLink v-else to="/main/config" class="badge-subtle">Modes &amp; Config</RouterLink>
        <span v-if="busy" class="pulse-dot" title="Main Agent is busy"></span>
      </div>
      <div class="agent-controls">
        <button type="button" class="btn btn-secondary btn-sm" @click="refresh">Refresh</button>
        <button v-if="busy" type="button" class="btn btn-amber btn-sm" @click="cancel">Cancel</button>
      </div>
    </header>

    <div v-if="loadError" class="alert-error agent-config-alert" role="alert">{{ loadError }}</div>

    <div class="main-agent-body">
      <section class="main-agent-chat">
        <div ref="scroller" class="agent-stream">
          <div v-if="transcript.length === 0" class="text-sm text-muted">No conversation yet.</div>
          <div v-else class="chat-thread">
            <ChatMessage
              v-for="msg in transcript"
              :key="msg.uid"
              :message="msg"
              :role-label="msg.role === 'user' ? 'Operator' : 'Main Agent'"
            />
          </div>
          <div v-if="turnError" class="alert-error" role="alert">{{ turnError }}</div>
        </div>

        <div v-if="hasDecisions" class="main-decisions" aria-label="Pending decisions">
          <ApprovalCard
            v-for="a in status?.pending_approvals ?? []"
            :key="a.req_id"
            :req-id="a.req_id"
            :tool="a.tool"
            :summary="a.summary"
            :args="a.args"
            :required-level="a.required_level"
            :resolved="false"
            @decide="approve"
          />

          <div v-for="item in status?.asks ?? []" :key="item.ask.ask_id" class="decision-card">
            <div class="decision-options">
              <strong>Decision needed</strong>
              <span v-if="item.handoff_id" class="nav-badge mono">{{ item.handoff_id }}</span>
              <span class="text-xs text-muted">
                expires {{ new Date(item.ask.expires_at * 1000).toLocaleTimeString() }}
              </span>
            </div>
            <p class="text-sm">{{ item.ask.question }}</p>
            <div class="decision-options">
              <button
                v-for="(option, i) in item.ask.options"
                :key="i"
                type="button"
                class="btn btn-secondary btn-sm"
                :disabled="answering === item.ask.ask_id"
                @click="answer(item, i)"
              >
                {{ option }}
              </button>
            </div>
            <form v-if="item.handoff_id" class="decision-options" @submit.prevent="answer(item)">
              <input
                v-model="askText[item.ask.ask_id]"
                type="text"
                class="input field-grow"
                placeholder="Free-text answer"
                aria-label="Free-text answer"
              />
              <button
                type="submit"
                class="btn btn-primary btn-sm"
                :disabled="answering === item.ask.ask_id || !askText[item.ask.ask_id]?.trim()"
              >
                Send answer
              </button>
            </form>
          </div>

          <ProvisionCard
            v-for="p in pendingProvisions"
            :key="p.id"
            :request="p"
            @hold="hold"
            @release="release"
            @changed="loadProvisions"
          />
        </div>

        <footer class="agent-composer-wrap">
          <form class="agent-composer" @submit.prevent="submitPrompt">
            <textarea
              v-model="promptText"
              class="composer-textarea"
              rows="2"
              placeholder="Message the Main Agent... (Enter to send, Shift+Enter for newline)"
              aria-label="Message the Main Agent"
              :disabled="busy"
              @keydown="handleComposerKeydown"
            ></textarea>
            <div class="composer-actions">
              <button v-if="busy" type="button" class="btn btn-amber" @click="cancel">Cancel</button>
              <button v-else type="submit" class="btn btn-primary" :disabled="!promptText.trim() || sending">
                {{ sending ? 'Sending...' : 'Send' }}
              </button>
            </div>
          </form>
        </footer>
      </section>

      <aside class="main-agent-side">
        <div class="side-tabs" role="tablist">
          <button
            v-for="t in (['handoffs', 'designs', 'memory'] as const)"
            :key="t"
            type="button"
            role="tab"
            class="btn btn-xs"
            :class="tab === t ? 'btn-primary' : 'btn-ghost'"
            :aria-selected="tab === t"
            @click="tab = t"
          >
            {{ t === 'handoffs' ? 'Handoffs' : t === 'designs' ? 'Designs' : 'MEMORY.md' }}
          </button>
        </div>

        <template v-if="tab === 'handoffs'">
          <div v-if="handoffs.length === 0" class="text-xs text-muted">No handoffs.</div>
          <div v-for="h in handoffs" :key="h.id" class="decision-card">
            <strong class="text-sm">{{ h.title || h.id }}</strong>
            <div class="decision-options">
              <span class="nav-badge mono">{{ h.state }}</span>
              <span class="nav-badge badge-indigo mono">{{ h.workflow }}</span>
              <span v-if="h.project_id" class="nav-badge mono">{{ h.project_id }}</span>
            </div>
            <span class="text-xs text-muted">
              {{ h.id }} · updated {{ new Date(h.updated_at * 1000).toLocaleString() }}
            </span>
          </div>
        </template>

        <template v-else-if="tab === 'designs'">
          <div v-if="designs.length === 0" class="text-xs text-muted">No designs.</div>
          <div v-for="d in designs" :key="d.id" class="decision-card">
            <strong class="text-sm mono">{{ d.id }}</strong>
            <span v-for="f in d.files" :key="f" class="text-xs mono">{{ f }}</span>
          </div>
        </template>

        <template v-else>
          <div v-if="memory.length === 0" class="text-xs text-muted">Memory is empty.</div>
          <div v-for="m in memory" :key="m.name">
            <strong class="text-xs mono">{{ m.name }}</strong>
            <pre class="plain-pre">{{ m.body }}</pre>
          </div>
        </template>
      </aside>
    </div>
  </div>
</template>
