<script setup lang="ts">
import { onMounted, ref } from 'vue';
import { cancelMainSchedule, fetchMainSchedules } from '@/api/http';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { MainSchedule } from '@/types/api';

const session = useSessionStore();
const toasts = useToastsStore();

const schedules = ref<MainSchedule[]>([]);
const loadError = ref('');
const cancelling = ref('');

function summary(prompt: string): string {
  const one = prompt.replace(/\s+/g, ' ').trim();
  return one.length > 120 ? `${one.slice(0, 120)}…` : one;
}

function cadence(s: MainSchedule): string {
  if (s.interval_secs === null) return 'one-shot';
  const n = s.interval_secs;
  if (n % 3600 === 0) return `every ${n / 3600} h`;
  if (n % 60 === 0) return `every ${n / 60} min`;
  return `every ${n} s`;
}

async function load(): Promise<void> {
  try {
    schedules.value = (await fetchMainSchedules()).schedules ?? [];
    loadError.value = '';
  } catch (err) {
    loadError.value = err instanceof Error ? err.message : 'Failed to load schedules';
  }
}

async function cancel(s: MainSchedule): Promise<void> {
  if (cancelling.value) return;
  cancelling.value = s.id;
  try {
    await cancelMainSchedule(s.id);
    toasts.pushToast('Schedule cancelled', s.id, 'info');
    await load();
  } catch (err) {
    toasts.pushToast('Cancel failed', err instanceof Error ? err.message : 'Failed', 'error');
  } finally {
    cancelling.value = '';
  }
}

onMounted(() => {
  if (session.canOperate) void load();
});
</script>

<template>
  <div v-if="!session.canOperate" class="page-container">
    <section class="card">
      <div class="empty-state">The operator role is required to view schedules.</div>
    </section>
  </div>

  <div v-else class="page-container">
    <header class="page-header">
      <h1 class="page-title">Main Agent Schedules</h1>
      <button type="button" class="btn btn-secondary btn-sm" @click="load">Refresh</button>
    </header>

    <div v-if="loadError" class="alert-error" role="alert">{{ loadError }}</div>

    <section class="card">
      <div v-if="schedules.length === 0" class="empty-state">No schedules.</div>
      <table v-else class="table">
        <thead>
          <tr>
            <th>ID</th>
            <th>Prompt</th>
            <th>Cron / interval</th>
            <th>Next run</th>
            <th>Creator</th>
            <th></th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="s in schedules" :key="s.id">
            <td class="mono">{{ s.id }}</td>
            <td>{{ summary(s.prompt) }}</td>
            <td class="mono">{{ cadence(s) }}</td>
            <td>{{ new Date(s.next_fire_unix * 1000).toLocaleString() }}</td>
            <td class="mono">{{ s.created_by }}</td>
            <td>
              <button
                type="button"
                class="btn btn-secondary btn-xs"
                :disabled="cancelling === s.id"
                @click="cancel(s)"
              >
                Cancel
              </button>
            </td>
          </tr>
        </tbody>
      </table>
    </section>
  </div>
</template>
