<script setup lang="ts">
import '@xterm/xterm/css/xterm.css';
import { FitAddon } from '@xterm/addon-fit';
import { Terminal, type IDisposable, type ITheme } from '@xterm/xterm';
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { ApiError, requestWorkerShellTicket } from '@/api/http';
import StatusPill from '@/components/StatusPill.vue';
import { installStyleNoncePatch } from '@/lib/cspNonce';
import { formatElapsedClock } from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import type { WorkerInventoryView, WorkerShellServerMessage } from '@/types/api';

const MAX_OUTGOING_BINARY_BYTES = 32 * 1024;
const RESIZE_DEBOUNCE_MS = 100;

const props = defineProps<{
  workerId: string;
  worker: WorkerInventoryView | null;
}>();

const emit = defineEmits<{
  close: [];
}>();

const session = useSessionStore();

type ConnectionState = 'connecting' | 'connected' | 'disconnected';

const connState = ref<ConnectionState>('connecting');
const sandbox = ref<string | null>(null);
const shellId = ref<string | null>(null);
const isRecording = ref(false);
const recordSession = ref(true);
const exitReason = ref<string | null>(null);
const errorMessage = ref<string | null>(null);
const connectedAtMs = ref<number | null>(null);
const nowMs = ref(Date.now());
const cols = ref(80);
const rows = ref(24);
const termContainerEl = ref<HTMLElement | null>(null);

const isConnecting = computed(() => connState.value === 'connecting');
const isConnected = computed(() => connState.value === 'connected');
const isDisconnected = computed(() => connState.value === 'disconnected');
const sandboxOff = computed(() => sandbox.value === 'off');
const workerOnline = computed(() => props.worker?.online ?? true);

const statusLabel = computed(() => {
  if (connState.value === 'connecting') return 'Connecting...';
  if (connState.value === 'connected') return 'Connected';
  return 'Disconnected';
});

const durationLabel = computed(() => {
  if (connectedAtMs.value === null) return '00:00';
  return formatElapsedClock(Math.max(0, nowMs.value - connectedAtMs.value));
});

let term: Terminal | null = null;
let fitAddon: FitAddon | null = null;
let resizeObserver: ResizeObserver | null = null;
let socket: WebSocket | null = null;
let resizeDebounceTimer: number | null = null;
let durationTimer: number | null = null;
let fitRafId: number | null = null;
let explicitExitReceived = false;
let userDisconnected = false;
let disposed = false;
let connectGeneration = 0;
let initialTicketCols = 80;
let initialTicketRows = 24;
const disposables: IDisposable[] = [];
const textEncoder = new TextEncoder();

function cssVar(styles: CSSStyleDeclaration | null, name: string, fallback: string): string {
  const value = styles?.getPropertyValue(name).trim();
  return value || fallback;
}

function buildTerminalTheme(): { theme: ITheme; fontFamily: string } {
  const styles =
    typeof window !== 'undefined' && typeof document !== 'undefined'
      ? window.getComputedStyle(document.documentElement)
      : null;

  const fontFamily = cssVar(
    styles,
    '--font-mono',
    'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace',
  );

  const theme: ITheme = {
    background: cssVar(styles, '--bg-code', '#0b1120'),
    foreground: cssVar(styles, '--text-primary', '#f1f5f9'),
    cursor: cssVar(styles, '--indigo-400', '#818cf8'),
    cursorAccent: cssVar(styles, '--bg-canvas', '#090d16'),
    selectionBackground: cssVar(styles, '--indigo-soft', 'rgba(99, 102, 241, 0.25)'),
    scrollbarSliderBackground: cssVar(styles, '--border-strong', '#334155'),
    scrollbarSliderHoverBackground: cssVar(styles, '--bg-hover', '#1e293b'),
    scrollbarSliderActiveBackground: cssVar(styles, '--text-muted', '#94a3b8'),
    black: cssVar(styles, '--bg-surface', '#111827'),
    red: cssVar(styles, '--rose-500', '#f43f5e'),
    green: cssVar(styles, '--emerald-500', '#10b981'),
    yellow: cssVar(styles, '--amber-500', '#f59e0b'),
    blue: cssVar(styles, '--indigo-500', '#6366f1'),
    magenta: '#a855f7',
    cyan: '#06b6d4',
    white: cssVar(styles, '--text-secondary', '#cbd5e1'),
    brightBlack: cssVar(styles, '--text-muted', '#94a3b8'),
    brightRed: cssVar(styles, '--rose-400', '#fb7185'),
    brightGreen: cssVar(styles, '--emerald-400', '#34d399'),
    brightYellow: cssVar(styles, '--amber-400', '#fbbf24'),
    brightBlue: cssVar(styles, '--indigo-400', '#818cf8'),
    brightMagenta: '#c084fc',
    brightCyan: '#22d3ee',
    brightWhite: cssVar(styles, '--text-primary', '#f1f5f9'),
  };

  return { theme, fontFamily };
}

