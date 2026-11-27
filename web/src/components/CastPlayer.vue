<script setup lang="ts">
import '@xterm/xterm/css/xterm.css';
import { Terminal, type ITheme } from '@xterm/xterm';
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { ApiError, fetchRecordingCast } from '@/api/http';
import { installStyleNoncePatch } from '@/lib/cspNonce';
import { formatElapsedClock } from '@/lib/format';
import type { ShellRecordingRecord } from '@/types/api';

const MAX_IDLE_GAP_SECS = 2.0;

interface CastHeader {
  version: number;
  width: number;
  height: number;
  timestamp?: number;
  title?: string;
}

interface CastEvent {
  playT: number;
  kind: 'o' | 'r';
  data: string;
}

const props = defineProps<{
  recording: ShellRecordingRecord;
}>();

const loading = ref(true);
const loadError = ref('');
const playing = ref(false);
const speed = ref<1 | 2 | 4>(1);
const currentPlaySecs = ref(0);
const totalPlaySecs = ref(0);
const termCols = ref(props.recording.width || 80);
const termRows = ref(props.recording.height || 24);
const termHostEl = ref<HTMLElement | null>(null);

let term: Terminal | null = null;
let parsedHeader: CastHeader = {
  version: 2,
  width: props.recording.width || 80,
  height: props.recording.height || 24,
};
let events: CastEvent[] = [];
let eventIdx = 0;
let rafId: number | null = null;
let lastFrameTimeMs = 0;
let loadGeneration = 0;

const currentClock = computed(() => formatElapsedClock(currentPlaySecs.value * 1000));
const totalClock = computed(() => formatElapsedClock(totalPlaySecs.value * 1000));
const isAtEnd = computed(
  () => events.length > 0 && eventIdx >= events.length && !playing.value
);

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
    'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace'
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

function parseCastText(raw: string): { header: CastHeader; events: CastEvent[]; totalSecs: number } {
  const lines = raw.split(/\r?\n/).filter((line) => line.trim().length > 0);
  if (lines.length === 0) {
    throw new Error('Recording file is empty');
  }

  const hdrRaw = JSON.parse(lines[0]) as Record<string, unknown>;
  if (hdrRaw.version !== 2) {
    throw new Error(`Unsupported asciicast version: ${String(hdrRaw.version)}`);
  }

  const width =
    typeof hdrRaw.width === 'number' && hdrRaw.width > 0
      ? Math.min(1000, Math.floor(hdrRaw.width))
      : props.recording.width || 80;
  const height =
    typeof hdrRaw.height === 'number' && hdrRaw.height > 0
      ? Math.min(1000, Math.floor(hdrRaw.height))
      : props.recording.height || 24;

  const header: CastHeader = {
    version: 2,
    width,
    height,
    timestamp: typeof hdrRaw.timestamp === 'number' ? hdrRaw.timestamp : undefined,
    title: typeof hdrRaw.title === 'string' ? hdrRaw.title : undefined,
  };

  const parsedEvents: CastEvent[] = [];
  let prevRawT = 0;
  let prevPlayT = 0;

  for (let i = 1; i < lines.length; i += 1) {
    let entry: unknown;
    try {
      entry = JSON.parse(lines[i]);
    } catch {
      continue;
    }
    if (!Array.isArray(entry) || entry.length < 3) continue;
    const rawT = typeof entry[0] === 'number' && Number.isFinite(entry[0]) ? Math.max(0, entry[0]) : prevRawT;
    const kind = entry[1];
    const data = entry[2];
    if ((kind !== 'o' && kind !== 'r') || typeof data !== 'string') {
      // Advance raw timeline monotonically for skipped events (such as 'i')? Keep gaps tied to rendered events.
      continue;
    }

    const clampedRawT = Math.max(prevRawT, rawT);
    const delta = Math.min(clampedRawT - prevRawT, MAX_IDLE_GAP_SECS);
    const playT = prevPlayT + delta;
    prevRawT = clampedRawT;
    prevPlayT = playT;

    parsedEvents.push({ playT, kind, data });
  }

  return { header, events: parsedEvents, totalSecs: prevPlayT };
}

