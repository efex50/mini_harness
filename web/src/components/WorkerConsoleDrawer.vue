<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { ApiError, resolveApproval } from '@/api/http';
import StatusPill from '@/components/StatusPill.vue';
import ChatMessage from '@/components/chat/ChatMessage.vue';
import ThinkingIndicator from '@/components/chat/ThinkingIndicator.vue';
import { formatDurationMs, formatTimestamp } from '@/lib/format';
import { useToastsStore } from '@/stores/toasts';
import { useWorkerConsoleStore } from '@/stores/workerConsole';
import type { ConsolePromptEntry, WorkerInventoryView } from '@/types/api';

const props = defineProps<{
  worker: WorkerInventoryView | null;
}>();

const emit = defineEmits<{
  close: [];
}>();

const consoleStore = useWorkerConsoleStore();
const toasts = useToastsStore();

const activeTab = computed<'exec' | 'prompt'>({
  get: () => consoleStore.activeTab,
  set: (tab) => {
    consoleStore.activeTab = tab;
  },
});
const execCommand = ref('');
const execCwd = ref('');
const promptText = ref('');

const streamEl = ref<HTMLElement | null>(null);
const stickToBottom = ref(true);

const workerOnline = computed(() => props.worker?.online ?? true);
const allowOutsideWorkspace = computed(() => Boolean(props.worker?.allow_outside_workspace));

function handleScroll(): void {
  const el = streamEl.value;
  if (!el) return;
  const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
  stickToBottom.value = distanceFromBottom < 48;
}

async function scrollToBottom(force = false): Promise<void> {
  await nextTick();
  const el = streamEl.value;
  if (!el) return;
  if (force || stickToBottom.value) {
    el.scrollTop = el.scrollHeight;
  }
}

function handleKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape') {
    emit('close');
  }
}

onMounted(() => {
  window.addEventListener('keydown', handleKeydown);
  void scrollToBottom(true);
});

onBeforeUnmount(() => {
  window.removeEventListener('keydown', handleKeydown);
});

watch(
  () => consoleStore.workerId,
  () => {
    stickToBottom.value = true;
    void scrollToBottom(true);
  }
);

watch(activeTab, () => {
  stickToBottom.value = true;
  void scrollToBottom(true);
});

watch(
  () => consoleStore.revision,
  () => {
    void scrollToBottom(false);
  }
);

async function submitExec(): Promise<void> {
  const cmd = execCommand.value.trim();
  if (!cmd || consoleStore.submittingExec || !workerOnline.value) return;
  execCommand.value = '';
  stickToBottom.value = true;
  try {
    await consoleStore.runExec(cmd, execCwd.value);
    await scrollToBottom(true);
  } catch {
    execCommand.value = cmd;
  }
}

async function submitPrompt(): Promise<void> {
  const text = promptText.value.trim();
  if (!text || consoleStore.submittingPrompt || !workerOnline.value) return;
  promptText.value = '';
  stickToBottom.value = true;
  try {
    await consoleStore.sendPrompt(text);
    await scrollToBottom(true);
  } catch {
    promptText.value = text;
  }
}

function handlePromptKeydown(event: KeyboardEvent): void {
  if (event.key === 'Enter' && !event.shiftKey) {
    event.preventDefault();
    void submitPrompt();
  }
}

function jumpToBottom(): void {
  stickToBottom.value = true;
  void scrollToBottom(true);
}

function hasPendingApproval(entry: ConsolePromptEntry): boolean {
  return entry.assistantMessage.parts.some(
    (part) => part.kind === 'approval_request' && !part.resolved
  );
}

async function handleApprove(reqId: string, allow: boolean): Promise<void> {
  try {
    await resolveApproval(reqId, allow);
    consoleStore.markApprovalResolved(reqId, allow);
  } catch (err) {
    if (err instanceof ApiError && err.status === 404) {
      toasts.pushToast('Approval unavailable', 'approval expired or already resolved', 'warning');
      consoleStore.markApprovalResolved(reqId, false, 'expired or already resolved');
    } else {
      const msg = err instanceof Error ? err.message : 'Could not submit decision';
      toasts.pushToast('Approval failed', msg, 'error');
    }
  }
}
</script>