function stopDurationTimer(): void {
  if (durationTimer !== null) {
    window.clearInterval(durationTimer);
    durationTimer = null;
  }
}

function startDurationTimer(): void {
  stopDurationTimer();
  const startedAt = Date.now();
  connectedAtMs.value = startedAt;
  nowMs.value = startedAt;
  durationTimer = window.setInterval(() => {
    nowMs.value = Date.now();
  }, 1000);
}

function clearResizeDebounce(): void {
  if (resizeDebounceTimer !== null) {
    window.clearTimeout(resizeDebounceTimer);
    resizeDebounceTimer = null;
  }
}

function sendResizeNow(nextCols: number, nextRows: number): void {
  if (!socket || socket.readyState !== WebSocket.OPEN) return;
  socket.send(JSON.stringify({ type: 'resize', cols: nextCols, rows: nextRows }));
}

function scheduleResizeSend(nextCols: number, nextRows: number): void {
  clearResizeDebounce();
  resizeDebounceTimer = window.setTimeout(() => {
    resizeDebounceTimer = null;
    sendResizeNow(nextCols, nextRows);
  }, RESIZE_DEBOUNCE_MS);
}

function sendBinary(bytes: Uint8Array): void {
  if (!socket || socket.readyState !== WebSocket.OPEN || bytes.length === 0) return;
  for (let offset = 0; offset < bytes.length; offset += MAX_OUTGOING_BINARY_BYTES) {
    socket.send(bytes.subarray(offset, offset + MAX_OUTGOING_BINARY_BYTES));
  }
}

function fitTerminal(): void {
  if (!term || !fitAddon || !termContainerEl.value) return;
  const rect = termContainerEl.value.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return;
  fitAddon.fit();
  cols.value = term.cols;
  rows.value = term.rows;
}

function scheduleFit(): void {
  if (fitRafId !== null) return;
  fitRafId = window.requestAnimationFrame(() => {
    fitRafId = null;
    fitTerminal();
  });
}

function closeSocket(sendCloseFrame: boolean): void {
  clearResizeDebounce();
  stopDurationTimer();
  if (connectedAtMs.value !== null) {
    nowMs.value = Date.now();
  }
  const active = socket;
  socket = null;
  if (!active) return;

  active.onopen = null;
  active.onmessage = null;
  active.onerror = null;
  active.onclose = null;

  if (sendCloseFrame && active.readyState === WebSocket.OPEN) {
    try {
      active.send(JSON.stringify({ type: 'close' }));
    } catch {
      // Ignore send errors while closing.
    }
  }
  if (active.readyState === WebSocket.CONNECTING || active.readyState === WebSocket.OPEN) {
    try {
      active.close();
    } catch {
      // Ignore close errors.
    }
  }
}

