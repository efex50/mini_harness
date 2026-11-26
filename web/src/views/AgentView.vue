<script setup lang="ts">
import { nextTick, onMounted, ref, watch } from 'vue';
import ChatMessage from '@/components/chat/ChatMessage.vue';
import ThinkingIndicator from '@/components/chat/ThinkingIndicator.vue';
import { useAgentStore } from '@/stores/agent';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';

const agent = useAgentStore();
const session = useSessionStore();
const toasts = useToastsStore();

const promptText = ref('');
const messagesEl = ref<HTMLElement | null>(null);
const stickToBottom = ref(true);

const quickPrompts = [
  'Summarize all currently connected workers, clients, and active tokens.',
  'Create a new worker token named worker-node-1 and show me its secret.',
  'Check ACP capacity and inspect any unhealthy or idle connections.',
];

function handleScroll(): void {
  const el = messagesEl.value;
  if (!el) return;
  const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
  stickToBottom.value = distanceFromBottom < 80;
}

async function scrollToBottom(force = false): Promise<void> {
  await nextTick();
  const el = messagesEl.value;
  if (!el) return;
  if (force || stickToBottom.value) {
    el.scrollTop = el.scrollHeight;
  }
}

onMounted(() => {
  void agent.loadConfig();
  void scrollToBottom(true);
});

watch(
  () => [
    agent.messages.length,
    agent.messages[agent.messages.length - 1]?.parts.length ?? 0,
    agent.busy,
    agent.activity,
  ],
  () => {
    void scrollToBottom(false);
  }
);

watch(
  () => {
    const last = agent.messages[agent.messages.length - 1];
    const lastPart = last?.parts[last.parts.length - 1];
    return lastPart && 'text' in lastPart ? lastPart.text.length : 0;
  },
  () => {
    void scrollToBottom(false);
  }
);

async function submitPrompt(overrideText?: string): Promise<void> {
  const text = (overrideText ?? promptText.value).trim();
  if (!session.canOperate || !text || agent.busy || agent.sending) return;

  if (!overrideText) {
    promptText.value = '';
  }
  stickToBottom.value = true;

  try {
    await agent.sendPrompt(text);
    await scrollToBottom(true);
  } catch (err) {
    if (!overrideText) {
      promptText.value = text;
    }
    const msg = err instanceof Error ? err.message : 'Failed to send prompt';
    toasts.pushToast('Prompt failed', msg, 'error');
  }
}

function handleComposerKeydown(event: KeyboardEvent): void {
  if (event.key === 'Enter' && !event.shiftKey) {
    event.preventDefault();
    void submitPrompt();
  }
}
</script>

<template>
  <div class="agent-page">
    <header class="agent-toolbar">
      <div class="agent-toolbar-left">
        <h1 class="agent-title">Server Main Agent</h1>
        <span class="badge-subtle">
          <span class="stream-dot" :class="agent.sseConnected ? 'dot-live' : 'dot-off'"></span>
          {{ agent.sseConnected ? 'Live' : 'Reconnecting' }}
        </span>
      </div>

      <div class="agent-controls">
        <label class="control-pair">
          <span class="control-label">Backend</span>
          <select
            v-model="agent.selectedBackend"
            class="select select-sm"
            :disabled="agent.busy"
          >
            <option
              v-for="b in agent.backends"
              :key="b.id"
              :value="b.id"
            >
              {{ b.display_name }}
            </option>
          </select>
        </label>

        <label class="control-pair">
          <span class="control-label">Model</span>
          <select
            v-model="agent.selectedModel"
            class="select select-sm"
            :disabled="agent.busy"
          >
            <option value="">Default</option>
            <option
              v-for="m in agent.modelOptions"
              :key="m.id"
              :value="m.id"
            >
              {{ m.name }}
            </option>
          </select>
        </label>

        <label class="control-pair">
          <span class="control-label">Reasoning</span>
          <select
            v-model="agent.selectedReasoning"
            class="select select-sm"
            :disabled="agent.busy || agent.reasoningLevels.length === 0"
          >
            <option v-if="agent.reasoningLevels.length === 0" value="">
              Not supported
            </option>
            <option
              v-for="lvl in agent.reasoningLevels"
              :key="lvl"
              :value="lvl"
            >
              {{ lvl }}
            </option>
          </select>
        </label>

        <button
          v-if="agent.busy && session.canOperate"
          type="button"
          class="btn btn-amber btn-sm"
          @click="agent.cancel()"
        >
          Cancel
        </button>

        <button
          v-if="session.canOperate"
          type="button"
          class="btn btn-secondary btn-sm"
          @click="agent.resetAgent()"
        >
          Reset
        </button>
      </div>
    </header>

    <div v-if="agent.configError" class="alert-error agent-config-alert">
      {{ agent.configError }}
    </div>

    <div ref="messagesEl" class="agent-stream" @scroll="handleScroll">
      <div v-if="agent.messages.length === 0 && !agent.busy" class="agent-empty">
        <div class="agent-empty-card">
          <h2>Ask the Server Agent</h2>
          <p class="text-sm text-muted">
            Inspect fleet connections, diagnose worker issues, and manage tokens with inline approval gates.
          </p>
          <div class="quick-prompts">
            <button
              v-for="q in quickPrompts"
              :key="q"
              type="button"
              class="quick-prompt-btn"
              :disabled="!session.canOperate"
              @click="submitPrompt(q)"
            >
              {{ q }}
            </button>
          </div>
        </div>
      </div>

      <div v-else class="chat-thread">
        <ChatMessage
          v-for="msg in agent.messages"
          :key="msg.uid"
          :message="msg"
          @approve="(reqId, allow) => session.canOperate && agent.approve(reqId, allow)"
        />
      </div>

      <div v-if="agent.busy" class="thinking-wrap">
        <ThinkingIndicator
          :started-at="agent.turnStartedAt"
          :activity="agent.activity"
        />
      </div>
    </div>

    <footer class="agent-composer-wrap">
      <form class="agent-composer" @submit.prevent="submitPrompt()">
        <textarea
          v-model="promptText"
          class="composer-textarea"
          rows="2"
          :placeholder="
            session.canOperate
              ? 'Message the Server Main Agent... (Enter to send, Shift+Enter for newline)'
              : 'Read-only: prompting the agent requires the operator role.'
          "
          :disabled="agent.busy || !session.canOperate"
          @keydown="handleComposerKeydown"
        ></textarea>
        <div class="composer-actions">
          <button
            v-if="agent.busy && session.canOperate"
            type="button"
            class="btn btn-amber"
            @click="agent.cancel()"
          >
            Stop
          </button>
          <button
            v-else
            type="submit"
            class="btn btn-primary"
            :disabled="!session.canOperate || !promptText.trim() || agent.sending"
          >
            {{ agent.sending ? 'Sending...' : 'Send' }}
          </button>
        </div>
      </form>
    </footer>
  </div>
</template>