<template>
  <div class="console-backdrop" @click="emit('close')"></div>
  <aside
    class="console-drawer"
    role="dialog"
    aria-modal="true"
    :aria-label="`Worker console for ${consoleStore.workerId}`"
  >
    <header class="console-header">
      <div class="console-title-row">
        <div class="console-title-group">
          <h2 class="console-title mono">{{ consoleStore.workerId }}</h2>
          <StatusPill
            v-if="worker"
            :status="worker.status"
          />
          <span class="badge-subtle">
            <span
              class="stream-dot"
              :class="consoleStore.sseConnected ? 'dot-live' : 'dot-off'"
            ></span>
            {{ consoleStore.sseConnected ? 'Live' : 'Reconnecting' }}
          </span>
          <span
            v-if="allowOutsideWorkspace"
            class="badge-amber"
            title="Worker was started with --allow-outside-workspace and can read/write outside its workspace"
            data-testid="outside-workspace-warning"
          >
            allow_outside_workspace
          </span>
        </div>

        <div class="console-header-actions">
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            :disabled="consoleStore.entries.length === 0"
            @click="consoleStore.clearEntries()"
          >
            Clear
          </button>
          <button
            type="button"
            class="btn btn-secondary btn-xs"
            @click="emit('close')"
          >
            Close
          </button>
        </div>
      </div>

      <div class="console-subbar">
        <div class="filter-tabs" role="tablist" aria-label="Console mode">
          <button
            type="button"
            role="tab"
            :aria-selected="activeTab === 'exec'"
            class="tab-btn console-tab-btn"
            :class="{ 'tab-btn-active': activeTab === 'exec' }"
            @click="activeTab = 'exec'"
          >
            <span>Exec</span>
            <span v-if="consoleStore.activeExec" class="pulse-dot" aria-label="Running"></span>
          </button>
          <button
            type="button"
            role="tab"
            :aria-selected="activeTab === 'prompt'"
            class="tab-btn console-tab-btn"
            :class="{ 'tab-btn-active': activeTab === 'prompt' }"
            @click="activeTab = 'prompt'"
          >
            <span>Prompt</span>
            <span v-if="consoleStore.activeTask" class="pulse-dot" aria-label="Running"></span>
          </button>
        </div>

        <span v-if="worker?.cwd" class="text-xs text-muted mono console-cwd-hint" :title="worker.cwd">
          cwd: {{ worker.cwd }}
        </span>
      </div>

      <div v-if="!workerOnline" class="alert-error console-offline-alert">
        Worker is currently offline. Commands and prompts cannot be sent until it reconnects.
      </div>
    </header>

    <div ref="streamEl" class="console-body" @scroll="handleScroll">
      <template v-if="activeTab === 'exec'">
        <div v-if="consoleStore.execEntries.length === 0" class="empty-state">
          Run a shell command on <span class="mono">{{ consoleStore.workerId }}</span> below.
        </div>

        <div v-else class="console-entries">
          <template v-for="entry in consoleStore.execEntries" :key="entry.uid">
            <div v-if="entry.kind === 'gap'" class="console-stream-gap">
              [… {{ entry.dropped }} events dropped …]
            </div>

            <article v-else-if="entry.kind === 'exec'" class="console-exec-card">
              <div class="console-exec-head">
                <div class="console-exec-cmd-wrap">
                  <span class="console-prompt-sig mono">$</span>
                  <code class="console-exec-cmd mono">{{ entry.command }}</code>
                  <span v-if="entry.cwd" class="tag-chip mono">{{ entry.cwd }}</span>
                </div>
                <div class="console-exec-meta">
                  <StatusPill :status="entry.status" />
                  <span
                    v-if="entry.exitCode !== null"
                    class="badge-subtle mono"
                    :class="entry.exitCode === 0 ? 'badge-emerald' : 'badge-rose'"
                  >
                    exit {{ entry.exitCode }}
                  </span>
                  <span v-if="entry.durationMs !== null" class="text-xs text-muted mono">
                    {{ formatDurationMs(entry.durationMs) }}
                  </span>
                  <button
                    v-if="entry.running"
                    type="button"
                    class="btn btn-amber btn-xs"
                    :disabled="consoleStore.cancelling"
                    @click="consoleStore.cancel({ exec_id: entry.execId })"
                  >
                    Cancel
                  </button>
                </div>
              </div>

              <div class="console-exec-sub text-xs text-muted">
                <span>{{ formatTimestamp(entry.tsMs) }}</span>
                <span v-if="entry.actor"> · by {{ entry.actor }}</span>
                <span v-if="!entry.streamed"> · buffered</span>
                <span v-if="entry.droppedBytes > 0"> · {{ entry.droppedBytes }}B dropped</span>
              </div>

              <div v-if="entry.truncated" class="console-truncated">
                [… older output truncated (1 MiB cap) …]
              </div>

              <pre
                v-if="entry.segments.length > 0"
                class="console-pre"
              ><template v-for="(seg, idx) in entry.segments" :key="idx"><span v-if="seg.stream === 'stderr'" class="console-stderr">{{ seg.text }}</span><span v-else-if="seg.stream === 'gap'" class="console-gap">{{ seg.text }}</span><template v-else>{{ seg.text }}</template></template></pre>

              <div v-else-if="entry.running" class="console-waiting text-xs text-muted">
                Waiting for output...
              </div>

              <div v-if="entry.error" class="notice-chip notice-error">
                {{ entry.error }}
              </div>
            </article>
          </template>
        </div>
      </template>

      <template v-else>
        <div v-if="consoleStore.promptEntries.length === 0" class="empty-state">
          Send an agent prompt to <span class="mono">{{ consoleStore.workerId }}</span> below.
        </div>

        <div v-else class="console-entries">
          <template v-for="entry in consoleStore.promptEntries" :key="entry.uid">
            <div v-if="entry.kind === 'gap'" class="console-stream-gap">
              [… {{ entry.dropped }} events dropped …]
            </div>

            <div v-else-if="entry.kind === 'prompt'" class="console-prompt-turn">
              <ChatMessage
                v-if="entry.userMessage.parts.length > 0"
                :message="entry.userMessage"
                :role-label="entry.actor || 'Operator'"
              />

              <ChatMessage
                v-if="entry.assistantMessage.parts.length > 0 || entry.running"
                :message="entry.assistantMessage"
                :role-label="`Worker · ${consoleStore.workerId}`"
                @approve="handleApprove"
              />

              <div v-if="entry.running" class="console-prompt-running">
                <ThinkingIndicator
                  :started-at="entry.tsMs"
                  :activity="hasPendingApproval(entry) ? 'Awaiting approval…' : 'Running on worker...'"
                />
                <button
                  type="button"
                  class="btn btn-amber btn-sm"
                  :disabled="consoleStore.cancelling"
                  @click="consoleStore.cancel({ task_id: entry.taskId })"
                >
                  Cancel
                </button>
              </div>

              <div v-else class="console-prompt-footer text-xs text-muted">
                <StatusPill
                  :status="entry.error ? 'error' : 'completed'"
                  :label="entry.stopReason || (entry.error ? 'error' : 'done')"
                />
                <span v-if="entry.durationMs !== null" class="mono">
                  {{ formatDurationMs(entry.durationMs) }}
                </span>
                <span v-if="entry.backend" class="mono">
                  {{ entry.backend }}<template v-if="entry.model">/{{ entry.model }}</template>
                </span>
                <span v-if="entry.droppedEvents > 0">
                  {{ entry.droppedEvents }} events dropped
                </span>
              </div>
            </div>
          </template>
        </div>
      </template>

      <button
        v-if="!stickToBottom"
        type="button"
        class="btn btn-secondary btn-xs jump-bottom-btn"
        @click="jumpToBottom()"
      >
        Jump to bottom
      </button>
    </div>

    <footer class="console-footer">
      <form
        v-if="activeTab === 'exec'"
        class="console-exec-form"
        @submit.prevent="submitExec()"
      >
        <div class="console-exec-inputs">
          <input
            v-model="execCommand"
            type="text"
            class="input mono console-cmd-input"
            placeholder="Command to run (Enter to execute)..."
            :disabled="!workerOnline || consoleStore.submittingExec"
          />
          <input
            v-model="execCwd"
            type="text"
            class="input mono console-cwd-input"
            :placeholder="worker?.cwd ? `cwd (${worker.cwd})` : 'cwd (optional)'"
            :disabled="!workerOnline || consoleStore.submittingExec"
          />
        </div>
        <div class="console-form-actions">
          <button
            v-if="consoleStore.activeExec"
            type="button"
            class="btn btn-amber btn-sm"
            :disabled="consoleStore.cancelling"
            @click="consoleStore.cancel({ exec_id: consoleStore.activeExec.execId })"
          >
            Cancel
          </button>
          <button
            type="submit"
            class="btn btn-primary btn-sm"
            :disabled="!workerOnline || consoleStore.submittingExec || !execCommand.trim()"
          >
            {{ consoleStore.submittingExec ? 'Running...' : 'Run' }}
          </button>
        </div>
      </form>

      <form
        v-else
        class="console-prompt-form"
        @submit.prevent="submitPrompt()"
      >
        <textarea
          v-model="promptText"
          class="composer-textarea"
          rows="2"
          placeholder="Prompt the worker agent... (Enter to send, Shift+Enter for newline)"
          :disabled="!workerOnline || consoleStore.submittingPrompt"
          @keydown="handlePromptKeydown"
        ></textarea>
        <div class="console-form-actions">
          <button
            v-if="consoleStore.activeTask"
            type="button"
            class="btn btn-amber btn-sm"
            :disabled="consoleStore.cancelling"
            @click="consoleStore.cancel({ task_id: consoleStore.activeTask.taskId })"
          >
            Cancel
          </button>
          <button
            type="submit"
            class="btn btn-primary btn-sm"
            :disabled="!workerOnline || consoleStore.submittingPrompt || !promptText.trim()"
          >
            {{ consoleStore.submittingPrompt ? 'Sending...' : 'Send' }}
          </button>
        </div>
      </form>
    </footer>
  </aside>
</template>
