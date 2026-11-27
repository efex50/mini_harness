import { defineStore } from 'pinia';
import { ref } from 'vue';
import {
  ApiError,
  cancelBulkExec,
  fetchBulkExec,
  fetchBulkExecs,
  startBulkExec,
} from '@/api/http';
import { appendExecOutputSegment, ExecDecoderPool } from '@/lib/execStream';
import type {
  BulkCounts,
  BulkExecRequest,
  BulkExecResponse,
  BulkGroup,
  BulkRowSnapshot,
  BulkRowStatus,
  BulkSnapshotResponse,
  BulkStreamEnvelope,
  BulkSummary,
  ExecOutputSegment,
  WorkerExecStreamKind,
} from '@/types/api';
import { useToastsStore } from './toasts';

export const MAX_BULK_WORKER_BYTES = 512 * 1024; // 512 KiB per worker retained client side

export interface BulkRowState {
  worker: string;
  execId: string | null;
  status: BulkRowStatus;
  exitCode: number | null;
  durationMs: number | null;
  bytes: number;
  streamedBytes: number;
  droppedBytes: number;
  segments: ExecOutputSegment[];
  retainedBytes: number;
  truncated: boolean;
}

export interface BulkRunState {
  bulkId: string;
  command: string;
  cwd: string | null;
  selector: string;
  maxParallel: number;
  startedMs: number;
  done: boolean;
  durationMs: number | null;
  actor: string;
  rows: BulkRowState[];
  counts: BulkCounts;
  groups: BulkGroup[];
}

function emptyCounts(): BulkCounts {
  return {
    ok: 0,
    failed: 0,
    timeout: 0,
    cancelled: 0,
    denied: 0,
    busy: 0,
    offline: 0,
  };
}

function recomputeCounts(rows: BulkRowState[]): BulkCounts {
  const counts = emptyCounts();
  for (const row of rows) {
    switch (row.status) {
      case 'ok':
        counts.ok += 1;
        break;
      case 'failed':
        counts.failed += 1;
        break;
      case 'timeout':
        counts.timeout += 1;
        break;
      case 'cancelled':
        counts.cancelled += 1;
        break;
      case 'denied':
        counts.denied += 1;
        break;
      case 'busy':
        counts.busy += 1;
        break;
      case 'offline':
        counts.offline += 1;
        break;
      default:
        break;
    }
  }
  return counts;
}

function rowFromSnapshot(snap: BulkRowSnapshot): BulkRowState {
  return {
    worker: snap.worker,
    execId: snap.exec_id ?? null,
    status: snap.status,
    exitCode: snap.exit_code ?? null,
    durationMs: snap.duration_ms ?? null,
    bytes: snap.bytes ?? 0,
    streamedBytes: 0,
    droppedBytes: snap.dropped_bytes ?? 0,
    segments: [],
    retainedBytes: 0,
    truncated: false,
  };
}

function runFromSnapshot(snap: BulkSnapshotResponse): BulkRunState {
  return {
    bulkId: snap.bulk_id,
    command: snap.command,
    cwd: snap.cwd ?? null,
    selector: snap.selector,
    maxParallel: snap.max_parallel,
    startedMs: snap.started_ms,
    done: snap.done,
    durationMs: snap.duration_ms ?? null,
    actor: '',
    rows: (snap.rows ?? []).map(rowFromSnapshot),
    counts: snap.counts ?? emptyCounts(),
    groups: snap.groups ?? [],
  };
}

