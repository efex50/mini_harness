<script setup lang="ts">
import { ref } from 'vue';
import { copyToClipboard } from '@/lib/clipboard';

const props = defineProps<{
  id: string;
  name: string;
  role: string;
  secret?: string;
  redacted?: boolean;
  compact?: boolean;
  title?: string;
  copyLabel?: string;
  hint?: string;
}>();

const copied = ref(false);
let resetTimer: number | null = null;

async function handleCopy(): Promise<void> {
  if (!props.secret) return;
  const ok = await copyToClipboard(props.secret);
  if (ok) {
    copied.value = true;
    if (resetTimer !== null && typeof window !== 'undefined') {
      window.clearTimeout(resetTimer);
    }
    if (typeof window !== 'undefined') {
      resetTimer = window.setTimeout(() => {
        copied.value = false;
      }, 2000);
    }
  }
}
</script>

<template>
  <div v-if="redacted || !secret" class="secret-card secret-card-redacted">
    <div class="secret-redacted-row">
      <svg class="icon-sm text-muted" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
        <rect x="3" y="11" width="18" height="11" rx="2" />
        <path d="M7 11V7a5 5 0 0 1 10 0v4" />
      </svg>
      <span>
        Token <code>{{ id }}</code> (<strong>{{ name }}</strong>) secret was shown once — revoke and recreate if lost.
      </span>
    </div>
  </div>

  <div v-else class="secret-card" :class="{ 'secret-card-compact': compact }">
    <div class="secret-card-head">
      <div class="secret-card-title-group">
        <span class="secret-badge">{{ title ?? 'One-time Secret' }}</span>
        <strong class="secret-name">{{ name }}</strong>
        <span class="badge-subtle">{{ role }}</span>
        <span class="mono text-xs text-muted">{{ id }}</span>
      </div>
      <button type="button" class="btn btn-primary btn-xs" @click="handleCopy">
        {{ copied ? 'Copied!' : (copyLabel ?? 'Copy Secret') }}
      </button>
    </div>
    <div class="secret-value-box">
      <code class="secret-value">{{ secret }}</code>
    </div>
    <p class="secret-hint">
      {{ hint ?? 'Store this token secret securely now. It cannot be retrieved again after leaving or refreshing.' }}
    </p>
  </div>
</template>
