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
  if (s === 'running') {
    return 'blue';
  }
  if (['busy', 'in_progress', 'pending', 'starting', 'frozen', 'waiting', 'partial', 'timeout'].includes(s)) {
    return 'amber';
  }
  if (['revoked', 'error', 'failed', 'denied', 'disconnected', 'offline'].includes(s)) {
    return 'rose';
  }
  return 'slate';
});

const isPulsing = computed(() => props.status.toLowerCase() === 'running');
</script>

<template>
  <span class="status-pill" :class="[`tone-${tone}`, { 'is-pulsing': isPulsing }]">
    <span class="status-dot" aria-hidden="true"></span>
    <span>{{ label ?? status }}</span>
  </span>
</template>