function handleServerTextMessage(raw: string): void {
  let msg: WorkerShellServerMessage;
  try {
    msg = JSON.parse(raw) as WorkerShellServerMessage;
  } catch {
    return;
  }
  if (!msg || typeof msg !== 'object') return;

  if (msg.type === 'hello') {
    shellId.value = msg.shell_id;
    sandbox.value = msg.sandbox;
    isRecording.value = Boolean(msg.recording);
    connState.value = 'connected';
    startDurationTimer();
    fitTerminal();
    if (term && (term.cols !== initialTicketCols || term.rows !== initialTicketRows)) {
      sendResizeNow(term.cols, term.rows);
    }
    term?.focus();
    return;
  }

  if (msg.type === 'exit') {
    explicitExitReceived = true;
    const reason = typeof msg.reason === 'string' ? msg.reason.trim() : '';
    if (typeof msg.code === 'number') {
      exitReason.value = reason
        ? `Process exited with code ${msg.code}: ${reason}`
        : `Process exited with code ${msg.code}`;
    } else {
      exitReason.value = reason || 'Shell session exited';
    }
    return;
  }

  if (msg.type === 'error') {
    const errText = typeof msg.error === 'string' && msg.error.trim() ? msg.error.trim() : 'Shell error';
    errorMessage.value = errText;
    if (!exitReason.value) {
      exitReason.value = errText;
    }
  }
}

async function connect(): Promise<void> {
  closeSocket(false);
  const gen = ++connectGeneration;

  connState.value = 'connecting';
  sandbox.value = null;
  shellId.value = null;
  isRecording.value = false;
  exitReason.value = null;
  errorMessage.value = null;
  connectedAtMs.value = null;
  explicitExitReceived = false;
  userDisconnected = false;

  fitTerminal();
  initialTicketCols = term?.cols ?? 80;
  initialTicketRows = term?.rows ?? 24;

  let wsPath = '';
  try {
    const ticket = await requestWorkerShellTicket(props.workerId, {
      cols: initialTicketCols,
      rows: initialTicketRows,
      record: session.shellRecording === 'optional' ? recordSession.value : undefined,
    });
    wsPath = ticket.ws_path;
  } catch (err) {
    if (disposed || gen !== connectGeneration) return;
    connState.value = 'disconnected';
    const message =
      err instanceof ApiError
        ? err.message
        : err instanceof Error
          ? err.message
          : 'Failed to request shell ticket';
    errorMessage.value = message;
    exitReason.value = message;
    return;
  }

  if (disposed || gen !== connectGeneration) return;

  const wsUrl = `${location.protocol === 'https:' ? 'wss://' : 'ws://'}${location.host}${wsPath}`;
  const ws = new WebSocket(wsUrl);
  ws.binaryType = 'arraybuffer';
  socket = ws;

  ws.onmessage = (event: MessageEvent) => {
    if (disposed || gen !== connectGeneration) return;
    if (event.data instanceof ArrayBuffer) {
      term?.write(new Uint8Array(event.data));
      return;
    }
    if (event.data instanceof Blob) {
      void event.data.arrayBuffer().then((buf) => {
        if (!disposed && gen === connectGeneration) {
          term?.write(new Uint8Array(buf));
        }
      });
      return;
    }
    if (typeof event.data === 'string') {
      handleServerTextMessage(event.data);
    }
  };

  ws.onerror = () => {
    if (disposed || gen !== connectGeneration) return;
    if (!errorMessage.value && !userDisconnected) {
      errorMessage.value = 'WebSocket connection error';
    }
  };

  ws.onclose = (ev: CloseEvent) => {
    if (disposed || gen !== connectGeneration) return;
    if (socket === ws) {
      socket = null;
    }
    clearResizeDebounce();
    stopDurationTimer();
    if (connectedAtMs.value !== null) {
      nowMs.value = Date.now();
    }
    isRecording.value = false;
    connState.value = 'disconnected';

    if (!explicitExitReceived && !userDisconnected) {
      if (errorMessage.value) {
        exitReason.value = errorMessage.value;
      } else if (ev.reason) {
        exitReason.value = `Connection closed (${ev.code}): ${ev.reason}`;
      } else {
        exitReason.value = ev.wasClean ? 'Connection closed' : `Connection lost (code ${ev.code})`;
      }
    }
  };
}

