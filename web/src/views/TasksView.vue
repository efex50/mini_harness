<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import StatusPill from '@/components/StatusPill.vue';
import TaskDetailPanel from '@/components/TaskDetailPanel.vue';
import { ApiError, fetchTask, fetchTaskOutput, fetchTasks, rerunTask } from '@/api/http';
import { formatBytes, formatDurationMs, formatRelativeTime, formatTimestamp } from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { TaskKind, TaskRecord, TaskStatus } from '@/types/api';

const PAGE_SIZE = 50;
const AUTO_REFRESH_MS = 5000;

const session = useSessionStore();
const toasts = useToastsStore();

const tasks = ref<TaskRecord[]>([]);
const loading = ref(false);
const hasMore = ref(false);
const expanded = ref<Set<string>>(new Set());
const rerunningIds = ref<Set<string>>(new Set());

const kindFilter = ref<TaskKind | ''>('');
const statusFilter = ref<TaskStatus | ''>('');
const workerFilter = ref('');
const query = ref('');

// Output viewer modal state
const outputTask = ref<TaskRecord | null>(null);
const outputText = ref('');
const outputLoading = ref(false);
const outputError = ref('');
const outputPreEl = ref<HTMLPreElement | null>(null);

let autoRefreshTimer: number | null = null;

const hasRunning = computed(() => tasks.value.some((t) => t.status === 'running'));

function kindBadgeClass(kind: TaskKind): string {
  if (kind === 'prompt') return 'badge-indigo';
  if (kind === 'exec') return 'badge-emerald';
  return 'badge-amber';
}

function actorPrimary(task: TaskRecord): string {
  return task.actor.token_name || task.actor.token_id || task.actor.channel || '—';
}

function actorSecondary(task: TaskRecord): string {
  const parts: string[] = [];
  if (task.actor.channel) parts.push(task.actor.channel);
  if (task.actor.peer) parts.push(task.actor.peer);
  return parts.join(' · ');
}

function workerCountLabel(count: number): string {
  return `${count} ${count === 1 ? 'worker' : 'workers'}`;
}

function durationLabel(task: TaskRecord): string {
  if (task.duration_ms !== null) return formatDurationMs(task.duration_ms);
  return task.status === 'running' ? 'Running...' : '—';
}

function syncOutputPre(): void {
  if (outputPreEl.value) {
    outputPreEl.value.textContent = outputText.value;
  }
}

watch([outputPreEl, outputText], () => {
  syncOutputPre();
});

async function load(more: boolean, silent = false): Promise<void> {
  if (loading.value) return;
  loading.value = true;
  try {
    const before =
      more && tasks.value.length > 0 ? tasks.value[tasks.value.length - 1].started_ms : undefined;
    const limit = more ? PAGE_SIZE : Math.max(PAGE_SIZE, tasks.value.length || PAGE_SIZE);
    const res = await fetchTasks({
      kind: kindFilter.value,
      status: statusFilter.value,
      worker: workerFilter.value.trim(),
      q: query.value.trim(),
      before,
      limit,
    });
    if (more) {
      const seen = new Set(tasks.value.map((t) => t.id));
      const appended = res.tasks.filter((t) => !seen.has(t.id));
      tasks.value = [...tasks.value, ...appended];
      hasMore.value = res.tasks.length >= PAGE_SIZE;
    } else {
      tasks.value = res.tasks;
      hasMore.value = res.tasks.length >= limit;
    }
  } catch (err) {
    if (!silent) {
      const msg = err instanceof Error ? err.message : String(err);
      toasts.pushToast('Tasks load failed', msg, 'error');
    }
  } finally {
    loading.value = false;
  }
}

function applyFilters(): void {
  tasks.value = [];
  void load(false);
}

function toggleExpand(id: string): void {
  const next = new Set(expanded.value);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  expanded.value = next;
}

