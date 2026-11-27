<script setup lang="ts">
import StatusPill from '@/components/StatusPill.vue';
import { formatBytes, formatDurationMs, formatJson, formatTimestamp } from '@/lib/format';
import type { TaskRecord } from '@/types/api';

defineProps<{
  task: TaskRecord;
  canOperate: boolean;
  rerunning: boolean;
}>();

const emit = defineEmits<{
  openParent: [parentId: string];
  viewOutput: [task: TaskRecord];
  rerun: [task: TaskRecord];
}>();
</script>

<template>
  <div class="tasks-detail-panel">
    <div class="tasks-detail-meta">
      <span><strong>ID:</strong> <span class="mono">{{ task.id }}</span></span>
      <span><strong>Started:</strong> {{ formatTimestamp(task.started_ms) }}</span>
      <span v-if="task.finished_ms !== null">
        <strong>Finished:</strong> {{ formatTimestamp(task.finished_ms) }}
      </span>
      <span v-if="task.stop_reason">
        <strong>Stop reason:</strong> <span class="mono">{{ task.stop_reason }}</span>
      </span>
      <span v-if="task.output_bytes > 0">
        <strong>Output:</strong> {{ formatBytes(task.output_bytes) }}
        <span v-if="task.output_truncated" class="badge-amber">truncated</span>
      </span>
      <span v-if="task.rerun_of">
        <strong>Rerun of:</strong>
        <button
          type="button"
          class="tasks-rerun-link"
          @click.stop="emit('openParent', task.rerun_of)"
        >
          {{ task.rerun_of }}
        </button>
      </span>
    </div>

    <div v-if="task.error" class="alert-error mono text-xs">
      {{ task.error }}
    </div>

    <div class="tasks-detail-grid">
      <div class="tasks-detail-block">
        <span class="field-label">Text</span>
        <pre class="tasks-detail-pre" :class="{ mono: task.kind === 'exec' }">{{ task.text || '—' }}</pre>
      </div>
      <div class="tasks-detail-block">
        <span class="field-label">Params</span>
        <pre class="tasks-detail-pre mono text-xs">{{ formatJson(task.params) }}</pre>
      </div>
    </div>

    <div class="tasks-detail-block">
      <span class="field-label">Per-worker results ({{ task.results.length }})</span>
      <div v-if="task.results.length === 0" class="text-xs text-muted">
        No per-worker results recorded.
      </div>
      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>Worker</th>
              <th>Status</th>
              <th>Exit</th>
              <th>Duration</th>
              <th>Summary</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="res in task.results" :key="res.worker">
              <td class="mono text-xs">{{ res.worker }}</td>
              <td><StatusPill :status="res.status" /></td>
              <td class="mono text-xs">
                {{ res.exit_code !== null ? res.exit_code : '—' }}
              </td>
              <td class="mono text-xs">
                {{ res.duration_ms !== null ? formatDurationMs(res.duration_ms) : '—' }}
              </td>
              <td>
                <pre class="tasks-result-summary mono text-xs">{{ res.summary || '—' }}</pre>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div v-if="canOperate" class="tasks-detail-actions">
      <button
        v-if="task.output_bytes > 0"
        type="button"
        class="btn btn-secondary btn-sm"
        @click.stop="emit('viewOutput', task)"
      >
        View output
      </button>
      <button
        type="button"
        class="btn btn-primary btn-sm"
        :disabled="task.status === 'running' || rerunning"
        @click.stop="emit('rerun', task)"
      >
        {{ rerunning ? 'Re-running...' : 'Re-run' }}
      </button>
    </div>
  </div>
</template>
