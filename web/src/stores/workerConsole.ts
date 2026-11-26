import { defineStore } from 'pinia';
import { computed, ref } from 'vue';
import { apiPost } from '@/api/http';
import { applyMessagePartEvent } from '@/lib/messageParts';
import type {
  ConsoleEntry,
  ConsoleExecEntry,
  ConsolePromptEntry,
  WorkerCancelRequest,
  WorkerCancelResponse,
  WorkerExecRequest,
  WorkerExecResponse,
  WorkerExecStreamKind,
  WorkerPromptRequest,
  WorkerPromptResponse,
  WorkerStreamEnvelope,
} from '@/types/api';
import { useToastsStore } from './toasts';

const MAX_EXEC_BYTES = 1024 * 1024; // 1 MiB per exec entry
const MAX_CONSOLE_ENTRIES = 200;

const utf8Encoder = new TextEncoder();
let entrySeq = 0;

function utf8ByteLength(text: string): number {
  return utf8Encoder.encode(text).length;
}

export const useWorkerConsoleStore = defineStore('workerConsole', () => {
  const workerId = ref<string | null>(null);
  const sseConnected = ref(false);
  const entries = ref<ConsoleEntry[]>([]);
  const submittingExec = ref(false);
  const submittingPrompt = ref(false);
  const cancelling = ref(false);
  const revision = ref(0);

  let eventSource: EventSource | null = null;
  let lastEpoch: number | null = null;
  let lastSeq = -1;
  const decoders = new Map<string, TextDecoder>();

  const execEntries = computed(() =>
    entries.value.filter((e) => e.kind === 'exec' || e.kind === 'gap')
  );

  const promptEntries = computed(() =>
    entries.value.filter((e) => e.kind === 'prompt' || e.kind === 'gap')
  );

  const activeExec = computed<ConsoleExecEntry | null>(() => {
    for (let i = entries.value.length - 1; i >= 0; i -= 1) {
      const e = entries.value[i];
      if (e && e.kind === 'exec' && e.running) return e;
    }
    return null;
  });

  const activeTask = computed<ConsolePromptEntry | null>(() => {
    for (let i = entries.value.length - 1; i >= 0; i -= 1) {
      const e = entries.value[i];
      if (e && e.kind === 'prompt' && e.running) return e;
    }
    return null;
  });

  function clearConsoleState(): void {
    entries.value = [];
    decoders.clear();
    lastSeq = -1;
    revision.value += 1;
  }

  function pushEntry(entry: ConsoleEntry): void {
    entries.value.push(entry);
    if (entries.value.length > MAX_CONSOLE_ENTRIES) {
      const removed = entries.value.splice(0, entries.value.length - MAX_CONSOLE_ENTRIES);
      for (const item of removed) {
        if (item.kind === 'exec') {
          decoders.delete(`${item.execId}:stdout`);
          decoders.delete(`${item.execId}:stderr`);
        }
      }
    }
  }

  function findExec(execId: string): ConsoleExecEntry | undefined {
    for (let i = entries.value.length - 1; i >= 0; i -= 1) {
      const item = entries.value[i];
      if (item && item.kind === 'exec' && item.execId === execId) {
        return item;
      }
    }
    return undefined;
  }

  function ensureExec(execId: string, tsMs: number): ConsoleExecEntry {
    const existing = findExec(execId);
    if (existing) return existing;
    const created: ConsoleExecEntry = {
      kind: 'exec',
      uid: `exec-${++entrySeq}`,
      execId,
      command: `(exec ${execId})`,
      cwd: null,
      actor: '',
      tsMs,
      status: 'running',
      running: true,
      exitCode: null,
      durationMs: null,
      droppedBytes: 0,
      streamed: true,
      error: null,
      segments: [],
      retainedBytes: 0,
      truncated: false,
    };
    pushEntry(created);
    return created;
  }

  function findPrompt(taskId: string): ConsolePromptEntry | undefined {
    for (let i = entries.value.length - 1; i >= 0; i -= 1) {
      const item = entries.value[i];
      if (item && item.kind === 'prompt' && item.taskId === taskId) {
        return item;
      }
    }
    return undefined;
  }

  function ensurePrompt(taskId: string, tsMs: number): ConsolePromptEntry {
    const existing = findPrompt(taskId);
    if (existing) return existing;
    const uid = `prompt-${++entrySeq}`;
    const created: ConsolePromptEntry = {
      kind: 'prompt',
      uid,
      taskId,
      promptText: '',
      actor: '',
      backend: null,
      model: null,
      reasoning: null,
      tsMs,
      running: true,
      stopReason: null,
      error: null,
      durationMs: null,
      droppedEvents: 0,
      userMessage: {
        uid: `${uid}-user`,
        role: 'user',
        turn: 0,
        tsMs,
        open: false,
        parts: [],
      },
      assistantMessage: {
        uid: `${uid}-assistant`,
        role: 'assistant',
        turn: 0,
        tsMs,
        open: true,
        parts: [],
      },
    };
    pushEntry(created);
    return created;
  }

  function appendExecSegment(
    entry: ConsoleExecEntry,
    stream: WorkerExecStreamKind | 'gap',
    text: string,
    byteCount?: number
  ): void {
    if (!text) return;
    const bytes = byteCount ?? utf8ByteLength(text);
    const last = entry.segments[entry.segments.length - 1];
    if (last && last.stream === stream && stream !== 'gap') {
      last.text += text;
      last.bytes += bytes;
    } else {
      entry.segments.push({ stream, text, bytes });
    }
    entry.retainedBytes += bytes;

    while (entry.retainedBytes > MAX_EXEC_BYTES && entry.segments.length > 0) {
      const first = entry.segments[0];
      if (!first) break;
      const excess = entry.retainedBytes - MAX_EXEC_BYTES;
      if (first.bytes <= excess) {
        entry.segments.shift();
        entry.retainedBytes -= first.bytes;
        entry.truncated = true;
      } else {
        const ratio = excess / first.bytes;
        let cutChars = Math.max(1, Math.ceil(first.text.length * ratio));
        if (cutChars < first.text.length) {
          const code = first.text.charCodeAt(cutChars - 1);
          if (code >= 0xd800 && code <= 0xdbff) {
            cutChars += 1;
          }
        }
        first.text = first.text.slice(cutChars);
        const remainingBytes = utf8ByteLength(first.text);
        entry.retainedBytes -= first.bytes - remainingBytes;
        first.bytes = remainingBytes;
        entry.truncated = true;
        if (first.text.length === 0) {
          entry.segments.shift();
        }
      }
    }
  }

  function decodeExecChunk(
    execId: string,
    stream: WorkerExecStreamKind,
    b64: string
  ): { text: string; byteLength: number } {
    if (!b64) return { text: '', byteLength: 0 };
    const key = `${execId}:${stream}`;
    let decoder = decoders.get(key);
    if (!decoder) {
      decoder = new TextDecoder('utf-8');
      decoders.set(key, decoder);
    }
    try {
      const binary = atob(b64);
      const bytes = new Uint8Array(binary.length);
      for (let i = 0; i < binary.length; i += 1) {
        bytes[i] = binary.charCodeAt(i);
      }
      const text = decoder.decode(bytes, { stream: true });
      return { text, byteLength: utf8ByteLength(text) };
    } catch {
      return { text: '', byteLength: 0 };
    }
  }

  function flushExecDecoder(entry: ConsoleExecEntry, stream: WorkerExecStreamKind): void {
    const key = `${entry.execId}:${stream}`;
    const decoder = decoders.get(key);
    if (!decoder) return;
    const tail = decoder.decode(new Uint8Array(0), { stream: false });
    decoders.delete(key);
    if (tail) {
      appendExecSegment(entry, stream, tail);
    }
  }

  function handleStreamEvent(ev: WorkerStreamEnvelope): void {
    if (typeof ev.epoch === 'number') {
      if (lastEpoch !== null && ev.epoch !== lastEpoch) {
        clearConsoleState();
      }
      lastEpoch = ev.epoch;
    }

    const payload = ev.payload;
    if (!payload || typeof payload !== 'object') return;

    if (typeof ev.seq === 'number') {
      if (payload.kind !== 'gap' && ev.seq <= lastSeq) {
        return;
      }
      if (ev.seq > lastSeq) {
        lastSeq = ev.seq;
      }
    }

    const tsMs = typeof ev.ts_ms === 'number' && ev.ts_ms > 0 ? ev.ts_ms : Date.now();

    switch (payload.kind) {
      case 'exec_start': {
        const existing = findExec(payload.exec_id);
        if (existing) {
          existing.command = payload.command;
          existing.cwd = payload.cwd ?? null;
          existing.actor = payload.actor ?? '';
          existing.tsMs = tsMs;
        } else {
          pushEntry({
            kind: 'exec',
            uid: `exec-${++entrySeq}`,
            execId: payload.exec_id,
            command: payload.command,
            cwd: payload.cwd ?? null,
            actor: payload.actor ?? '',
            tsMs,
            status: 'running',
            running: true,
            exitCode: null,
            durationMs: null,
            droppedBytes: 0,
            streamed: true,
            error: null,
            segments: [],
            retainedBytes: 0,
            truncated: false,
          });
        }
        revision.value += 1;
        break;
      }

      case 'exec_out': {
        const entry = ensureExec(payload.exec_id, tsMs);
        const stream: WorkerExecStreamKind = payload.stream === 'stderr' ? 'stderr' : 'stdout';
        const decoded = decodeExecChunk(payload.exec_id, stream, payload.b64);
        if (decoded.text) {
          appendExecSegment(entry, stream, decoded.text, decoded.byteLength);
          revision.value += 1;
        }
        break;
      }

      case 'exec_exit': {
        const entry = ensureExec(payload.exec_id, tsMs);
        flushExecDecoder(entry, 'stdout');
        flushExecDecoder(entry, 'stderr');
        entry.running = false;
        entry.status = payload.status || 'completed';
        entry.exitCode = payload.exit_code ?? null;
        entry.durationMs = payload.duration_ms ?? null;
        entry.droppedBytes = payload.dropped_bytes ?? 0;
        entry.streamed = payload.streamed ?? true;
        entry.error = payload.error ?? null;
        revision.value += 1;
        break;
      }

      case 'task_start': {
        const existing = findPrompt(payload.task_id);
        const uid = existing?.uid ?? `prompt-${++entrySeq}`;
        const text = typeof payload.text === 'string' ? payload.text : '';
        if (existing) {
          existing.promptText = text;
          existing.actor = payload.actor ?? '';
          existing.backend = payload.backend ?? null;
          existing.model = payload.model ?? null;
          existing.reasoning = payload.reasoning ?? null;
          existing.tsMs = tsMs;
          if (text && existing.userMessage.parts.length === 0) {
            existing.userMessage.parts.push({ kind: 'text', text });
          }
        } else {
          pushEntry({
            kind: 'prompt',
            uid,
            taskId: payload.task_id,
            promptText: text,
            actor: payload.actor ?? '',
            backend: payload.backend ?? null,
            model: payload.model ?? null,
            reasoning: payload.reasoning ?? null,
            tsMs,
            running: true,
            stopReason: null,
            error: null,
            durationMs: null,
            droppedEvents: 0,
            userMessage: {
              uid: `${uid}-user`,
              role: 'user',
              turn: 0,
              tsMs,
              open: false,
              parts: text ? [{ kind: 'text', text }] : [],
            },
            assistantMessage: {
              uid: `${uid}-assistant`,
              role: 'assistant',
              turn: 0,
              tsMs,
              open: true,
              parts: [],
            },
          });
        }
        revision.value += 1;
        break;
      }

      case 'prompt': {
        const entry = ensurePrompt(payload.task_id, tsMs);
        if (payload.event && typeof payload.event === 'object') {
          applyMessagePartEvent(entry.assistantMessage.parts, payload.event);
          revision.value += 1;
        }
        break;
      }

      case 'task_done': {
        const entry = ensurePrompt(payload.task_id, tsMs);
        entry.running = false;
        entry.assistantMessage.open = false;
        entry.stopReason = payload.stop_reason ?? null;
        entry.error = payload.error ?? null;
        entry.durationMs = payload.duration_ms ?? null;
        entry.droppedEvents = payload.dropped_events ?? 0;
        if (entry.error) {
          const lastPart =
            entry.assistantMessage.parts[entry.assistantMessage.parts.length - 1];
          if (!(lastPart && lastPart.kind === 'error' && lastPart.text === entry.error)) {
            entry.assistantMessage.parts.push({ kind: 'error', text: entry.error });
          }
        }
        revision.value += 1;
        break;
      }

      case 'gap': {
        const dropped = typeof payload.dropped === 'number' ? payload.dropped : 0;
        if (payload.exec_id) {
          const entry = ensureExec(payload.exec_id, tsMs);
          appendExecSegment(entry, 'gap', `[… ${dropped} bytes dropped …]`);
        } else {
          pushEntry({
            kind: 'gap',
            uid: `gap-${++entrySeq}`,
            tsMs,
            dropped,
          });
        }
        revision.value += 1;
        break;
      }

      default:
        break;
    }
  }

  function close(): void {
    if (eventSource) {
      eventSource.close();
      eventSource = null;
    }
    sseConnected.value = false;
    workerId.value = null;
    lastEpoch = null;
    clearConsoleState();
  }

  function open(id: string): void {
    close();
    if (typeof window === 'undefined') return;
    workerId.value = id;
    const url = `/api/workers/${encodeURIComponent(id)}/stream`;
    const es = new EventSource(url, { withCredentials: true });
    eventSource = es;

    es.onopen = () => {
      sseConnected.value = true;
    };

    es.onerror = () => {
      sseConnected.value = false;
    };

    es.onmessage = (rawEvent: MessageEvent<string>) => {
      try {
        const parsed = JSON.parse(rawEvent.data) as WorkerStreamEnvelope;
        handleStreamEvent(parsed);
      } catch {
        // Ignore malformed SSE frame.
      }
    };
  }

  async function runExec(
    command: string,
    cwd?: string,
    timeoutMs?: number
  ): Promise<WorkerExecResponse> {
    const id = workerId.value;
    if (!id) throw new Error('No worker console is open');
    const trimmed = command.trim();
    if (!trimmed) throw new Error('Command cannot be empty');

    const body: WorkerExecRequest = { command: trimmed };
    const trimmedCwd = cwd?.trim();
    if (trimmedCwd) body.cwd = trimmedCwd;
    if (typeof timeoutMs === 'number' && timeoutMs > 0) body.timeout_ms = timeoutMs;

    const toasts = useToastsStore();
    submittingExec.value = true;
    try {
      return await apiPost<WorkerExecResponse>(
        `/api/workers/${encodeURIComponent(id)}/exec`,
        body
      );
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Failed to run command';
      toasts.pushToast('Exec failed', msg, 'error');
      throw err;
    } finally {
      submittingExec.value = false;
    }
  }

  async function sendPrompt(
    text: string,
    opts: Omit<WorkerPromptRequest, 'text'> = {}
  ): Promise<WorkerPromptResponse> {
    const id = workerId.value;
    if (!id) throw new Error('No worker console is open');
    const trimmed = text.trim();
    if (!trimmed) throw new Error('Prompt cannot be empty');

    const body: WorkerPromptRequest = { text: trimmed };
    if (opts.backend) body.backend = opts.backend;
    if (opts.model) body.model = opts.model;
    if (opts.reasoning) body.reasoning = opts.reasoning;

    const toasts = useToastsStore();
    submittingPrompt.value = true;
    try {
      return await apiPost<WorkerPromptResponse>(
        `/api/workers/${encodeURIComponent(id)}/prompt`,
        body
      );
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Failed to send prompt';
      toasts.pushToast('Prompt failed', msg, 'error');
      throw err;
    } finally {
      submittingPrompt.value = false;
    }
  }

  async function cancel(target: WorkerCancelRequest): Promise<WorkerCancelResponse> {
    const id = workerId.value;
    if (!id) throw new Error('No worker console is open');
    const toasts = useToastsStore();
    cancelling.value = true;
    try {
      const res = await apiPost<WorkerCancelResponse>(
        `/api/workers/${encodeURIComponent(id)}/cancel`,
        target
      );
      if (res.cancelled) {
        toasts.pushToast('Cancellation requested', 'Signaled worker task to stop.', 'info');
      } else {
        toasts.pushToast('Nothing to cancel', 'Task already finished on worker.', 'warning');
      }
      return res;
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Cancel failed';
      toasts.pushToast('Cancel failed', msg, 'error');
      throw err;
    } finally {
      cancelling.value = false;
    }
  }

  return {
    workerId,
    sseConnected,
    entries,
    execEntries,
    promptEntries,
    activeExec,
    activeTask,
    submittingExec,
    submittingPrompt,
    cancelling,
    revision,
    open,
    close,
    clearEntries: clearConsoleState,
    runExec,
    sendPrompt,
    cancel,
  };
});
