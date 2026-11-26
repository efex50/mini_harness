<script setup lang="ts">
import { ref } from 'vue';
import { copyToClipboard } from '@/lib/clipboard';
import { useToastsStore } from '@/stores/toasts';

const toasts = useToastsStore();
const copiedUid = ref<string | null>(null);

async function copySecret(uid: string, secret: string): Promise<void> {
  const ok = await copyToClipboard(secret);
  if (ok) {
    copiedUid.value = uid;
    window.setTimeout(() => {
      if (copiedUid.value === uid) copiedUid.value = null;
    }, 2000);
  }
}
</script>

<template>
  <div v-if="toasts.items.length > 0" class="toast-stack" aria-live="polite">
    <div
      v-for="toast in toasts.items"
      :key="toast.uid"
      class="toast-item"
      :class="`toast-${toast.variant}`"
      role="status"
    >
      <div class="toast-body">
        <div class="toast-head">
          <strong class="toast-title">{{ toast.title }}</strong>
          <button
            type="button"
            class="toast-close"
            aria-label="Dismiss notification"
            @click="toasts.dismiss(toast.uid)"
          >
            &times;
          </button>
        </div>
        <p v-if="toast.message" class="toast-message">{{ toast.message }}</p>
        <div v-if="toast.secret" class="toast-secret-row">
          <code class="toast-secret-code">{{ toast.secret.secret }}</code>
          <button
            type="button"
            class="btn btn-primary btn-xs"
            @click="copySecret(toast.uid, toast.secret.secret)"
          >
            {{ copiedUid === toast.uid ? 'Copied!' : 'Copy' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
