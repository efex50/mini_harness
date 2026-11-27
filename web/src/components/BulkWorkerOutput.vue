<script setup lang="ts">
import { formatBytes } from '@/lib/format';
import type { BulkRowState } from '@/stores/bulkExec';

defineProps<{
  row: BulkRowState;
}>();
</script>

<template>
  <div class="bulk-worker-output">
    <div v-if="row.truncated || row.droppedBytes > 0" class="bulk-output-notices">
      <span v-if="row.truncated" class="console-truncated">
        Client buffer capped at 512 KiB (oldest output trimmed)
      </span>
      <span v-if="row.droppedBytes > 0" class="console-truncated">
        Server dropped {{ formatBytes(row.droppedBytes) }}
      </span>
    </div>

    <pre
      v-if="row.segments.length > 0"
      class="console-pre mono bulk-worker-pre"
    ><template v-for="(seg, idx) in row.segments" :key="idx"><span v-if="seg.stream === 'stderr'" class="console-stderr">{{ seg.text }}</span><span v-else-if="seg.stream === 'gap'" class="console-gap">{{ seg.text }}</span><template v-else>{{ seg.text }}</template></template></pre>

    <div v-else class="text-xs text-muted">
      {{ row.status === 'running' || row.status === 'queued' ? 'Waiting for output...' : 'No streamed output captured.' }}
    </div>
  </div>
</template>