function applyResizeEvent(sizeSpec: string): void {
  if (!term) return;
  const parts = sizeSpec.toLowerCase().split('x');
  if (parts.length !== 2) return;
  const w = Number.parseInt(parts[0], 10);
  const h = Number.parseInt(parts[1], 10);
  if (!Number.isFinite(w) || !Number.isFinite(h) || w < 1 || h < 1) return;
  const cols = Math.min(1000, w);
  const rows = Math.min(1000, h);
  term.resize(cols, rows);
  termCols.value = cols;
  termRows.value = rows;
}

function emitEvent(ev: CastEvent): void {
  if (!term) return;
  if (ev.kind === 'o') {
    term.write(ev.data);
  } else if (ev.kind === 'r') {
    applyResizeEvent(ev.data);
  }
}

function stopLoop(): void {
  if (rafId !== null) {
    window.cancelAnimationFrame(rafId);
    rafId = null;
  }
}

function stepFrame(nowMs: number): void {
  if (!playing.value) return;
  if (lastFrameTimeMs === 0) {
    lastFrameTimeMs = nowMs;
  }
  const dtSecs = Math.max(0, (nowMs - lastFrameTimeMs) / 1000);
  lastFrameTimeMs = nowMs;

  const nextT = Math.min(totalPlaySecs.value, currentPlaySecs.value + dtSecs * speed.value);
  currentPlaySecs.value = nextT;

  while (eventIdx < events.length && events[eventIdx].playT <= nextT + 1e-6) {
    emitEvent(events[eventIdx]);
    eventIdx += 1;
  }

  if (eventIdx >= events.length) {
    currentPlaySecs.value = totalPlaySecs.value;
    playing.value = false;
    stopLoop();
    return;
  }

  rafId = window.requestAnimationFrame(stepFrame);
}

function startPlay(): void {
  if (loading.value || loadError.value || events.length === 0) return;
  if (eventIdx >= events.length) {
    seekTo(0);
  }
  playing.value = true;
  lastFrameTimeMs = 0;
  stopLoop();
  rafId = window.requestAnimationFrame(stepFrame);
}

function pausePlay(): void {
  playing.value = false;
  stopLoop();
}

function togglePlay(): void {
  if (playing.value) {
    pausePlay();
  } else {
    startPlay();
  }
}

function setSpeed(nextSpeed: 1 | 2 | 4): void {
  speed.value = nextSpeed;
}

function seekTo(targetSecs: number): void {
  if (!term) return;
  const clamped = Math.max(0, Math.min(totalPlaySecs.value, targetSecs));
  term.reset();
  term.resize(parsedHeader.width, parsedHeader.height);
  termCols.value = parsedHeader.width;
  termRows.value = parsedHeader.height;

  let idx = 0;
  let pendingOut = '';
  while (idx < events.length && events[idx].playT <= clamped + 1e-6) {
    const ev = events[idx];
    if (ev.kind === 'o') {
      pendingOut += ev.data;
    } else if (ev.kind === 'r') {
      if (pendingOut) {
        term.write(pendingOut);
        pendingOut = '';
      }
      applyResizeEvent(ev.data);
    }
    idx += 1;
  }
  if (pendingOut) {
    term.write(pendingOut);
  }

  eventIdx = idx;
  currentPlaySecs.value = clamped;
  lastFrameTimeMs = 0;
  if (idx >= events.length && playing.value) {
    playing.value = false;
    stopLoop();
  }
}

function onSeekInput(ev: Event): void {
  const input = ev.target as HTMLInputElement;
  const val = Number.parseFloat(input.value);
  if (Number.isFinite(val)) {
    seekTo(val);
  }
}

function destroyTerminal(): void {
  stopLoop();
  playing.value = false;
  term?.dispose();
  term = null;
}

