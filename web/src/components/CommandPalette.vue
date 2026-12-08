<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { useRouter } from 'vue-router';
import { fetchTasks } from '@/api/http';
import { fuzzyScore } from '@/lib/fuzzy';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';
import type { TaskRecord } from '@/types/api';

interface Entry {
  kind: 'action' | 'worker' | 'tag' | 'task' | 'token';
  label: string;
  hint: string;
  run: () => void;
}

const MAX_RESULTS = 12;

const router = useRouter();
const fleet = useFleetStore();
const session = useSessionStore();

const open = ref(false);
const query = ref('');
const selected = ref(0);
const tasks = ref<TaskRecord[]>([]);
const input = ref<HTMLInputElement | null>(null);

function go(path: string, q?: string): void {
  void router.push({ path, query: q ? { q } : {} });
}

const entries = computed<Entry[]>(() => {
  const pages: Array<[string, string]> = [
    ['Dashboard', '/'],
    ['Connections', '/connections'],
    ['Workers', '/workers'],
    ['Inventory', '/inventory'],
    ['Usage', '/usage'],
    ['Tasks', '/tasks'],
    ['Bulk exec', '/bulk'],
    ['Runbooks', '/runbooks'],
    ['Tokens', '/tokens'],
    ['Audit', '/audit'],
    ['Security (2FA)', '/security'],
    ['Server agent', '/agent'],
  ];
  if (session.canOperate) {
    pages.push(['Main Agent', '/main']);
    pages.push(['Projects', '/projects']);
  }
  if (session.isAdmin) {
    pages.push(['Recordings', '/recordings']);
    pages.push(['Telegram', '/telegram']);
  }
  const out: Entry[] = pages.map(([name, path]) => ({
    kind: 'action',
    label: `Go to ${name}`,
    hint: 'page',
    run: () => go(path),
  }));
  out.push({
    kind: 'action',
    label: 'Refresh fleet data',
    hint: 'quick action',
    run: () => void fleet.refreshAll(),
  });
  const tags = new Set<string>();
  for (const w of fleet.workers) {
    w.tags.forEach((t) => tags.add(t));
    out.push({
      kind: 'worker',
      label: w.id,
      hint: `${w.status} · ${w.hostname}`,
      run: () => go('/workers', w.id),
    });
  }
  for (const tag of tags) {
    out.push({ kind: 'tag', label: `tag:${tag}`, hint: 'filter workers', run: () => go('/workers', tag) });
  }
  for (const t of tasks.value) {
    out.push({
      kind: 'task',
      label: `${t.id} ${t.text.slice(0, 80)}`,
      hint: t.status,
      run: () => go('/tasks'),
    });
  }
  for (const t of fleet.tokens) {
    out.push({
      kind: 'token',
      label: t.name,
      hint: `${t.role} · ${t.status}`,
      run: () => go('/tokens'),
    });
  }
  return out;
});

const results = computed<Entry[]>(() => {
  const q = query.value.trim();
  if (!q) return entries.value.slice(0, MAX_RESULTS);
  return entries.value
    .map((entry) => ({ entry, score: fuzzyScore(q, `${entry.label} ${entry.hint}`) }))
    .filter((m): m is { entry: Entry; score: number } => m.score !== null)
    .sort((a, b) => b.score - a.score)
    .slice(0, MAX_RESULTS)
    .map((m) => m.entry);
});

watch(query, () => {
  selected.value = 0;
});

async function show(): Promise<void> {
  open.value = true;
  query.value = '';
  selected.value = 0;
  await nextTick();
  input.value?.focus();
  try {
    tasks.value = (await fetchTasks({ limit: 50 })).tasks ?? [];
  } catch {
    tasks.value = [];
  }
}

function close(): void {
  open.value = false;
}

function choose(entry: Entry | undefined): void {
  if (!entry) return;
  close();
  entry.run();
}

function onKeydown(event: KeyboardEvent): void {
  if ((event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === 'k') {
    // Ctrl+K belongs to the remote shell while a terminal has focus.
    if (event.target instanceof Element && event.target.closest('.xterm')) return;
    event.preventDefault();
    if (open.value) close();
    else void show();
    return;
  }
  if (!open.value) return;
  const count = results.value.length;
  if (event.key === 'Escape') {
    event.preventDefault();
    close();
  } else if (event.key === 'ArrowDown' && count) {
    event.preventDefault();
    selected.value = (selected.value + 1) % count;
  } else if (event.key === 'ArrowUp' && count) {
    event.preventDefault();
    selected.value = (selected.value - 1 + count) % count;
  } else if (event.key === 'Enter') {
    event.preventDefault();
    choose(results.value[selected.value]);
  }
}

onMounted(() => window.addEventListener('keydown', onKeydown));
onBeforeUnmount(() => window.removeEventListener('keydown', onKeydown));
</script>

<template>
  <div v-if="open" class="modal-backdrop palette-backdrop" @click.self="close">
    <div class="modal-card palette" role="dialog" aria-label="Command palette">
      <input
        ref="input"
        v-model="query"
        class="input"
        type="text"
        placeholder="Search workers, tags, tasks, tokens, actions…"
        aria-label="Command palette search"
        autocomplete="off"
      />
      <ul class="palette-list" role="listbox">
        <li
          v-for="(entry, i) in results"
          :key="`${entry.kind}-${entry.label}-${i}`"
          class="palette-item"
          :class="{ 'palette-item-active': i === selected }"
          role="option"
          :aria-selected="i === selected"
          @mouseenter="selected = i"
          @click="choose(entry)"
        >
          <span class="badge-subtle">{{ entry.kind }}</span>
          <span class="palette-label">{{ entry.label }}</span>
          <span class="text-muted text-xs">{{ entry.hint }}</span>
        </li>
        <li v-if="results.length === 0" class="palette-item text-muted">No matches</li>
      </ul>
    </div>
  </div>
</template>
