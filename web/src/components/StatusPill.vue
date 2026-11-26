<script setup lang="ts">
import { computed } from 'vue';

const props = defineProps<{
  status: string;
  label?: string;
}>();

const tone = computed(() => {
  const s = props.status.toLowerCase();
  if (['active', 'online', 'ready', 'idle', 'connected', 'completed', 'approved', 'ok'].includes(s)) {
    return 'emerald';
  }
  if (['busy', 'running', 'in_progress', 'pending', 'starting', 'frozen', 'waiting'].includes(s)) {
    return 'amber';
  }
  if (['revoked', 'error', 'failed', 'denied', 'disconnected', 'offline'].includes(s)) {
    return 'rose';
  }
  return 'slate';
});
</script>

<template>
  <span class="status-pill" :class="`tone-${tone}`">
    <span class="status-dot" aria-hidden="true"></span>
    <span>{{ label ?? status }}</span>
  </span>
</template>
