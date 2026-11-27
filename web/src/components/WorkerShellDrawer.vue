<script setup lang="ts">
import '@xterm/xterm/css/xterm.css';
import { FitAddon } from '@xterm/addon-fit';
import { Terminal, type IDisposable, type ITheme } from '@xterm/xterm';
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { ApiError, fetchWorkerShells, requestWorkerShellTicket } from '@/api/http';
import StatusPill from '@/components/StatusPill.vue';
import { installStyleNoncePatch } from '@/lib/cspNonce';
import { formatElapsedClock, formatRelativeTime } from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import type {
  WorkerInventoryView,
  WorkerShellMode,
  WorkerShellServerMessage,
  WorkerShellTicketRequest,
  WorkerShellView,
} from '@/types/api';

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
type DisconnectKind = 'none' | 'detached' | 'lost' | 'exited' | 'closed' | 'error';

const connState = ref<ConnectionState>('connecting');
const disconnectKind = ref<DisconnectKind>('none');
const sessionMode = ref<WorkerShellMode>('open');
const isReadOnly = ref(false);
const sandbox = ref<string | null>(null);
const shellId = ref<string | null>(null);
const reattachableShellId = ref<string | null>(null);
const isRecording = ref(false);
const recordSession = ref(true);
const exitReason = ref<string | null>(null);
const errorMessage = ref<string | null>(null);
const connectedAtMs = ref<number | null>(null);
const nowMs = ref(Date.now());
const cols = ref(80);
const rows = ref(24);
const termContainerEl = ref<HTMLElement | null>(null);

const shells = ref<WorkerShellView[]>([]);
const shellsLoading = ref(false);
const shellsError = ref<string | null>(null);

const isConnecting = computed(() => connState.value === 'connecting');
const isConnected = computed(() => connState.value === 'connected');
const isDisconnected = computed(() => connState.value === 'disconnected');
const sandboxOff = computed(() => sandbox.value === 'off');
const workerOnline = computed(() => props.worker?.online ?? true);
const supportsReattach = computed(() => props.worker?.shell_reattach !== false);