function createTerminal(cols: number, rows: number): void {
  destroyTerminal();
  const host = termHostEl.value;
  if (!host) return;

  installStyleNoncePatch();
  const { theme, fontFamily } = buildTerminalTheme();

  term = new Terminal({
    cols,
    rows,
    disableStdin: true,
    cursorBlink: false,
    convertEol: false,
    fontSize: 13,
    lineHeight: 1.35,
    fontFamily,
    scrollback: 5000,
    theme,
  });
  term.open(host);
}

async function loadRecording(): Promise<void> {
  const gen = ++loadGeneration;
  pausePlay();
  loading.value = true;
  loadError.value = '';
  events = [];
  eventIdx = 0;
  currentPlaySecs.value = 0;
  totalPlaySecs.value = 0;

  try {
    const raw = await fetchRecordingCast(props.recording.id);
    if (gen !== loadGeneration) return;

    const parsed = parseCastText(raw);
    parsedHeader = parsed.header;
    events = parsed.events;
    totalPlaySecs.value = parsed.totalSecs;
    termCols.value = parsed.header.width;
    termRows.value = parsed.header.height;
    loading.value = false;

    createTerminal(parsed.header.width, parsed.header.height);
    if (events.length > 0) {
      startPlay();
    }
  } catch (err) {
    if (gen !== loadGeneration) return;
    loading.value = false;
    loadError.value =
      err instanceof ApiError
        ? err.message
        : err instanceof Error
          ? err.message
          : 'Failed to load recording';
  }
}

onMounted(() => {
  void loadRecording();
});

watch(
  () => props.recording.id,
  () => {
    void loadRecording();
  }
);

onBeforeUnmount(() => {
  loadGeneration += 1;
  destroyTerminal();
});
</script>

<template>
  <div class="cast-player" data-testid="cast-player">
    <div v-if="loading" class="empty-state">Loading recording...</div>
    <div v-else-if="loadError" class="alert-error">{{ loadError }}</div>

    <div v-show="!loading && !loadError" class="cast-player-stage">
      <div class="cast-terminal-wrap">
        <div ref="termHostEl" class="cast-terminal-host"></div>
      </div>

      <div class="cast-controls">
        <button
          type="button"
          class="btn btn-primary btn-xs"
          data-testid="cast-play-toggle"
          :disabled="events.length === 0"
          @click="togglePlay"
        >
          {{ playing ? 'Pause' : isAtEnd ? 'Replay' : 'Play' }}
        </button>

        <input
          type="range"
          class="cast-scrubber"
          min="0"
          :max="Math.max(totalPlaySecs, 0.001)"
          step="0.05"
          :value="currentPlaySecs"
          :disabled="events.length === 0"
          aria-label="Playback position"
          data-testid="cast-scrubber"
          @input="onSeekInput"
        />

        <span class="mono text-xs text-muted cast-clock">
          {{ currentClock }} / {{ totalClock }}
        </span>

        <div class="cast-speeds" role="group" aria-label="Playback speed">
          <button
            v-for="s in ([1, 2, 4] as const)"
            :key="s"
            type="button"
            class="btn btn-xs"
            :class="speed === s ? 'btn-primary' : 'btn-secondary'"
            :data-testid="`cast-speed-${s}x`"
            @click="setSpeed(s)"
          >
            {{ s }}x
          </button>
        </div>

        <span class="mono text-xs text-muted">
          {{ termCols }}&times;{{ termRows }}
        </span>
      </div>
    </div>
  </div>
</template>

<style scoped>
.cast-player {
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.cast-player-stage {
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.cast-terminal-wrap {
  padding: 10px 12px;
  border-radius: 8px;
  background: var(--bg-code);
  border: 1px solid var(--border-subtle);
  overflow: auto;
  max-height: 62vh;
}

.cast-terminal-host {
  display: inline-block;
  min-width: 100%;
}

.cast-controls {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
}

.cast-scrubber {
  flex: 1;
  min-width: 140px;
  accent-color: var(--indigo-500, #6366f1);
  cursor: pointer;
}

.cast-clock {
  white-space: nowrap;
}

.cast-speeds {
  display: inline-flex;
  align-items: center;
  gap: 4px;
}
</style>
