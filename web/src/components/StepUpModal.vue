<script setup lang="ts">
import { nextTick, onBeforeUnmount, ref, watch } from 'vue';
import { useStepUpStore } from '@/stores/stepUp';

const stepUp = useStepUpStore();
const token = ref('');
const inputRef = ref<HTMLInputElement | null>(null);

watch(
  () => stepUp.visible,
  async (isVisible) => {
    token.value = '';
    if (isVisible) {
      await nextTick();
      inputRef.value?.focus();
    }
  }
);

onBeforeUnmount(() => {
  token.value = '';
});

async function handleSubmit(): Promise<void> {
  if (!token.value.trim() || stepUp.submitting) return;
  const candidate = token.value;
  token.value = '';
  await stepUp.submit(candidate);
}

function handleCancel(): void {
  token.value = '';
  stepUp.cancel();
}
</script>

<template>
  <div
    v-if="stepUp.visible"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    aria-labelledby="step-up-modal-title"
    @click.self="handleCancel"
    @keydown.esc="handleCancel"
  >
    <div class="modal-card">
      <div class="modal-head">
        <div>
          <h2 id="step-up-modal-title" class="modal-title">Confirm it's you</h2>
          <p class="modal-subtitle">
            Re-enter your admin token to continue.
          </p>
        </div>
        <button
          type="button"
          class="btn btn-ghost btn-xs"
          aria-label="Cancel verification"
          :disabled="stepUp.submitting"
          @click="handleCancel"
        >
          &times;
        </button>
      </div>

      <form class="modal-body" @submit.prevent="handleSubmit">
        <p v-if="stepUp.reason" class="text-xs text-muted modal-reason">
          {{ stepUp.reason }}
        </p>

        <div class="field-group">
          <label class="field-label" for="step-up-token-input">Admin token</label>
          <input
            id="step-up-token-input"
            ref="inputRef"
            v-model="token"
            type="password"
            class="input"
            placeholder="Paste admin secret token..."
            autocomplete="current-password"
            :disabled="stepUp.submitting"
            required
          />
        </div>

        <div v-if="stepUp.error" class="alert-error" role="alert">
          {{ stepUp.error }}
        </div>

        <div class="modal-footer">
          <button
            type="button"
            class="btn btn-ghost btn-sm"
            :disabled="stepUp.submitting"
            @click="handleCancel"
          >
            Cancel
          </button>
          <button
            type="submit"
            class="btn btn-primary btn-sm"
            :disabled="stepUp.submitting || !token.trim()"
          >
            {{ stepUp.submitting ? 'Verifying...' : 'Verify' }}
          </button>
        </div>
      </form>
    </div>
  </div>
</template>
