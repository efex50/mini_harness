<script setup lang="ts">
import { onMounted, ref } from 'vue';
import CastPlayer from '@/components/CastPlayer.vue';
import { fetchRecordings, recordingDownloadUrl } from '@/api/http';
import {
  formatBytes,
  formatDurationMs,
  formatRelativeTime,
  formatTimestamp,
} from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { ShellRecordingRecord } from '@/types/api';

const session = useSessionStore();
const toasts = useToastsStore();

const recordings = ref<ShellRecordingRecord[]>([]);
const loading = ref(false);
const workerFilter = ref('');
const activeRecording = ref<ShellRecordingRecord | null>(null);

async function load(): Promise<void> {
  if (!session.isAdmin || loading.value) return;
  loading.value = true;
  try {
    const res = await fetchRecordings({
      worker: workerFilter.value.trim() || undefined,
      limit: 200,
    });
    recordings.value = res.recordings;
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    toasts.pushToast('Recordings load failed', msg, 'error');
  } finally {
    loading.value = false;
  }
}

function applyFilters(): void {
  void load();
}

function openPlayer(rec: ShellRecordingRecord): void {
  activeRecording.value = rec;
}

function closePlayer(): void {
  activeRecording.value = null;
}

onMounted(() => {
  void load();
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Recordings</h1>
        <p class="page-subtitle">
          Server-side asciinema recordings of admin remote shell sessions
        </p>
      </div>
      <div class="page-actions">
        <button type="button" class="btn btn-secondary btn-sm" :disabled="loading" @click="load">
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <section v-if="!session.isAdmin" class="card">
      <div class="empty-state">Admin role required to view and play shell recordings.</div>
    </section>

    <template v-else>
      <form class="filter-bar" @submit.prevent="applyFilters">
        <input
          v-model="workerFilter"
          type="search"
          class="input rec-worker-filter"
          placeholder="Filter by worker ID..."
          aria-label="Filter by worker"
        />
        <button type="submit" class="btn btn-secondary btn-sm" :disabled="loading">Apply</button>
      </form>

      <section class="card">
        <div v-if="recordings.length === 0" class="empty-state">
          {{ loading ? 'Loading...' : 'No shell recordings found.' }}
        </div>

        <div v-else class="table-wrap">
          <table class="data-table">
            <thead>
              <tr>
                <th>Worker</th>
                <th>Actor</th>
                <th>Start</th>
                <th>Duration</th>
                <th>Size</th>
                <th>Flags</th>
                <th>Actions</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="rec in recordings" :key="rec.id" :data-recording-id="rec.id">
                <td>
                  <div class="cell-primary mono text-sm">{{ rec.worker }}</div>
                  <div class="cell-sub mono">{{ rec.shell_id }}</div>
                </td>
                <td class="text-sm">{{ rec.actor || '—' }}</td>
                <td class="text-sm" :title="formatTimestamp(rec.started_ms)">
                  <div>{{ formatRelativeTime(rec.started_ms) }}</div>
                  <div class="cell-sub mono">{{ rec.width }}&times;{{ rec.height }}</div>
                </td>
                <td class="mono text-sm">{{ formatDurationMs(rec.duration_ms) }}</td>
                <td class="mono text-sm">{{ formatBytes(rec.bytes) }}</td>
                <td>
                  <div class="rec-flags">
                    <span v-if="rec.truncated" class="badge-amber">truncated</span>
                    <span v-if="rec.input_recorded" class="badge-indigo">input</span>
                    <span v-if="(rec.dropped_events ?? 0) > 0" class="badge-rose">
                      dropped {{ rec.dropped_events }}
                    </span>
                    <span
                      v-if="!rec.truncated && !rec.input_recorded && !(rec.dropped_events ?? 0)"
                      class="text-xs text-muted"
                    >
                      —
                    </span>
                  </div>
                </td>
                <td>
                  <div class="rec-actions">
                    <button
                      type="button"
                      class="btn btn-primary btn-xs"
                      @click="openPlayer(rec)"
                    >
                      Play
                    </button>
                    <a
                      :href="recordingDownloadUrl(rec.id)"
                      :download="rec.file"
                      class="btn btn-secondary btn-xs"
                    >
                      Download
                    </a>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </section>
    </template>

    <div v-if="activeRecording" class="task-modal-backdrop" @click.self="closePlayer">
      <div
        class="task-modal rec-player-modal"
        role="dialog"
        aria-modal="true"
        :aria-label="`Recording player for ${activeRecording.id}`"
      >
        <header class="task-modal-head">
          <div class="task-modal-title-group">
            <h2 class="task-modal-title mono">{{ activeRecording.worker }}</h2>
            <span class="badge-subtle mono">{{ activeRecording.shell_id }}</span>
            <span class="text-xs text-muted">{{ formatTimestamp(activeRecording.started_ms) }}</span>
            <span class="text-xs text-muted">{{ formatBytes(activeRecording.bytes) }}</span>
            <span v-if="activeRecording.truncated" class="badge-amber">truncated</span>
          </div>
          <div class="task-modal-actions">
            <a
              :href="recordingDownloadUrl(activeRecording.id)"
              :download="activeRecording.file"
              class="btn btn-secondary btn-xs"
            >
              Download
            </a>
            <button type="button" class="btn btn-ghost btn-xs" @click="closePlayer">Close</button>
          </div>
        </header>
        <div class="task-modal-body">
          <CastPlayer :recording="activeRecording" />
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.rec-worker-filter {
  max-width: 240px;
}

.rec-flags {
  display: flex;
  align-items: center;
  gap: 4px;
  flex-wrap: wrap;
}

.rec-actions {
  display: flex;
  align-items: center;
  gap: 6px;
}

.rec-player-modal {
  width: min(1040px, 100%);
}
</style>
