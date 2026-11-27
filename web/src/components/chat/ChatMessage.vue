<script setup lang="ts">
import SecretCard from '@/components/SecretCard.vue';
import { formatTimestamp } from '@/lib/format';
import type { ChatMessage } from '@/types/api';
import ApprovalCard from './ApprovalCard.vue';
import MarkdownContent from './MarkdownContent.vue';
import ToolPill from './ToolPill.vue';

defineProps<{
  message: ChatMessage;
  roleLabel?: string;
}>();

const emit = defineEmits<{
  approve: [reqId: string, allow: boolean];
}>();
</script>

<template>
  <article class="chat-msg" :class="`chat-msg-${message.role}`">
    <div class="chat-msg-meta">
      <span class="chat-role-label">
        {{ roleLabel ?? (message.role === 'user' ? 'Operator' : 'Server Agent') }}
      </span>
      <span class="chat-msg-time text-xs text-muted">{{ formatTimestamp(message.tsMs) }}</span>
    </div>

    <div class="chat-msg-body">
      <template v-for="(part, idx) in message.parts" :key="idx">
        <div v-if="part.kind === 'text' && message.role === 'user'" class="user-bubble-text">
          {{ part.text }}
        </div>

        <MarkdownContent
          v-else-if="part.kind === 'text'"
          :source="part.text"
        />

        <details v-else-if="part.kind === 'thought'" class="thought-box">
          <summary class="thought-summary">Thought process</summary>
          <div class="thought-content">
            <MarkdownContent :source="part.text" />
          </div>
        </details>

        <ToolPill
          v-else-if="part.kind === 'tool_call'"
          :title="part.title"
          :status="part.status"
          :output="part.output"
        />

        <div
          v-else-if="part.kind === 'tool'"
          class="tool-summary-chip"
          :class="{ 'tool-summary-error': part.is_error }"
        >
          <span class="tool-chip-name mono">{{ part.name }}</span>
          <span class="tool-chip-sep" aria-hidden="true">·</span>
          <span class="tool-chip-text">{{ part.summary }}</span>
        </div>

        <ApprovalCard
          v-else-if="part.kind === 'approval_request'"
          :req-id="part.req_id"
          :tool="part.tool"
          :summary="part.summary"
          :args="part.args"
          :required-level="part.required_level"
          :resolved="part.resolved"
          :allowed="part.allowed"
          :note="part.note"
          @decide="(reqId, allow) => emit('approve', reqId, allow)"
        />

        <SecretCard
          v-else-if="part.kind === 'token_secret'"
          :id="part.id"
          :name="part.name"
          :role="part.role"
          :secret="part.secret"
          :redacted="part.redacted"
          compact
        />

        <div v-else-if="part.kind === 'blocked'" class="notice-chip notice-blocked">
          <strong>Blocked built-in tool:</strong> {{ part.title }}
        </div>

        <div v-else-if="part.kind === 'status'" class="notice-chip notice-status">
          {{ part.text }}
        </div>

        <div v-else-if="part.kind === 'error'" class="notice-chip notice-error">
          {{ part.text }}
        </div>
      </template>
    </div>
  </article>
</template>