function disconnect(): void {
  if (isDisconnected.value) return;
  userDisconnected = true;
  connectGeneration += 1;
  closeSocket(true);
  isRecording.value = false;
  connState.value = 'disconnected';
  exitReason.value = 'Disconnected by user';
}

function reconnect(): void {
  if (!workerOnline.value || isConnecting.value) return;
  term?.focus();
  void connect();
}

function closeDrawer(): void {
  userDisconnected = true;
  connectGeneration += 1;
  closeSocket(true);
  emit('close');
}

function initTerminal(): void {
  const container = termContainerEl.value;
  if (!container) return;

  installStyleNoncePatch();
  const { theme, fontFamily } = buildTerminalTheme();

  term = new Terminal({
    cursorBlink: true,
    fontSize: 13,
    lineHeight: 1.35,
    fontFamily,
    scrollback: 5000,
    theme,
  });

  fitAddon = new FitAddon();
  term.loadAddon(fitAddon);
  term.open(container);
  fitTerminal();
  term.focus();

  disposables.push(
    term.onData((data) => {
      sendBinary(textEncoder.encode(data));
    }),
    term.onBinary((data) => {
      const bytes = new Uint8Array(data.length);
      for (let i = 0; i < data.length; i += 1) {
        bytes[i] = data.charCodeAt(i) & 0xff;
      }
      sendBinary(bytes);
    }),
    term.onResize(({ cols: nextCols, rows: nextRows }) => {
      cols.value = nextCols;
      rows.value = nextRows;
      scheduleResizeSend(nextCols, nextRows);
    }),
  );

  if (typeof ResizeObserver !== 'undefined') {
    resizeObserver = new ResizeObserver(() => {
      scheduleFit();
    });
    resizeObserver.observe(container);
  }
}

onMounted(() => {
  initTerminal();
  void connect();
});

watch(
  () => props.workerId,
  () => {
    term?.reset();
    void connect();
  },
);

onBeforeUnmount(() => {
  disposed = true;
  connectGeneration += 1;
  if (fitRafId !== null) {
    window.cancelAnimationFrame(fitRafId);
    fitRafId = null;
  }
  closeSocket(true);
  resizeObserver?.disconnect();
  resizeObserver = null;
  for (const d of disposables) {
    d.dispose();
  }
  disposables.length = 0;
  term?.dispose();
  term = null;
  fitAddon = null;
});
</script>