export const useBulkExecStore = defineStore('bulkExec', () => {
  const recentBulks = ref<BulkSummary[]>([]);
  const loadingRecent = ref(false);
  const submitting = ref(false);
  const cancelling = ref(false);
  const loadingRun = ref(false);
  const sseConnected = ref(false);
  const activeRun = ref<BulkRunState | null>(null);
  const submitError = ref('');
  const runError = ref('');

  let eventSource: EventSource | null = null;
  let lastSeq = -1;
  let openToken = 0;
  const decoders = new ExecDecoderPool();

  function closeStream(): void {
    if (eventSource) {
      eventSource.close();
      eventSource = null;
    }
    sseConnected.value = false;
    decoders.clear();
    lastSeq = -1;
  }

  function ensureRow(run: BulkRunState, worker: string, execId?: string | null): BulkRowState {
    let row = run.rows.find((item) => item.worker === worker);
    if (!row) {
      row = {
        worker,
        execId: execId ?? null,
        status: 'queued',
        exitCode: null,
        durationMs: null,
        bytes: 0,
        streamedBytes: 0,
        droppedBytes: 0,
        segments: [],
        retainedBytes: 0,
        truncated: false,
      };
      run.rows.push(row);
    } else if (execId) {
      row.execId = execId;
    }
    return row;
  }

  function flushWorkerDecoders(row: BulkRowState): void {
    for (const stream of ['stdout', 'stderr'] as const) {
      const tail = decoders.flush(`${row.worker}:${stream}`);
      if (tail) {
        appendExecOutputSegment(row, stream, tail, MAX_BULK_WORKER_BYTES);
      }
    }
  }

  function handleStreamEvent(ev: BulkStreamEnvelope): void {
    const run = activeRun.value;
    if (!run) return;
    const payload = ev.payload;
    if (!payload || typeof payload !== 'object') return;

    if (typeof ev.seq === 'number') {
      if (ev.seq <= lastSeq) return;
      lastSeq = ev.seq;
    }

    switch (payload.kind) {
      case 'bulk_start': {
        if (payload.bulk_id !== run.bulkId) return;
        run.command = payload.command;
        run.cwd = payload.cwd ?? null;
        run.selector = payload.selector;
        run.maxParallel = payload.max_parallel;
        run.actor = payload.actor ?? '';
        for (const worker of payload.workers ?? []) {
          ensureRow(run, worker);
        }
        break;
      }

      case 'row': {
        const row = ensureRow(run, payload.worker, payload.exec_id);
        row.status = payload.status;
        if (!run.done) {
          run.counts = recomputeCounts(run.rows);
        }
        break;
      }

      case 'out': {
        const row = ensureRow(run, payload.worker, payload.exec_id);
        const stream: WorkerExecStreamKind = payload.stream === 'stderr' ? 'stderr' : 'stdout';
        const decoded = decoders.decode(`${payload.worker}:${stream}`, payload.b64);
        if (decoded.rawBytes > 0) {
          row.streamedBytes += decoded.rawBytes;
          if (row.streamedBytes > row.bytes) {
            row.bytes = row.streamedBytes;
          }
        }
        if (decoded.text) {
          appendExecOutputSegment(
            row,
            stream,
            decoded.text,
            MAX_BULK_WORKER_BYTES,
            decoded.byteLength
          );
        }
        break;
      }

      case 'gap': {
        const row = ensureRow(run, payload.worker, payload.exec_id);
        const dropped = typeof payload.dropped === 'number' ? payload.dropped : 0;
        appendExecOutputSegment(
          row,
          'gap',
          `[… ${dropped} bytes dropped …]\n`,
          MAX_BULK_WORKER_BYTES
        );
        break;
      }

      case 'exit': {
        const row = ensureRow(run, payload.worker, payload.exec_id);
        flushWorkerDecoders(row);
        row.status = payload.status;
        row.exitCode = payload.exit_code ?? null;
        row.durationMs = payload.duration_ms ?? null;
        if (typeof payload.dropped_bytes === 'number') {
          row.droppedBytes = payload.dropped_bytes;
        }
        if (!run.done) {
          run.counts = recomputeCounts(run.rows);
        }
        break;
      }

      case 'bulk_done': {
        if (payload.bulk_id !== run.bulkId) return;
        for (const row of run.rows) {
          flushWorkerDecoders(row);
        }
        run.done = true;
        run.counts = payload.counts ?? recomputeCounts(run.rows);
        run.groups = payload.groups ?? [];
        run.durationMs = payload.duration_ms ?? null;
        closeStream();
        void loadRecent(true);
        break;
      }

      default:
        break;
    }
  }

  function connectStream(bulkId: string, token: number): void {
    if (typeof window === 'undefined') return;
    if (token !== openToken) return;
    const url = `/api/exec/${encodeURIComponent(bulkId)}/stream`;
    const es = new EventSource(url, { withCredentials: true });
    eventSource = es;

    es.onopen = () => {
      if (token !== openToken) return;
      sseConnected.value = true;
    };

    es.onerror = () => {
      if (token !== openToken) return;
      sseConnected.value = false;
      if (activeRun.value?.done) {
        closeStream();
      }
    };

    es.onmessage = (rawEvent: MessageEvent<string>) => {
      if (token !== openToken) return;
      try {
        const parsed = JSON.parse(rawEvent.data) as BulkStreamEnvelope;
        handleStreamEvent(parsed);
      } catch {
        // Ignore malformed SSE frame.
      }
    };
  }

  async function loadRecent(silent = false): Promise<void> {
    if (loadingRecent.value) return;
    loadingRecent.value = true;
    try {
      const res = await fetchBulkExecs();
      recentBulks.value = res.bulks ?? [];
    } catch (err) {
      if (!silent) {
        const toasts = useToastsStore();
        const msg = err instanceof Error ? err.message : 'Failed to load recent bulk runs';
        toasts.pushToast('Bulk exec history failed', msg, 'error');
      }
    } finally {
      loadingRecent.value = false;
    }
  }

  async function openRun(bulkId: string): Promise<void> {
    const token = ++openToken;
    closeStream();
    loadingRun.value = true;
    runError.value = '';
    try {
      const snap = await fetchBulkExec(bulkId);
      if (token !== openToken) return;
      activeRun.value = runFromSnapshot(snap);
      connectStream(bulkId, token);
    } catch (err) {
      if (token !== openToken) return;
      const msg = err instanceof ApiError || err instanceof Error ? err.message : 'Failed to load run';
      runError.value = msg;
      const toasts = useToastsStore();
      toasts.pushToast('Failed to load bulk run', msg, 'error');
    } finally {
      if (token === openToken) {
        loadingRun.value = false;
      }
    }
  }

  async function submitBulk(request: BulkExecRequest): Promise<BulkExecResponse> {
    const toasts = useToastsStore();
    submitting.value = true;
    submitError.value = '';
    try {
      const res = await startBulkExec(request);
      await openRun(res.bulk_id);
      void loadRecent(true);
      return res;
    } catch (err) {
      const msg =
        err instanceof ApiError || err instanceof Error ? err.message : 'Failed to start bulk exec';
      submitError.value = msg;
      toasts.pushToast('Bulk exec failed', msg, 'error');
      throw err;
    } finally {
      submitting.value = false;
    }
  }

  async function cancelActive(): Promise<void> {
    const run = activeRun.value;
    if (!run || run.done || cancelling.value) return;
    const toasts = useToastsStore();
    cancelling.value = true;
    try {
      const res = await cancelBulkExec(run.bulkId);
      if (res.cancelled) {
        toasts.pushToast('Bulk exec cancelled', `Cancellation requested for ${run.bulkId}.`, 'info');
      } else {
        toasts.pushToast('Nothing to cancel', `Bulk run ${run.bulkId} has already finished.`, 'warning');
      }
      void loadRecent(true);
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Cancel failed';
      toasts.pushToast('Cancel failed', msg, 'error');
    } finally {
      cancelling.value = false;
    }
  }

  function reset(): void {
    openToken += 1;
    closeStream();
    recentBulks.value = [];
    activeRun.value = null;
    submitError.value = '';
    runError.value = '';
    loadingRecent.value = false;
    loadingRun.value = false;
    submitting.value = false;
    cancelling.value = false;
  }

  return {
    recentBulks,
    loadingRecent,
    submitting,
    cancelling,
    loadingRun,
    sseConnected,
    activeRun,
    submitError,
    runError,
    loadRecent,
    openRun,
    submitBulk,
    cancelActive,
    closeStream,
    reset,
  };
});
