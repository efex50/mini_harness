<script setup lang="ts">
import { computed } from 'vue';

const props = defineProps<{ values: number[]; label: string }>();

const WIDTH = 80;
const HEIGHT = 16;

/** Values are percentages; load above 100% raises the scale instead of clipping. */
const points = computed(() => {
  const max = Math.max(100, ...props.values);
  const step = WIDTH / Math.max(1, props.values.length - 1);
  return props.values
    .map((v, i) => `${(i * step).toFixed(1)},${(HEIGHT - 1 - (v / max) * (HEIGHT - 2)).toFixed(1)}`)
    .join(' ');
});

const latest = computed(() => Math.round(props.values[props.values.length - 1] ?? 0));
</script>

<template>
  <div class="spark-row" :title="`${label} ${latest}%`">
    <span class="spark-label">{{ label }}</span>
    <svg
      class="spark"
      :width="WIDTH"
      :height="HEIGHT"
      :viewBox="`0 0 ${WIDTH} ${HEIGHT}`"
      role="img"
      :aria-label="`${label} history, now ${latest}%`"
    >
      <polyline :points="points" fill="none" stroke="currentColor" stroke-width="1.5" />
    </svg>
  </div>
</template>
