<script setup lang="ts">
import { computed } from 'vue';
import { copyToClipboard } from '@/lib/clipboard';
import { renderMarkdown } from '@/lib/markdown';

const props = defineProps<{
  source: string;
}>();

const html = computed(() => renderMarkdown(props.source));

async function handleContainerClick(event: MouseEvent): Promise<void> {
  const target = event.target as HTMLElement | null;
  if (!target) return;
  const copyBtn = target.closest('.md-code-copy') as HTMLButtonElement | null;
  if (!copyBtn) return;

  const block = copyBtn.closest('.md-code-block');
  const code = block?.querySelector('pre code') ?? block?.querySelector('pre');
  const text = code?.textContent ?? '';
  if (!text) return;

  const ok = await copyToClipboard(text);
  if (ok) {
    copyBtn.textContent = 'Copied!';
    copyBtn.classList.add('copied');
    window.setTimeout(() => {
      copyBtn.textContent = 'Copy';
      copyBtn.classList.remove('copied');
    }, 1800);
  }
}
</script>

<template>
  <!-- eslint-disable-next-line vue/no-v-html -->
  <div class="md-body" @click="handleContainerClick" v-html="html"></div>
</template>
