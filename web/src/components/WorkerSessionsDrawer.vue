<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import {
  ApiError,
  fetchWorkerSessionHistory,
  fetchWorkerSessions,
  formatWorkerApiError,
  resumeWorkerSession,
  terminateWorkerSession,
} from '@/api/http';
import StatusPill from '@/components/StatusPill.vue';
import { formatRelativeTime, formatTimestamp } from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type {
  WorkerInventoryView,
  WorkerSessionHistoryResponse,
  WorkerSessionSummary,
} from '@/types/api';

const props = defineProps<{
  workerId: string;
  worker: WorkerInventoryView | null;
}>();

const emit = defineEmits<{
  close: [];
  openConsole: [workerId: string];
}>();

const session = useSessionStore();
const toasts = useToastsStore();

const sessions = ref<WorkerSessionSummary[]>([]);
const loading = ref(false);
const listError = ref('');

const expandedHistoryId = ref<string | null>(null);
const historyById = ref<Record<string, WorkerSessionHistoryResponse>>({});
const historyLoadingId = ref<string | null>(null);
const historyErrorById = ref<Record<string, string>>({});

const resumeOpenId = ref<string | null>(null);
const resumePrompt = ref('');
const resumingId = ref<string | null>(null);
const terminatingId = ref<string | null>(null);

let disposed = false;

const workerOnline = computed(() => props.worker?.online ?? true);

const sortedSessions = computed(() =>
  [...sessions.value].sort((a, b) => b.updated_at_secs - a.updated_at_secs)
);

async function refreshSessions(): Promise<void> {
  if (!session.canOperate || !workerOnline.value || loading.value || disposed) return;
  loading.value = true;
  listError.value = '';
  try {
    const res = await fetchWorkerSessions(props.workerId);
    if (!disposed) {
      sessions.value = res.sessions ?? [];
    }
  } catch (err) {
    if (!disposed) {
      listError.value = formatWorkerApiError(err, 'Failed to load sessions');
    }
  } finally {
    loading.value = false;
  }
}

async function toggleHistory(s: WorkerSessionSummary): Promise<void> {
  if (expandedHistoryId.value === s.session_id) {
    expandedHistoryId.value = null;
    return;
  }
  expandedHistoryId.value = s.session_id;
  if (historyLoadingId.value === s.session_id) return;

  historyLoadingId.value = s.session_id;
  const nextErrors = { ...historyErrorById.value };
  delete nextErrors[s.session_id];
  historyErrorById.value = nextErrors;

  try {
    const res = await fetchWorkerSessionHistory(props.workerId, s.session_id);
    if (!disposed) {
      historyById.value = {
        ...historyById.value,
        [s.session_id]: res,
      };
    }
  } catch (err) {
    if (!disposed) {
      historyErrorById.value = {
        ...historyErrorById.value,
        [s.session_id]: formatWorkerApiError(err, 'Failed to load session history'),
      };
    }
  } finally {
    if (historyLoadingId.value === s.session_id) {
      historyLoadingId.value = null;
    }
  }
}

function toggleResume(s: WorkerSessionSummary): void {
  if (resumeOpenId.value === s.session_id) {
    resumeOpenId.value = null;
    resumePrompt.value = '';
    return;
  }
  resumeOpenId.value = s.session_id;
  resumePrompt.value = '';
}

async function submitResume(s: WorkerSessionSummary): Promise<void> {
  const text = resumePrompt.value.trim();
  if (!text || !workerOnline.value || resumingId.value) return;
  resumingId.value = s.session_id;
  try {
    const res = await resumeWorkerSession(props.workerId, s.session_id, { text });
    if (disposed) return;
    resumePrompt.value = '';
    resumeOpenId.value = null;
    toasts.pushToast(
      'Session resumed',
      `Task ${res.task_id} started in worker console`,
      'success'
    );
    emit('openConsole', props.workerId);
  } catch (err) {
    if (!disposed) {
      toasts.pushToast(
        'Resume failed',
        formatWorkerApiError(err, 'Failed to resume session'),
        'error'
      );
    }
  } finally {
    resumingId.value = null;
  }
}

async function handleTerminate(s: WorkerSessionSummary): Promise<void> {
  if (!s.active_task_id || !workerOnline.value || terminatingId.value) return;
  if (
    !window.confirm(
      `Terminate running session ${s.session_id} on worker ${props.workerId}?`
    )
  ) {
    return;
  }
  terminatingId.value = s.session_id;
  try {
    const res = await terminateWorkerSession(props.workerId, s.session_id);
    if (disposed) return;
    if (res.cancelled) {
      toasts.pushToast(
        'Session terminated',
        res.task_id ? `Task ${res.task_id} cancelled` : s.session_id,
        'success'
      );
    } else {
      toasts.pushToast('Session not running', `${s.session_id} already finished`, 'info');
    }
    await refreshSessions();
  } catch (err) {
    if (!disposed) {
      if (err instanceof ApiError && err.status === 404) {
        toasts.pushToast('Session not running', `${s.session_id} is no longer active`, 'warning');
        await refreshSessions();
      } else {
        toasts.pushToast(
          'Terminate failed',
          formatWorkerApiError(err, 'Failed to terminate session'),
          'error'
        );
      }
    }
  } finally {
    terminatingId.value = null;
  }
}

function handleKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape') {
    emit('close');
  }
}

function resetAndLoad(): void {
  sessions.value = [];
  listError.value = '';
  expandedHistoryId.value = null;
  historyById.value = {};
  historyErrorById.value = {};
  resumeOpenId.value = null;
  resumePrompt.value = '';
  if (session.canOperate && workerOnline.value) {
    void refreshSessions();
  }
}

watch(
  () => props.workerId,
  () => {
    resetAndLoad();
  }
);

onMounted(() => {
  window.addEventListener('keydown', handleKeydown);
  resetAndLoad();
});

onBeforeUnmount(() => {
  disposed = true;
  window.removeEventListener('keydown', handleKeydown);
});
</script>

<template>
  <div class="console-backdrop" @click="emit('close')"></div>
  <aside
    class="console-drawer"
    role="dialog"
    aria-modal="true"
    :aria-label="`Agent sessions for ${workerId}`"
  >
    <header class="console-header">
      <div class="console-title-row">
        <div class="console-title-group">
          <h2 class="console-title mono">{{ workerId }}</h2>
          <StatusPill v-if="worker" :status="worker.status" />
          <span class="badge-subtle">Sessions</span>
        </div>
        <div class="console-header-actions">
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            aria-label="Close drawer"
            @click="emit('close')"
          >
            Close
          </button>
        </div>
      </div>

      <div v-if="!workerOnline" class="alert-error console-offline-alert">
        Worker is offline. Session inspection is unavailable until it reconnects.
      </div>
    </header>

    <div class="console-body">
      <div v-if="!session.canOperate" class="alert-error">
        Operator role required to inspect or resume worker sessions.
      </div>

      <template v-else>
        <div class="process-log-toolbar">
          <button
            type="button"
            class="btn btn-secondary btn-xs"
            :disabled="!workerOnline || loading"
            data-testid="worker-sessions-refresh"
            @click="refreshSessions()"
          >
            {{ loading ? 'Refreshing...' : 'Refresh' }}
          </button>
          <span class="text-xs text-muted">
            {{ sortedSessions.length }} session{{ sortedSessions.length === 1 ? '' : 's' }}
          </span>
        </div>

        <div v-if="listError" class="alert-error console-offline-alert">{{ listError }}</div>

        <div
          v-if="!loading && !listError && sortedSessions.length === 0"
          class="empty-state"
        >
          No recorded agent sessions on this worker.
        </div>

        <div v-else class="console-entries">
          <article
            v-for="s in sortedSessions"
            :key="s.session_id"
            class="console-exec-card"
            :data-testid="`session-card-${s.session_id}`"
          >
            <div class="console-exec-head">
              <div class="console-exec-cmd-wrap">
                <code class="console-exec-cmd mono">{{ s.session_id }}</code>
                <span class="badge-subtle mono">{{ s.backend }}</span>
                <span v-if="s.agent_name" class="badge-subtle">{{ s.agent_name }}</span>
                <span v-if="s.model" class="tag-chip mono">{{ s.model }}</span>
                <span
                  v-if="s.active_task_id"
                  class="badge-subtle badge-emerald"
                  :title="`Task ${s.active_task_id}`"
                  :data-testid="`session-running-${s.session_id}`"
                >
                  running
                </span>
              </div>
              <div class="console-exec-meta">
                <button
                  type="button"
                  class="btn btn-secondary btn-xs"
                  :disabled="!workerOnline || historyLoadingId === s.session_id"
                  :data-testid="`session-history-btn-${s.session_id}`"
                  @click="toggleHistory(s)"
                >
                  {{
                    expandedHistoryId === s.session_id
                      ? 'Hide history'
                      : historyLoadingId === s.session_id
                        ? 'Loading...'
                        : 'View history'
                  }}
                </button>
                <button
                  type="button"
                  class="btn btn-primary btn-xs"
                  :disabled="!workerOnline || resumingId === s.session_id"
                  :data-testid="`session-resume-btn-${s.session_id}`"
                  @click="toggleResume(s)"
                >
                  Resume
                </button>
                <button
                  v-if="s.active_task_id"
                  type="button"
                  class="btn btn-rose btn-xs"
                  :disabled="!workerOnline || terminatingId === s.session_id"
                  :data-testid="`session-terminate-btn-${s.session_id}`"
                  @click="handleTerminate(s)"
                >
                  {{ terminatingId === s.session_id ? 'Terminating...' : 'Terminate' }}
                </button>
              </div>
            </div>

            <div class="console-exec-sub text-xs text-muted">
              <span>{{ s.turn_count }} turn{{ s.turn_count === 1 ? '' : 's' }}</span>
              <span :title="formatTimestamp(s.updated_at_secs)">
                · updated {{ formatRelativeTime(s.updated_at_secs) }}
              </span>
              <span v-if="s.active_task_id" class="mono">
                · task {{ s.active_task_id }}
              </span>
            </div>

            <div v-if="s.preview" class="session-preview text-sm">
              {{ s.preview }}
            </div>

            <form
              v-if="resumeOpenId === s.session_id"
              class="session-resume-form"
              @submit.prevent="submitResume(s)"
            >
              <textarea
                v-model="resumePrompt"
                class="composer-textarea"
                rows="2"
                placeholder="Follow-up prompt to resume this session..."
                :disabled="!workerOnline || resumingId === s.session_id"
                :data-testid="`session-resume-input-${s.session_id}`"
              ></textarea>
              <div class="session-resume-actions">
                <button
                  type="button"
                  class="btn btn-ghost btn-xs"
                  :disabled="resumingId === s.session_id"
                  @click="toggleResume(s)"
                >
                  Cancel
                </button>
                <button
                  type="submit"
                  class="btn btn-primary btn-xs"
                  :disabled="!workerOnline || resumingId === s.session_id || !resumePrompt.trim()"
                  :data-testid="`session-resume-submit-${s.session_id}`"
                >
                  {{ resumingId === s.session_id ? 'Resuming...' : 'Send follow-up' }}
                </button>
              </div>
            </form>

            <div
              v-if="expandedHistoryId === s.session_id"
              class="session-history-panel"
              :data-testid="`session-history-panel-${s.session_id}`"
            >
              <div
                v-if="historyErrorById[s.session_id]"
                class="alert-error console-offline-alert"
              >
                {{ historyErrorById[s.session_id] }}
              </div>
              <div
                v-else-if="historyLoadingId === s.session_id && !historyById[s.session_id]"
                class="text-xs text-muted"
              >
                Loading session history...
              </div>
              <template v-else-if="historyById[s.session_id]">
                <div
                  v-if="historyById[s.session_id]?.truncated"
                  class="console-truncated"
                  data-testid="session-history-truncated"
                >
                  Older entries truncated ({{ historyById[s.session_id]?.entries.length }} of
                  {{ historyById[s.session_id]?.total_entries }} entries shown)
                </div>

                <div
                  v-if="historyById[s.session_id]?.entries.length === 0"
                  class="text-xs text-muted"
                >
                  Session transcript is empty.
                </div>

                <div v-else class="session-entries">
                  <template
                    v-for="(entry, idx) in historyById[s.session_id]?.entries"
                    :key="idx"
                  >
                    <div v-if="entry.kind === 'meta'" class="session-meta-entry text-xs text-muted">
                      <span class="badge-subtle mono">{{ entry.backend }}</span>
                      <span v-if="entry.agent_name">{{ entry.agent_name }}</span>
                      <span v-if="entry.model" class="mono">{{ entry.model }}</span>
                      <span>started {{ formatTimestamp(entry.created_at_secs) }}</span>
                    </div>

                    <div
                      v-else-if="entry.kind === 'turn'"
                      class="session-turn-block"
                      :class="entry.role === 'user' ? 'session-turn-user' : 'session-turn-assistant'"
                    >
                      <div class="session-turn-head">
                        <span class="badge-subtle mono">{{ entry.role }}</span>
                        <span class="text-xs text-muted">{{ formatTimestamp(entry.ts_secs) }}</span>
                      </div>
                      <div class="session-turn-text">{{ entry.text }}</div>
                    </div>

                    <div
                      v-else-if="entry.kind === 'tool'"
                      class="session-tool-chip"
                      :class="{ 'session-tool-error': entry.is_error }"
                      :title="formatTimestamp(entry.ts_secs)"
                    >
                      <span class="mono session-tool-name">{{ entry.name }}</span>
                      <span v-if="entry.summary" class="session-tool-summary">
                        {{ entry.summary }}
                      </span>
                    </div>

                    <div
                      v-else-if="entry.kind === 'subagent'"
                      class="session-tool-chip"
                      :title="formatTimestamp(entry.ts_secs)"
                    >
                      <span class="badge-subtle mono">subagent</span>
                      <span class="mono">{{ entry.backend }}</span>
                      <span v-if="entry.model" class="mono text-muted">{{ entry.model }}</span>
                      <span class="badge-subtle">{{ entry.status }}</span>
                      <span class="mono text-xs text-muted">{{ entry.session_id }}</span>
                      <span v-if="entry.task_summary">{{ entry.task_summary }}</span>
                    </div>
                  </template>
                </div>
              </template>
            </div>
          </article>
        </div>
      </template>
    </div>
  </aside>
</template>