async function openRerunParent(parentId: string): Promise<void> {
  const existing = tasks.value.find((t) => t.id === parentId);
  if (!existing) {
    try {
      const res = await fetchTask(parentId);
      tasks.value = [res.task, ...tasks.value];
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      toasts.pushToast('Task not found', msg, 'error');
      return;
    }
  }
  const next = new Set(expanded.value);
  next.add(parentId);
  expanded.value = next;
  await nextTick();
  const matches = document.querySelectorAll<HTMLElement>(`[data-task-id="${CSS.escape(parentId)}"]`);
  const visible = Array.from(matches).find((el) => el.offsetParent !== null) ?? matches[0];
  visible?.scrollIntoView({ behavior: 'smooth', block: 'center' });
}

async function openOutput(task: TaskRecord): Promise<void> {
  if (!session.canOperate) return;
  outputTask.value = task;
  outputText.value = '';
  outputError.value = '';
  outputLoading.value = true;
  try {
    const text = await fetchTaskOutput(task.id);
    if (outputTask.value?.id !== task.id) return;
    outputText.value = text;
    outputLoading.value = false;
    await nextTick();
    syncOutputPre();
  } catch (err) {
    if (outputTask.value?.id !== task.id) return;
    outputError.value = err instanceof Error ? err.message : 'Failed to load task output';
    outputLoading.value = false;
  }
}

function closeOutput(): void {
  outputTask.value = null;
  outputText.value = '';
  outputError.value = '';
  outputLoading.value = false;
}

function downloadOutput(): void {
  if (!outputTask.value || outputLoading.value || outputError.value) return;
  const blob = new Blob([outputText.value], { type: 'text/plain;charset=utf-8' });
  const url = URL.createObjectURL(blob);
  const link = document.createElement('a');
  link.href = url;
  link.download = `${outputTask.value.id}.log`;
  document.body.appendChild(link);
  link.click();
  document.body.removeChild(link);
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}

async function handleRerun(task: TaskRecord): Promise<void> {
  if (!session.canOperate || task.status === 'running' || rerunningIds.value.has(task.id)) return;
  const targetLabel = task.selector ? `${task.kind} on ${task.selector}` : task.kind;
  const ok = window.confirm(`Re-run ${targetLabel} (${task.id})?`);
  if (!ok) return;

  rerunningIds.value = new Set(rerunningIds.value).add(task.id);
  try {
    const res = await rerunTask(task.id);
    const newId = res.task_id ?? res.exec_id ?? '';
    toasts.pushToast(
      'Task re-run started',
      newId ? `New ${res.kind} ID: ${newId}` : `Started ${res.kind} re-run`,
      'success'
    );
    await load(false, true);
  } catch (err) {
    const msg =
      err instanceof ApiError
        ? err.message
        : err instanceof Error
          ? err.message
          : 'Failed to re-run task';
    toasts.pushToast('Re-run failed', msg, 'error');
  } finally {
    const next = new Set(rerunningIds.value);
    next.delete(task.id);
    rerunningIds.value = next;
  }
}

function stopAutoRefresh(): void {
  if (autoRefreshTimer !== null) {
    window.clearInterval(autoRefreshTimer);
    autoRefreshTimer = null;
  }
}

function syncAutoRefresh(running: boolean): void {
  if (running) {
    if (autoRefreshTimer === null) {
      autoRefreshTimer = window.setInterval(() => {
        if (!loading.value) {
          void load(false, true);
        }
      }, AUTO_REFRESH_MS);
    }
  } else {
    stopAutoRefresh();
  }
}

function handleKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape' && outputTask.value) {
    closeOutput();
  }
}

watch(hasRunning, (running) => {
  syncAutoRefresh(running);
});

onMounted(() => {
  window.addEventListener('keydown', handleKeydown);
  void load(false);
});

