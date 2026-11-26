<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import { formatElapsedClock } from '@/lib/format';

const props = defineProps<{
  startedAt: number | null;
  activity: string;
}>();

const now = ref(Date.now());
let timer: number | null = null;

function startTicker(): void {
  stopTicker();
  now.value = Date.now();
  if (typeof window !== 'undefined') {
    timer = window.setInterval(() => {
      now.value = Date.now();
    }, 250);
  }
}

function stopTicker(): void {
  if (timer !== null && typeof window !== 'undefined') {
    window.clearInterval(timer);
    timer = null;
  }
}

onMounted(() => {
  startTicker();
});

onUnmounted(() => {
  stopTicker();
});

watch(
  () => props.startedAt,
  () => {
    now.value = Date.now();
  }
);

const elapsed = computed(() => {
  if (!props.startedAt) return '00:00';
  return formatElapsedClock(now.value - props.startedAt);
});
</script>

<template>
  <div class="thinking-indicator" role="status" aria-live="polite">
    <span class="thinking-dots" aria-hidden="true">
      <span class="thinking-dot"></span>
      <span class="thinking-dot"></span>
      <span class="thinking-dot"></span>
    </span>
    <span class="thinking-label">{{ activity || 'Thinking...' }}</span>
    <span class="thinking-timer mono">{{ elapsed }}</span>
  </div>
</template>
