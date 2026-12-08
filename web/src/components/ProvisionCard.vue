<script setup lang="ts">
import { computed, onBeforeUnmount, ref } from 'vue';
import { apiApproveProvision, apiClaimProvision, apiDenyProvision } from '@/api/http';
import { copyToClipboard } from '@/lib/clipboard';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { ClaimedProvision, ProvisionRequest } from '@/types/api';

const props = defineProps<{ request: ProvisionRequest }>();

const emit = defineEmits<{
  /** The parent must keep this card mounted until `release`, or the command is lost. */
  hold: [id: string];
  release: [id: string];
  changed: [];
}>();

const session = useSessionStore();
const toasts = useToastsStore();

const working = ref(false);
const error = ref('');
const copied = ref(false);
// Component-local only: the command must never reach a store, toast or transcript.
const claimed = ref<ClaimedProvision | null>(null);

const tags = computed(() => (props.request.kind.kind === 'reactivate' ? [] : props.request.kind.tags));
const actionable = computed(
  () => props.request.status.state === 'pending_human' || props.request.status.state === 'approved'
);

function formatUnix(secs: number): string {
  return new Date(secs * 1000).toLocaleString();
}

async function approveAndReveal(): Promise<void> {
  if (working.value) return;
  working.value = true;
  error.value = '';
  const { id, params_hash: hash, status } = props.request;
  emit('hold', id);
  try {
    if (status.state === 'pending_human') await apiApproveProvision(id, hash);
    claimed.value = await apiClaimProvision(id);
  } catch (err) {
    error.value = err instanceof Error ? err.message : 'Provisioning failed';
    emit('release', id);
  } finally {
    working.value = false;
    emit('changed');
  }
}

async function deny(): Promise<void> {
  if (working.value) return;
  working.value = true;
  error.value = '';
  try {
    await apiDenyProvision(props.request.id, props.request.params_hash);
    toasts.pushToast('Provision denied', props.request.id, 'info');
  } catch (err) {
    error.value = err instanceof Error ? err.message : 'Deny failed';
  } finally {
    working.value = false;
    emit('changed');
  }
}

async function copyCommand(): Promise<void> {
  if (claimed.value) copied.value = await copyToClipboard(claimed.value.command);
}

function closeReveal(): void {
  claimed.value = null;
  copied.value = false;
  emit('release', props.request.id);
}

onBeforeUnmount(() => {
  claimed.value = null;
});
</script>

<template>
  <div class="decision-card">
    <div class="decision-options">
      <strong>{{ request.name }}</strong>
      <span class="nav-badge mono">{{ request.id }}</span>
      <span class="nav-badge badge-indigo mono">{{ request.kind.kind }}</span>
      <span v-if="request.kind.kind === 'worker_batch'" class="nav-badge badge-amber">
        max_uses {{ request.kind.max_uses }}
      </span>
      <span
        v-if="request.kind.kind !== 'reactivate' && request.kind.profile === 'full'"
        class="nav-badge badge-danger-loud"
      >
        FULL PROFILE
      </span>
      <span class="nav-badge mono">{{ request.status.state }}</span>
    </div>

    <p v-if="request.kind.kind === 'reactivate'" class="text-xs">
      Reactivates worker <code>{{ request.kind.worker_id }}</code>
    </p>
    <div v-if="tags.length" class="decision-options">
      <span v-for="tag in tags" :key="tag" class="nav-badge mono">{{ tag }}</span>
    </div>
    <p class="text-xs text-muted">
      Origin: {{ request.origin.frontend }} · {{ request.origin.principal_id }} ({{ request.origin.level }})
      · token TTL {{ request.ttl_secs }}s · request expires {{ formatUnix(request.expires_at) }}
    </p>
    <template v-if="request.note">
      <span class="text-xs text-muted">Note (untrusted text):</span>
      <blockquote class="untrusted-note text-xs">“{{ request.note }}”</blockquote>
    </template>

    <div v-if="error" class="alert-error" role="alert">{{ error }}</div>

    <div v-if="actionable && session.isAdmin" class="decision-options">
      <button type="button" class="btn btn-primary btn-sm" :disabled="working" @click="approveAndReveal">
        {{ working ? 'Working...' : 'Approve & Reveal' }}
      </button>
      <button type="button" class="btn btn-rose btn-sm" :disabled="working" @click="deny">Deny</button>
    </div>
    <p v-else-if="actionable" class="text-xs text-muted">An admin must decide this request.</p>

    <Teleport to="body">
      <div v-if="claimed" class="modal-backdrop">
        <div class="modal-card modal-card-wide" role="dialog" aria-modal="true" aria-label="One-time install command">
          <div class="modal-head">
            <div>
              <h2 class="modal-title">Install command for {{ request.name }}</h2>
              <p class="modal-subtitle">
                <span v-if="claimed.expires_at">Expires {{ formatUnix(claimed.expires_at) }}</span>
                <span v-if="claimed.max_uses"> · max uses {{ claimed.max_uses }}</span>
              </p>
            </div>
          </div>
          <div class="modal-body">
            <div class="alert-error" role="alert">
              This command contains a secret and will not be shown again. Copy it before closing.
            </div>
            <pre class="plain-pre mono">{{ claimed.command }}</pre>
            <div class="modal-footer">
              <button type="button" class="btn btn-primary btn-sm" @click="copyCommand">
                {{ copied ? 'Copied!' : 'Copy' }}
              </button>
              <button type="button" class="btn btn-ghost btn-sm" @click="closeReveal">Close</button>
            </div>
          </div>
        </div>
      </div>
    </Teleport>
  </div>
</template>