onBeforeUnmount(() => {
  window.removeEventListener('keydown', handleKeydown);
  stopAutoRefresh();
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Tasks</h1>
        <p class="page-subtitle">
          Fleet prompt, exec, and tool invocation history.
        </p>
        <p v-if="!session.canOperate" class="perm-note">
          Read-only: viewing full output and re-running tasks require operator.
        </p>
      </div>
      <div class="page-actions">
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="loading"
          @click="load(false)"
        >
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <form class="toolbar-row tasks-filters" @submit.prevent="applyFilters">
      <select
        v-model="kindFilter"
        class="select select-sm"
        aria-label="Filter by kind"
        @change="applyFilters"
      >
        <option value="">All kinds</option>
        <option value="prompt">prompt</option>
        <option value="exec">exec</option>
        <option value="tool">tool</option>
      </select>

      <select
        v-model="statusFilter"
        class="select select-sm"
        aria-label="Filter by status"
        @change="applyFilters"
      >
        <option value="">All statuses</option>
        <option value="running">running</option>
        <option value="ok">ok</option>
        <option value="failed">failed</option>
        <option value="partial">partial</option>
        <option value="cancelled">cancelled</option>
        <option value="timeout">timeout</option>
        <option value="error">error</option>
        <option value="aborted">aborted</option>
      </select>

      <input
        v-model="workerFilter"
        type="search"
        class="input tasks-filter-input"
        placeholder="Worker ID..."
        aria-label="Filter by worker"
      />

      <input
        v-model="query"
        type="search"
        class="input input-search"
        placeholder="Search command, prompt, actor..."
        aria-label="Search tasks"
      />

      <button type="submit" class="btn btn-secondary btn-sm" :disabled="loading">Apply</button>
    </form>

    <section class="card">
      <div v-if="tasks.length === 0" class="empty-state">
        {{ loading ? 'Loading...' : 'No tasks match the current filter.' }}
      </div>

      <template v-else>
        <!-- Desktop Table -->
        <div class="table-wrap tasks-desktop-table">
          <table class="data-table">
            <thead>
              <tr>
                <th>Started</th>
                <th>Kind</th>
                <th>Status</th>
                <th>Target</th>
                <th>Text</th>
                <th>Actor</th>
                <th>Duration</th>
                <th>Exit</th>
              </tr>
            </thead>
            <tbody>
              <template v-for="task in tasks" :key="task.id">
                <tr
                  class="tasks-row"
                  :class="{ 'tasks-row-expanded': expanded.has(task.id) }"
                  :data-task-id="task.id"
                  tabindex="0"
                  :aria-expanded="expanded.has(task.id)"
                  @click="toggleExpand(task.id)"
                  @keydown.enter.prevent="toggleExpand(task.id)"
                  @keydown.space.prevent="toggleExpand(task.id)"
                >
                  <td class="text-sm" :title="formatTimestamp(task.started_ms)">
                    <div>{{ formatRelativeTime(task.started_ms) }}</div>
                    <div class="cell-sub mono">{{ task.id }}</div>
                  </td>
                  <td>
                    <span class="badge-subtle" :class="kindBadgeClass(task.kind)">
                      {{ task.kind }}
                    </span>
                  </td>
                  <td>
                    <StatusPill :status="task.status" />
                  </td>
                  <td>
                    <div class="cell-primary mono text-xs">{{ task.selector || '—' }}</div>
                    <div class="cell-sub">{{ workerCountLabel(task.workers.length) }}</div>
                  </td>
                  <td>
                    <div
                      class="tasks-text-cell text-sm"
                      :class="{ mono: task.kind === 'exec' }"
                      :title="task.text"
                    >
                      {{ task.text || '—' }}
                    </div>
                  </td>
                  <td>
                    <div class="cell-primary text-sm">{{ actorPrimary(task) }}</div>
                    <div v-if="actorSecondary(task)" class="cell-sub mono">
                      {{ actorSecondary(task) }}
                    </div>
                  </td>
                  <td class="mono text-sm">{{ durationLabel(task) }}</td>
                  <td class="mono text-sm">
                    {{ task.exit_code !== null ? task.exit_code : '—' }}
                  </td>
                </tr>

                <tr v-if="expanded.has(task.id)">
                  <td colspan="8" class="tasks-detail-cell">
                    <TaskDetailPanel
                      :task="task"
                      :can-operate="session.canOperate"
                      :rerunning="rerunningIds.has(task.id)"
                      @open-parent="openRerunParent"
                      @view-output="openOutput"
                      @rerun="handleRerun"
                    />
                  </td>
                </tr>
              </template>
            </tbody>
          </table>
        </div>

        <!-- Mobile Cards -->
        <div class="tasks-mobile-cards">
          <div v-for="task in tasks" :key="task.id" class="task-mobile-card" :data-task-id="task.id">
            <div
              class="task-mobile-summary"
              role="button"
              tabindex="0"
              :aria-expanded="expanded.has(task.id)"
              @click="toggleExpand(task.id)"
              @keydown.enter.prevent="toggleExpand(task.id)"
              @keydown.space.prevent="toggleExpand(task.id)"
            >
              <div class="task-mobile-top">
                <div class="task-mobile-badges">
                  <span class="badge-subtle" :class="kindBadgeClass(task.kind)">
                    {{ task.kind }}
                  </span>
                  <StatusPill :status="task.status" />
                </div>
                <span class="text-xs text-muted" :title="formatTimestamp(task.started_ms)">
                  {{ formatRelativeTime(task.started_ms) }}
                </span>
              </div>

              <div class="task-mobile-text" :class="{ mono: task.kind === 'exec' }">
                {{ task.text || '—' }}
              </div>

              <div class="task-mobile-meta">
                <span class="mono">{{ task.selector || '—' }} ({{ workerCountLabel(task.workers.length) }})</span>
                <span>{{ actorPrimary(task) }} ({{ task.actor.channel }})</span>
                <span class="mono">{{ durationLabel(task) }}</span>
                <span v-if="task.exit_code !== null" class="mono">exit {{ task.exit_code }}</span>
              </div>
            </div>

            <div v-if="expanded.has(task.id)" class="task-mobile-detail">
              <TaskDetailPanel
                :task="task"
                :can-operate="session.canOperate"
                :rerunning="rerunningIds.has(task.id)"
                @open-parent="openRerunParent"
                @view-output="openOutput"
                @rerun="handleRerun"
              />
            </div>
          </div>
        </div>
      </template>

      <div v-if="hasMore" class="toolbar-row tasks-paging-row">
        <button type="button" class="btn btn-secondary btn-sm" :disabled="loading" @click="load(true)">
          {{ loading ? 'Loading...' : 'Load older' }}
        </button>
      </div>
    </section>

    <!-- Full Output Modal -->
    <div v-if="outputTask" class="task-modal-backdrop" @click.self="closeOutput">
      <div
        class="task-modal"
        role="dialog"
        aria-modal="true"
        :aria-label="`Task output for ${outputTask.id}`"
      >
        <header class="task-modal-head">
          <div class="task-modal-title-group">
            <h2 class="task-modal-title mono">{{ outputTask.id }}</h2>
            <span class="badge-subtle" :class="kindBadgeClass(outputTask.kind)">
              {{ outputTask.kind }}
            </span>
            <span class="text-xs text-muted">{{ formatBytes(outputTask.output_bytes) }}</span>
            <span v-if="outputTask.output_truncated" class="badge-amber">truncated</span>
          </div>
          <div class="task-modal-actions">
            <button
              type="button"
              class="btn btn-secondary btn-xs"
              :disabled="outputLoading || Boolean(outputError)"
              @click="downloadOutput"
            >
              Download
            </button>
            <button type="button" class="btn btn-ghost btn-xs" @click="closeOutput">Close</button>
          </div>
        </header>
        <div class="task-modal-body">
          <div v-if="outputLoading" class="empty-state-sm">Loading output...</div>
          <div v-else-if="outputError" class="alert-error">{{ outputError }}</div>
          <pre v-else ref="outputPreEl" class="task-output-pre"></pre>
        </div>
      </div>
    </div>
  </div>
</template>