const statusLabel = computed(() => {
  if (connState.value === 'connecting') return 'Connecting...';
  if (connState.value === 'connected') return isReadOnly.value ? 'Watching' : 'Connected';
  if (disconnectKind.value === 'detached') return 'Detached';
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
let shellsRefreshTimer: number | null = null;
let fitRafId: number | null = null;
let explicitExitReceived = false;
let userDisconnected = false;
let userDetached = false;
let disposed = false;
let connectGeneration = 0;
let refreshGeneration = 0;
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
  if (isReadOnly.value || !socket || socket.readyState !== WebSocket.OPEN) return;
  socket.send(JSON.stringify({ type: 'resize', cols: nextCols, rows: nextRows }));
}

function scheduleResizeSend(nextCols: number, nextRows: number): void {
  if (isReadOnly.value) return;
  clearResizeDebounce();
  resizeDebounceTimer = window.setTimeout(() => {
    resizeDebounceTimer = null;
    sendResizeNow(nextCols, nextRows);
  }, RESIZE_DEBOUNCE_MS);
}

function sendBinary(bytes: Uint8Array): void {
  if (isReadOnly.value || !socket || socket.readyState !== WebSocket.OPEN || bytes.length === 0) {
    return;
  }
  for (let offset = 0; offset < bytes.length; offset += MAX_OUTGOING_BINARY_BYTES) {
    socket.send(bytes.subarray(offset, offset + MAX_OUTGOING_BINARY_BYTES));
  }
}

function applyTerminalReadOnly(readOnly: boolean): void {
  if (!term) return;
  term.options.disableStdin = readOnly;
  term.options.cursorBlink = !readOnly;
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

function clearShellsRefreshTimer(): void {
  if (shellsRefreshTimer !== null) {
    window.clearTimeout(shellsRefreshTimer);
    shellsRefreshTimer = null;
  }
}

function scheduleShellsRefresh(delayMs = 250): void {
  clearShellsRefreshTimer();
  shellsRefreshTimer = window.setTimeout(() => {
    shellsRefreshTimer = null;
    if (!disposed) {
      void refreshShells();
    }
  }, delayMs);
}

async function refreshShells(): Promise<void> {
  const targetWorkerId = props.workerId;
  const gen = ++refreshGeneration;
  shellsLoading.value = true;
  shellsError.value = null;
  try {
    const resp = await fetchWorkerShells(targetWorkerId);
    if (disposed || gen !== refreshGeneration || props.workerId !== targetWorkerId) return;
    shells.value = resp.shells;
  } catch (err) {
    if (disposed || gen !== refreshGeneration || props.workerId !== targetWorkerId) return;
    shellsError.value =
      err instanceof ApiError
        ? err.message
        : err instanceof Error
          ? err.message
          : 'Failed to load shells';
  } finally {
    if (!disposed && gen === refreshGeneration) {
      shellsLoading.value = false;
    }
  }
}

function closeActiveForSwitch(): void {
  if (!socket) {
    closeSocket(false);
    return;
  }
  if (!isReadOnly.value && supportsReattach.value && socket.readyState === WebSocket.OPEN) {
    try {
      socket.send(JSON.stringify({ type: 'detach' }));
    } catch {
      // Ignore send errors while switching sessions.
    }
    closeSocket(false);
    return;
  }
  closeSocket(true);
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
    sandbox.value = msg.sandbox ?? null;
    isRecording.value = Boolean(msg.recording);
    if (msg.shadow || msg.read_only) {
      isReadOnly.value = true;
      sessionMode.value = 'shadow';
    }
    applyTerminalReadOnly(isReadOnly.value);
    connState.value = 'connected';
    disconnectKind.value = 'none';
    reattachableShellId.value = null;
    startDurationTimer();
    fitTerminal();
    if (
      !isReadOnly.value &&
      term &&
      (term.cols !== initialTicketCols || term.rows !== initialTicketRows)
    ) {
      sendResizeNow(term.cols, term.rows);
    }
    term?.focus();
    void refreshShells();
    return;
  }

  if (msg.type === 'exit') {
    explicitExitReceived = true;
    disconnectKind.value = 'exited';
    reattachableShellId.value = null;
    const reason = typeof msg.reason === 'string' ? msg.reason.trim() : '';
    if (typeof msg.code === 'number') {
      exitReason.value = reason
        ? `Process exited with code ${msg.code}: ${reason}`
        : `Process exited with code ${msg.code}`;
    } else {
      exitReason.value = reason || 'Shell session exited';
    }
    scheduleShellsRefresh(200);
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

interface ConnectOptions {
  mode?: WorkerShellMode;
  targetShellId?: string;
  clearTerminal?: boolean;
}

async function connect(opts: ConnectOptions = {}): Promise<void> {
  const mode: WorkerShellMode = opts.mode ?? 'open';
  const targetShellId = opts.targetShellId;

  closeActiveForSwitch();
  const gen = ++connectGeneration;

  sessionMode.value = mode;
  isReadOnly.value = mode === 'shadow';
  applyTerminalReadOnly(isReadOnly.value);

  connState.value = 'connecting';
  disconnectKind.value = 'none';
  sandbox.value = null;
  shellId.value = null;
  if (mode !== 'reattach') {
    reattachableShellId.value = null;
  }
  isRecording.value = false;
  exitReason.value = null;
  errorMessage.value = null;
  connectedAtMs.value = null;
  explicitExitReceived = false;
  userDisconnected = false;
  userDetached = false;

  fitTerminal();
  initialTicketCols = term?.cols ?? 80;
  initialTicketRows = term?.rows ?? 24;

  const payload: WorkerShellTicketRequest = {
    cols: initialTicketCols,
    rows: initialTicketRows,
  };
  if (mode === 'reattach' && targetShellId) {
    payload.reattach = targetShellId;
  } else if (mode === 'shadow' && targetShellId) {
    payload.shadow = targetShellId;
  } else if (session.shellRecording === 'optional') {
    payload.record = recordSession.value;
  }

  let wsPath = '';
  try {
    const ticket = await requestWorkerShellTicket(props.workerId, payload);
    if (disposed || gen !== connectGeneration) return;
    if (ticket.mode === 'shadow') {
      sessionMode.value = 'shadow';
      isReadOnly.value = true;
      applyTerminalReadOnly(true);
    }
    wsPath = ticket.ws_path;
  } catch (err) {
    if (disposed || gen !== connectGeneration) return;
    connState.value = 'disconnected';
    disconnectKind.value = 'error';
    let message =
      err instanceof ApiError
        ? err.message
        : err instanceof Error
          ? err.message
          : 'Failed to request shell ticket';
    if (err instanceof ApiError && err.status === 404 && mode !== 'open') {
      message =
        mode === 'reattach'
          ? 'This shell is gone (already exited or expired on the worker).'
          : 'This shell is gone or no longer available to watch.';
      if (reattachableShellId.value === targetShellId) {
        reattachableShellId.value = null;
      }
      void refreshShells();
    } else if (err instanceof ApiError && err.status === 409 && mode === 'reattach') {
      message = err.message || 'Worker does not support shell reattach.';
      if (reattachableShellId.value === targetShellId) {
        reattachableShellId.value = null;
      }
    } else if (err instanceof ApiError && err.status === 403 && mode !== 'open') {
      if (reattachableShellId.value === targetShellId) {
        reattachableShellId.value = null;
      }
    }
    errorMessage.value = message;
    exitReason.value = message;
    return;
  }

  if (disposed || gen !== connectGeneration) return;

  if (opts.clearTerminal || mode === 'reattach' || mode === 'shadow') {
    term?.reset();
  }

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
    if (!errorMessage.value && !userDisconnected && !userDetached) {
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

    if (!explicitExitReceived && !userDisconnected && !userDetached) {
      disconnectKind.value = 'lost';
      if (!isReadOnly.value && shellId.value && supportsReattach.value) {
        reattachableShellId.value = shellId.value;
        exitReason.value = 'Connection lost — the shell may still be running (detached)';
      } else if (errorMessage.value) {
        exitReason.value = errorMessage.value;
      } else if (ev.reason) {
        exitReason.value = `Connection closed (${ev.code}): ${ev.reason}`;
      } else {
        exitReason.value = ev.wasClean ? 'Connection closed' : `Connection lost (code ${ev.code})`;
      }
    }
    scheduleShellsRefresh(200);
  };
}

function detach(): void {
  if (!isConnected.value || isReadOnly.value || !supportsReattach.value) return;
  userDetached = true;
  connectGeneration += 1;
  const activeShellId = shellId.value;
  const active = socket;
  if (active && active.readyState === WebSocket.OPEN) {
    try {
      active.send(JSON.stringify({ type: 'detach' }));
    } catch {
      // Ignore send errors while detaching.
    }
  }
  closeSocket(false);
  isRecording.value = false;
  connState.value = 'disconnected';
  disconnectKind.value = 'detached';
  reattachableShellId.value = activeShellId;
  exitReason.value = 'Detached — shell keeps running on the worker';
  scheduleShellsRefresh(250);
}

function disconnect(): void {
  if (isDisconnected.value) return;
  const wasReadOnly = isReadOnly.value;
  userDisconnected = true;
  connectGeneration += 1;
  closeSocket(true);
  isRecording.value = false;
  connState.value = 'disconnected';
  disconnectKind.value = 'closed';
  reattachableShellId.value = null;
  exitReason.value = wasReadOnly ? 'Stopped watching' : 'Disconnected by user';
  scheduleShellsRefresh(250);
}

function openNewShell(): void {
  if (!workerOnline.value) return;
  term?.focus();
  void connect({ mode: 'open', clearTerminal: true });
}

function reattachShell(targetId: string): void {
  if (!workerOnline.value || !targetId) return;
  term?.focus();
  void connect({ mode: 'reattach', targetShellId: targetId, clearTerminal: true });
}

function watchShell(targetId: string): void {
  if (!workerOnline.value || !targetId) return;
  void connect({ mode: 'shadow', targetShellId: targetId, clearTerminal: true });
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
      if (isReadOnly.value) return;
      sendBinary(textEncoder.encode(data));
    }),
    term.onBinary((data) => {
      if (isReadOnly.value) return;
      const bytes = new Uint8Array(data.length);
      for (let i = 0; i < data.length; i += 1) {
        bytes[i] = data.charCodeAt(i) & 0xff;
      }
      sendBinary(bytes);
    }),
    term.onResize(({ cols: nextCols, rows: nextRows }) => {
      cols.value = nextCols;
      rows.value = nextRows;
      if (!isReadOnly.value) {
        scheduleResizeSend(nextCols, nextRows);
      }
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
  void refreshShells();
  void connect({ mode: 'open' });
});

watch(
  () => props.workerId,
  () => {
    term?.reset();
    shells.value = [];
    void refreshShells();
    void connect({ mode: 'open' });
  },
);

onBeforeUnmount(() => {
  disposed = true;
  connectGeneration += 1;
  refreshGeneration += 1;
  clearShellsRefreshTimer();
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
              :class="
                isConnected
                  ? 'dot-live'
                  : isConnecting
                    ? 'dot-connecting'
                    : disconnectKind === 'detached'
                      ? 'dot-detached'
                      : 'dot-off'
              "
            ></span>
            {{ statusLabel }}
          </span>
          <span
            v-if="isReadOnly"
            class="badge-amber"
            title="Read-only shadow viewer — input and resize are disabled"
            data-testid="shell-readonly-badge"
          >
            READ-ONLY
          </span>
          <span
            v-if="shellId"
            class="badge-subtle mono"
            :title="`Active shell ID: ${shellId}`"
            data-testid="shell-active-id"
          >
            {{ shellId }}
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
                ? 'Applies on next new shell'
                : 'Record this shell session on the server'
            "
            data-testid="shell-record-toggle"
          >
            <input v-model="recordSession" type="checkbox" :disabled="isConnecting" />
            <span>Record this session</span>
          </label>
          <template v-if="isConnected || isConnecting">
            <button
              v-if="isConnected && !isReadOnly && supportsReattach"
              type="button"
              class="btn btn-secondary btn-xs"
              title="Detach from shell (keeps PTY running on the worker)"
              data-testid="shell-detach-btn"
              @click="detach"
            >
              Detach
            </button>
            <button
              type="button"
              class="btn btn-amber btn-xs"
              :title="isReadOnly ? 'Stop watching' : 'Close and kill this shell session'"
              data-testid="shell-disconnect-btn"
              @click="disconnect"
            >
              {{ isReadOnly ? 'Stop watching' : 'Disconnect' }}
            </button>
          </template>
          <template v-else>
            <button
              v-if="reattachableShellId && (disconnectKind === 'detached' || disconnectKind === 'lost')"
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="!workerOnline"
              data-testid="shell-reattach-btn"
              @click="reattachShell(reattachableShellId)"
            >
              Reattach
            </button>
            <button
              type="button"
              :class="
                reattachableShellId && (disconnectKind === 'detached' || disconnectKind === 'lost')
                  ? 'btn btn-secondary btn-xs'
                  : 'btn btn-primary btn-xs'
              "
              :disabled="!workerOnline"
              data-testid="shell-reconnect-btn"
              @click="openNewShell"
            >
              {{
                disconnectKind === 'detached' || disconnectKind === 'lost' ? 'New shell' : 'Reconnect'
              }}
            </button>
          </template>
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

      <section class="shell-sessions-bar" data-testid="shell-sessions-panel">
        <div class="shell-sessions-head">
          <span class="shell-sessions-title">
            Shells on worker ({{ shells.length }})
          </span>
          <span v-if="shellsError" class="shell-sessions-error">{{ shellsError }}</span>
          <div class="shell-sessions-head-actions">
            <button
              v-if="isReadOnly"
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="!workerOnline"
              data-testid="shell-new-btn"
              @click="openNewShell"
            >
              New shell
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="shellsLoading"
              data-testid="shell-refresh-btn"
              @click="refreshShells"
            >
              {{ shellsLoading ? 'Refreshing...' : 'Refresh' }}
            </button>
          </div>
        </div>
        <div v-if="shells.length > 0" class="shell-sessions-list">
          <div
            v-for="item in shells"
            :key="item.shell_id"
            class="shell-session-row"
            data-testid="shell-list-item"
          >
            <div class="shell-session-meta">
              <span class="mono shell-session-id" :title="item.shell_id">{{ item.shell_id }}</span>
              <span class="shell-session-owner">{{ item.owner_name }}</span>
              <span
                v-if="item.attached"
                class="badge-subtle badge-emerald"
              >
                attached
              </span>
              <span
                v-else
                class="badge-amber"
              >
                {{
                  item.detached_since_ms
                    ? `detached ${formatRelativeTime(item.detached_since_ms)}`
                    : 'detached'
                }}
              </span>
              <span class="text-xs text-muted">
                {{ item.viewers }} {{ item.viewers === 1 ? 'viewer' : 'viewers' }}
              </span>
              <span
                v-if="item.shell_id === shellId && isConnected"
                class="badge-subtle badge-indigo"
              >
                {{ isReadOnly ? 'watching' : 'current' }}
              </span>
            </div>
            <div class="shell-session-actions">
              <button
                v-if="!item.attached"
                type="button"
                class="btn btn-primary btn-xs"
                :disabled="!workerOnline"
                data-testid="shell-item-reattach-btn"
                @click="reattachShell(item.shell_id)"
              >
                Reattach
              </button>
              <button
                type="button"
                class="btn btn-secondary btn-xs"
                :disabled="!workerOnline || (item.shell_id === shellId && isConnected)"
                data-testid="shell-item-watch-btn"
                @click="watchShell(item.shell_id)"
              >
                Watch (read-only)
              </button>
            </div>
          </div>
        </div>
      </section>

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
        <div class="shell-exit-actions">
          <button
            v-if="reattachableShellId && (disconnectKind === 'detached' || disconnectKind === 'lost')"
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="!workerOnline"
            data-testid="shell-banner-reattach-btn"
            @click="reattachShell(reattachableShellId)"
          >
            Reattach
          </button>
          <button
            type="button"
            :class="
              reattachableShellId && (disconnectKind === 'detached' || disconnectKind === 'lost')
                ? 'btn btn-secondary btn-xs'
                : 'btn btn-primary btn-xs'
            "
            :disabled="!workerOnline"
            @click="openNewShell"
          >
            {{
              disconnectKind === 'detached' || disconnectKind === 'lost' ? 'New shell' : 'Reconnect'
            }}
          </button>
        </div>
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

.dot-detached {
  background: var(--amber-400);
}

.shell-sessions-bar {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 6px 10px;
  border-radius: 8px;
  background: var(--bg-elevated);
  border: 1px solid var(--border-subtle);
}

.shell-sessions-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  flex-wrap: wrap;
}

.shell-sessions-title {
  font-size: 0.76rem;
  font-weight: 600;
  color: var(--text-secondary);
}

.shell-sessions-error {
  font-size: 0.75rem;
  color: var(--rose-400);
}

.shell-sessions-head-actions {
  display: flex;
  align-items: center;
  gap: 6px;
  margin-left: auto;
}

.shell-sessions-list {
  display: flex;
  flex-direction: column;
  gap: 5px;
  max-height: 132px;
  overflow-y: auto;
}

.shell-session-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 4px 8px;
  border-radius: 6px;
  background: var(--bg-surface);
  border: 1px solid var(--border-subtle);
  flex-wrap: wrap;
}

.shell-session-meta {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
  flex-wrap: wrap;
}

.shell-session-id {
  font-size: 0.76rem;
  color: var(--text-primary);
}

.shell-session-owner {
  font-size: 0.76rem;
  color: var(--text-secondary);
}

.shell-session-actions {
  display: flex;
  align-items: center;
  gap: 6px;
  margin-left: auto;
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

.shell-exit-actions {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-shrink: 0;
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
