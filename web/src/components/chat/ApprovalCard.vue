<script setup lang="ts">
import { computed, ref } from 'vue';
import { formatJson } from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import type { AdminLevel } from '@/types/api';

const session = useSessionStore();

const props = defineProps<{
  reqId: string;
  tool: string;
  summary: string;
  args: unknown;
  requiredLevel?: AdminLevel;
  resolved?: boolean;
  allowed?: boolean;
  note?: string;
}>();

const emit = defineEmits<{
  decide: [reqId: string, allow: boolean];
}>();

const submitting = ref(false);
/** Minimum level able to resolve this approval (operator unless the server says otherwise). */
const needed = computed<AdminLevel>(() => props.requiredLevel ?? 'operator');
const canResolve = computed(() => session.atLeast(needed.value));
const formattedArgs = computed(() => formatJson(props.args));

function decide(allow: boolean): void {
  if (props.resolved || submitting.value) return;
  submitting.value = true;
  emit('decide', props.reqId, allow);
}
</script>

<template>
  <div
    class="approval-card"
    :class="{
      'approval-approved': resolved && allowed,
      'approval-denied': resolved && !allowed,
    }"
  >
    <div class="approval-head">
      <div class="approval-title-group">
        <span class="approval-badge">Approval Required</span>
        <span v-if="needed === 'admin'" class="approval-badge">requires admin</span>
        <strong class="mono">{{ tool }}</strong>
      </div>
      <span v-if="resolved" class="approval-result" :class="allowed ? 'res-allow' : 'res-deny'">
        {{ allowed ? 'Approved' : 'Denied' }}
      </span>
    </div>

    <p v-if="summary" class="approval-summary">{{ summary }}</p>

    <pre class="approval-args">{{ formattedArgs }}</pre>

    <div v-if="!resolved && !canResolve" class="text-xs text-muted">
      <template v-if="needed === 'admin'">Requires admin: awaiting an admin to approve or deny.</template>
      <template v-else>Awaiting an operator to approve or deny.</template>
    </div>
    <div v-else-if="!resolved" class="approval-actions">
      <button
        type="button"
        class="btn btn-emerald btn-sm"
        :disabled="submitting"
        @click="decide(true)"
      >
        Approve
      </button>
      <button
        type="button"
        class="btn btn-rose btn-sm"
        :disabled="submitting"
        @click="decide(false)"
      >
        Deny
      </button>
      <span class="mono text-xs text-muted">req: {{ reqId }}</span>
    </div>

    <div v-if="note" class="text-xs text-muted">{{ note }}</div>
  </div>
</template>
