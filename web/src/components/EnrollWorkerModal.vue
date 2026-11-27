<script setup lang="ts">
import { onBeforeUnmount, ref } from 'vue';
import SecretCard from '@/components/SecretCard.vue';
import { formatTimestamp } from '@/lib/format';
import { useFleetStore } from '@/stores/fleet';
import type { EnrollWorkerRequest, EnrollWorkerResponse } from '@/types/api';

const emit = defineEmits<{
  close: [];
}>();

const fleet = useFleetStore();

const name = ref('');
const ttlMinutes = ref(15);
const tagsRaw = ref('');
const submitting = ref(false);
const error = ref('');
const result = ref<EnrollWorkerResponse | null>(null);

function clearSensitive(): void {
  result.value = null;
  name.value = '';
  ttlMinutes.value = 15;
  tagsRaw.value = '';
  error.value = '';
}

onBeforeUnmount(() => {
  clearSensitive();
});

function closeModal(): void {
  if (submitting.value) return;
  clearSensitive();
  emit('close');
}

async function handleSubmit(): Promise<void> {
  if (submitting.value) return;
  error.value = '';

  const minutes = Number(ttlMinutes.value);
  if (!Number.isFinite(minutes) || minutes < 1 || minutes > 1440) {
    error.value = 'TTL must be between 1 and 1440 minutes.';
    return;
  }

  const payload: EnrollWorkerRequest = {
    ttl_secs: Math.round(minutes) * 60,
  };
  const trimmedName = name.value.trim();
  if (trimmedName) {
    payload.name = trimmedName;
  }
  const tags = tagsRaw.value
    .split(',')
    .map((t) => t.trim())
    .filter((t) => t.length > 0);
  if (tags.length > 0) {
    payload.tags = tags;
  }

  submitting.value = true;
  try {
    result.value = await fleet.enrollWorker(payload);
  } catch (err) {
    error.value = err instanceof Error ? err.message : 'Failed to create enrollment token.';
  } finally {
    submitting.value = false;
  }
}
</script>

<template>
  <div
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    aria-labelledby="enroll-modal-title"
    @click.self="closeModal"
    @keydown.esc="closeModal"
  >
    <div class="modal-card modal-card-wide">
      <div class="modal-head">
        <div>
          <h2 id="enroll-modal-title" class="modal-title">Add worker</h2>
          <p class="modal-subtitle">
            Generate a single-use enrollment command to connect a new worker.
          </p>
        </div>
        <button
          type="button"
          class="btn btn-ghost btn-xs"
          aria-label="Close modal"
          :disabled="submitting"
          @click="closeModal"
        >
          &times;
        </button>
      </div>

      <div v-if="result" class="modal-body">
        <SecretCard
          :id="result.token.id"
          :name="result.token.name"
          :role="String(result.token.role)"
          :secret="result.command"
          title="One-time Enrollment Command"
          copy-label="Copy Command"
          :hint="`Shown only once. Expires at ${formatTimestamp(result.expires_at)} unless used.`"
        />
        <p class="text-xs text-amber enroll-warning">
          Run this command on the target machine. It contains a one-time enrollment secret and cannot be retrieved after closing this dialog.
        </p>
        <div class="modal-footer">
          <button type="button" class="btn btn-primary btn-sm" @click="closeModal">
            Done
          </button>
        </div>
      </div>

      <form v-else class="modal-body" @submit.prevent="handleSubmit">
        <div class="field-group">
          <label class="field-label" for="enroll-worker-name">Worker / token name (optional)</label>
          <input
            id="enroll-worker-name"
            v-model="name"
            type="text"
            class="input"
            placeholder="e.g. gpu-node-04"
            :disabled="submitting"
            autofocus
          />
        </div>

        <div class="field-group">
          <label class="field-label" for="enroll-worker-ttl">Expires in (minutes, max 1440)</label>
          <input
            id="enroll-worker-ttl"
            v-model.number="ttlMinutes"
            type="number"
            class="input"
            min="1"
            max="1440"
            step="1"
            :disabled="submitting"
            required
          />
        </div>

        <div class="field-group">
          <label class="field-label" for="enroll-worker-tags">Tags (optional, comma-separated)</label>
          <input
            id="enroll-worker-tags"
            v-model="tagsRaw"
            type="text"
            class="input"
            placeholder="e.g. prod, linux, gpu"
            :disabled="submitting"
          />
        </div>

        <div v-if="error" class="alert-error" role="alert">
          {{ error }}
        </div>

        <div class="modal-footer">
          <button type="button" class="btn btn-ghost btn-sm" :disabled="submitting" @click="closeModal">
            Cancel
          </button>
          <button type="submit" class="btn btn-primary btn-sm" :disabled="submitting">
            {{ submitting ? 'Generating...' : 'Generate command' }}
          </button>
        </div>
      </form>
    </div>
  </div>
</template>