<template>
  <div class="console-backdrop" @click="closeDrawer"></div>
  <aside
    class="console-drawer shell-drawer"
    role="dialog"
    aria-modal="true"
    :aria-label="`Remote shell for ${workerId}`"
    data-testid="worker-shell-drawer"
  >
    <header class="console-header">
      <div class="console-title-row">
        <div class="console-title-group">
          <h2 class="console-title mono">{{ workerId }}</h2>
          <StatusPill v-if="worker" :status="worker.status" />
          <span
            class="badge-subtle"
            data-testid="shell-connection-status"
          >
            <span
              class="stream-dot"
              :class="isConnected ? 'dot-live' : isConnecting ? 'dot-connecting' : 'dot-off'"
            ></span>
            {{ statusLabel }}
          </span>
          <span
            v-if="sandbox !== null"
            :class="sandboxOff ? 'badge-amber' : 'badge-subtle mono'"
            :title="
              sandboxOff
                ? 'Worker shell sandbox is off — commands run without bwrap isolation'
                : `Shell sandbox: ${sandbox}`
            "
            data-testid="shell-sandbox-badge"
          >
            sandbox: {{ sandbox }}
          </span>
          <span
            v-if="isRecording"
            class="badge-rose rec-badge"
            title="This session is being recorded on the server"
            data-testid="shell-rec-badge"
          >
            <span class="rec-dot"></span>
            REC
          </span>
          <span
            class="badge-subtle mono"
            title="Session duration"
            data-testid="shell-duration"
          >
            {{ durationLabel }}
          </span>
          <span
            class="text-xs text-muted mono"
            :title="shellId ? `Shell ID: ${shellId}` : 'Terminal size'"
          >
            {{ cols }}&times;{{ rows }}
          </span>
        </div>

        <div class="console-header-actions">
          <label
            v-if="session.shellRecording === 'optional'"
            class="shell-record-toggle"
            :title="
              isConnected
                ? 'Applies on next connection / reconnect'
                : 'Record this shell session on the server'
            "
            data-testid="shell-record-toggle"
          >
            <input v-model="recordSession" type="checkbox" :disabled="isConnecting" />
            <span>Record this session</span>
          </label>
          <button
            v-if="isConnected || isConnecting"
            type="button"
            class="btn btn-amber btn-xs"
            data-testid="shell-disconnect-btn"
            @click="disconnect"
          >
            Disconnect
          </button>
          <button
            v-else
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="!workerOnline"
            data-testid="shell-reconnect-btn"
            @click="reconnect"
          >
            Reconnect
          </button>
          <button
            type="button"
            class="btn btn-secondary btn-xs"
            data-testid="shell-close-btn"
            @click="closeDrawer"
          >
            Close
          </button>
        </div>
      </div>

      <div
        v-if="!workerOnline"
        class="alert-error console-offline-alert"
        role="alert"
      >
        Worker is currently offline. Reconnect will be available once it comes back online.
      </div>
      <div
        v-else-if="isDisconnected && exitReason"
        class="shell-exit-banner"
        role="status"
        data-testid="shell-exit-banner"
      >
        <span class="shell-exit-text">{{ exitReason }}</span>
        <button
          type="button"
          class="btn btn-primary btn-xs"
          :disabled="!workerOnline"
          @click="reconnect"
        >
          Reconnect
        </button>
      </div>
    </header>

    <div class="shell-terminal-body" @click="term?.focus()">
      <div ref="termContainerEl" class="shell-terminal-host"></div>
    </div>
  </aside>
</template>

<style scoped>
.shell-drawer {
  width: min(1040px, 100vw);
}

.dot-connecting {
  background: var(--amber-400);
  box-shadow: 0 0 0 2px var(--amber-soft);
}

.shell-exit-banner {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 7px 11px;
  border-radius: 8px;
  background: var(--bg-elevated);
  border: 1px solid var(--border-strong);
  font-size: 0.8rem;
  color: var(--text-secondary);
}

.shell-exit-text {
  min-width: 0;
  overflow-wrap: anywhere;
}

.shell-terminal-body {
  flex: 1;
  min-height: 0;
  padding: 10px 12px;
  background: var(--bg-code);
  display: flex;
  overflow: hidden;
}

.shell-terminal-host {
  flex: 1;
  width: 100%;
  height: 100%;
  min-width: 0;
  min-height: 0;
}

.shell-terminal-host :deep(.xterm) {
  height: 100%;
}

.rec-badge {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-weight: 700;
  letter-spacing: 0.05em;
}

.rec-dot {
  width: 7px;
  height: 7px;
  border-radius: 999px;
  background: var(--rose-500, #f43f5e);
  box-shadow: 0 0 0 2px rgba(244, 63, 94, 0.25);
}

.shell-record-toggle {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 0.78rem;
  color: var(--text-secondary);
  cursor: pointer;
  user-select: none;
  margin-right: 4px;
}

.shell-record-toggle input {
  accent-color: var(--rose-500, #f43f5e);
  cursor: pointer;
}

@media (max-width: 780px) {
  .shell-drawer {
    width: 100vw;
  }
  .shell-terminal-body {
    padding: 6px 8px;
  }
}
</style>
