<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue';
import { formatResetIn } from '@/lib/format';
import type { QuotaBucket } from '@/types/api';

const props = defineProps<{
  bucket: QuotaBucket;
}>();

// Tick so the reset countdown stays fresh.
const now = ref(Date.now());
let timer: number | null = null;
onMounted(() => {
  timer = window.setInterval(() => {
    now.value = Date.now();
  }, 30_000);
});
onBeforeUnmount(() => {
  if (timer !== null) window.clearInterval(timer);
});

const pct = computed(() => {
  const v = props.bucket.remaining_pct;
  if (typeof v !== 'number' || !Number.isFinite(v)) return null;
  return Math.max(0, Math.min(100, v));
});

const tone = computed(() => {
  if (props.bucket.disabled || pct.value === null) return 'off';
  if (pct.value >= 50) return 'ok';
  if (pct.value >= 20) return 'warn';
  return 'crit';
});

const resetText = computed(() => {
  void now.value;
  return formatResetIn(props.bucket.resets_at);
});
</script>

<template>
  <div class="quota-bar" :class="`quota-${tone}`">
    <div class="quota-head">
      <span class="quota-label">{{ bucket.label }}</span>
      <span v-if="bucket.detail" class="quota-detail mono">{{ bucket.detail }}</span>
      <span v-else-if="pct !== null && !bucket.disabled" class="quota-pct mono">
        {{ Math.round(pct) }}%
      </span>
      <span v-else class="quota-pct mono">—</span>
    </div>
    <div
      v-if="!bucket.detail"
      class="quota-track"
      role="progressbar"
      :aria-label="bucket.label"
      :aria-valuenow="pct ?? undefined"
      aria-valuemin="0"
      aria-valuemax="100"
    >
      <div class="quota-fill" :style="{ width: `${bucket.disabled ? 0 : (pct ?? 0)}%` }"></div>
    </div>
    <div v-if="resetText" class="quota-reset text-sm text-muted">resets in {{ resetText }}</div>
  </div>
</template>

<style scoped>
.quota-bar {
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.quota-head {
  display: flex;
  justify-content: space-between;
  align-items: baseline;
  gap: 8px;
  font-size: 0.8rem;
}
.quota-label {
  font-weight: 500;
}
.quota-track {
  height: 6px;
  border-radius: 3px;
  background: rgba(128, 128, 128, 0.2);
  overflow: hidden;
}
.quota-fill {
  height: 100%;
  border-radius: 3px;
  transition: width 0.3s ease;
}
.quota-ok .quota-fill {
  background: #10b981;
}
.quota-warn .quota-fill {
  background: #f59e0b;
}
.quota-crit .quota-fill {
  background: #f43f5e;
}
.quota-off .quota-fill {
  background: #94a3b8;
}
.quota-off .quota-label,
.quota-off .quota-pct {
  opacity: 0.6;
}
.quota-reset {
  font-size: 0.72rem;
}
</style>
