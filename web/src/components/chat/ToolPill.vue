<script setup lang="ts">
import { computed, ref } from 'vue';
import StatusPill from '@/components/StatusPill.vue';

const props = defineProps<{
  title: string;
  status: string;
  output?: string | null;
}>();

const expanded = ref(false);
const hasOutput = computed(() => Boolean(props.output && props.output.trim().length > 0));
</script>

<template>
  <div class="tool-pill-card">
    <button
      type="button"
      class="tool-pill-header"
      :disabled="!hasOutput"
      @click="hasOutput && (expanded = !expanded)"
    >
      <span class="tool-pill-left">
        <span class="tool-pill-icon" aria-hidden="true">&gt;_</span>
        <span class="tool-pill-title">{{ title }}</span>
      </span>
      <span class="tool-pill-right">
        <StatusPill :status="status" />
        <span v-if="hasOutput" class="tool-chevron">{{ expanded ? 'Hide' : 'Output' }}</span>
      </span>
    </button>
    <pre v-if="expanded && hasOutput" class="tool-pill-output">{{ output }}</pre>
  </div>
</template>
