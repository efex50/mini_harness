<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import { fetchMainConfig, patchMainConfig, setMainMode } from '@/api/http';
import StatusPill from '@/components/StatusPill.vue';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { MainConfig, MainConfigPatch } from '@/types/api';

const session = useSessionStore();
const toasts = useToastsStore();

const MODES = ['ask', 'auto-safe', 'auto-all'] as const;
const BACKENDS = ['default', 'auto', 'claude', 'agy', 'opencode'] as const;

const config = ref<MainConfig | null>(null);
const loadError = ref('');
const pendingMode = ref<string | null>(null);
const confirmText = ref('');
const modeBusy = ref(false);

const ttlValue = ref('');
const ttlUnit = ref<'hours' | 'secs'>('hours');
const backendChoice = ref<string>('default');
const saving = ref(false);

const storedTtl = computed(() => config.value?.compact_stale_ttl_secs.stored ?? null);

function syncForm(c: MainConfig): void {
  const stored = c.compact_stale_ttl_secs.stored;
  ttlValue.value = stored === null ? '' : String(ttlUnit.value === 'hours' ? stored / 3600 : stored);
  backendChoice.value = c.subagent_default_backend ?? 'default';
}

async function load(): Promise<void> {
  try {
    config.value = await fetchMainConfig();
    syncForm(config.value);
    loadError.value = '';
  } catch (err) {
    loadError.value = err instanceof Error ? err.message : 'Failed to load config';
  }
}

function fmtSecs(n: number): string {
  if (n === 0) return 'off';
  return n % 3600 === 0 ? `${n / 3600} h` : `${n} s`;
}

function pickMode(m: string): void {
  if (!config.value || m === config.value.approval_mode) {
    pendingMode.value = null;
    return;
  }
  confirmText.value = '';
  if (m === 'auto-all') {
    pendingMode.value = m;
    return;
  }
  void applyMode(m);
}

async function applyMode(m: string): Promise<void> {
  if (modeBusy.value) return;
  modeBusy.value = true;
  try {
    const res = await setMainMode(m, m === 'auto-all' ? confirmText.value.trim() : undefined);
    if (res && typeof res === 'object' && 'approval_mode' in res) {
      config.value = res;
    } else {
      await load();
    }
    pendingMode.value = null;
    confirmText.value = '';
    toasts.pushToast('Approval mode', `Set to ${m}`, 'success');
  } catch (err) {
    toasts.pushToast('Mode change failed', err instanceof Error ? err.message : 'Failed', 'error');
  } finally {
    modeBusy.value = false;
  }
}

async function saveConfig(): Promise<void> {
  if (saving.value) return;
  const patch: MainConfigPatch = {};
  const raw = ttlValue.value.trim().toLowerCase();
  if (raw === 'default') {
    patch.compact_stale_ttl_secs = 'default';
  } else if (raw !== '') {
    const n = Number(raw);
    if (!Number.isFinite(n) || n < 0) {
      toasts.pushToast('Invalid TTL', 'Enter a non-negative number, 0, or "default".', 'error');
      return;
    }
    patch.compact_stale_ttl_secs = Math.round(ttlUnit.value === 'hours' ? n * 3600 : n);
  }
  patch.subagent_default_backend = backendChoice.value === 'default' ? null : backendChoice.value;
  saving.value = true;
  try {
    const res = await patchMainConfig(patch);
    if (res && typeof res === 'object' && 'approval_mode' in res) {
      config.value = res;
      syncForm(res);
    } else {
      await load();
    }
    toasts.pushToast('Config saved', 'Main Agent config updated', 'success');
  } catch (err) {
    toasts.pushToast('Save failed', err instanceof Error ? err.message : 'Failed', 'error');
  } finally {
    saving.value = false;
  }
}

onMounted(() => {
  if (session.canOperate) void load();
});
</script>

<template>
  <div v-if="!session.canOperate" class="page-container">
    <section class="card">
      <div class="empty-state">The operator role is required to view Main Agent config.</div>
    </section>
  </div>

  <div v-else class="page-container">
    <header class="page-header">
      <h1 class="page-title">Main Agent · Modes &amp; Config</h1>
      <RouterLink to="/main" class="btn btn-secondary btn-sm">Back to Main Agent</RouterLink>
    </header>

    <div v-if="loadError" class="alert-error" role="alert">{{ loadError }}</div>

    <template v-if="config">
      <section class="card">
        <h2 class="text-sm">Approval mode</h2>
        <div class="decision-options" role="group" aria-label="Approval mode">
          <button
            v-for="m in MODES"
            :key="m"
            type="button"
            class="btn btn-sm"
            :class="(pendingMode ?? config.approval_mode) === m ? 'btn-primary' : 'btn-ghost'"
            :disabled="modeBusy"
            :aria-pressed="config.approval_mode === m"
            @click="pickMode(m)"
          >
            {{ m }}
          </button>
          <StatusPill :status="config.approval_mode === 'auto-all' ? 'error' : 'ok'" :label="`current: ${config.approval_mode}`" />
        </div>

        <div v-if="pendingMode === 'auto-all'" class="alert-error" role="alert">
          <p>
            <strong>auto-all</strong> approves tool calls automatically. It never skips provision,
            and it falls back to <strong>ask</strong> after a restart.
          </p>
          <form class="decision-options" @submit.prevent="applyMode('auto-all')">
            <input
              v-model="confirmText"
              type="text"
              class="input mono"
              placeholder="Type auto-all to confirm"
              aria-label="Type auto-all to confirm"
              autocomplete="off"
            />
            <button
              type="submit"
              class="btn btn-amber btn-sm"
              :disabled="modeBusy || confirmText.trim() !== 'auto-all'"
            >
              Enable auto-all
            </button>
            <button type="button" class="btn btn-secondary btn-sm" @click="pendingMode = null">
              Cancel
            </button>
          </form>
        </div>
      </section>

      <section class="card">
        <h2 class="text-sm">Settings</h2>
        <p class="text-xs text-muted">
          Backend: <span class="mono">{{ config.backend }}</span> · Model:
          <span class="mono">{{ config.model || '—' }}</span>
        </p>
        <form class="config-form" @submit.prevent="saveConfig">
          <label class="text-sm" for="ttl">Compact stale TTL (0 = off, "default" resets)</label>
          <div class="decision-options">
            <input id="ttl" v-model="ttlValue" type="text" class="input" placeholder="default" />
            <select v-model="ttlUnit" class="input" aria-label="TTL unit">
              <option value="hours">hours</option>
              <option value="secs">seconds</option>
            </select>
          </div>
          <p class="text-xs text-muted">
            Stored: {{ storedTtl === null ? 'not set' : fmtSecs(storedTtl) }} · Effective:
            {{ fmtSecs(config.compact_stale_ttl_secs.effective) }}
          </p>

          <label class="text-sm" for="sub-backend">Default subagent backend</label>
          <select id="sub-backend" v-model="backendChoice" class="input">
            <option v-for="b in BACKENDS" :key="b" :value="b">{{ b }}</option>
          </select>

          <div>
            <button type="submit" class="btn btn-primary" :disabled="saving">
              {{ saving ? 'Saving...' : 'Save' }}
            </button>
          </div>
        </form>
      </section>
    </template>
  </div>
</template>
