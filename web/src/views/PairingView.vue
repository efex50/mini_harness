<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue';
import { apiPost, denyPairing } from '@/api/http';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { PairingPublicView } from '@/types/api';

const fleet = useFleetStore();
const session = useSessionStore();
const toasts = useToastsStore();

const loadError = ref('');
const now = ref(Date.now());
const target = ref<PairingPublicView | null>(null);
const pairCode = ref('');
const fpChecked = ref(false);
const tagsText = ref('');
const submitting = ref(false);
const denying = ref('');
const modalError = ref('');

let tick: number | null = null;

const pairings = computed(() => fleet.pairings);

function remaining(p: PairingPublicView): string {
  const secs = Math.max(0, Math.floor(p.expires_at - now.value / 1000));
  if (secs === 0) return 'expired';
  const m = Math.floor(secs / 60);
  const s = secs % 60;
  return `${m}:${String(s).padStart(2, '0')}`;
}

async function load(): Promise<void> {
  try {
    await fleet.refreshPairings();
    loadError.value = '';
  } catch (err) {
    loadError.value = err instanceof Error ? err.message : 'Failed to load pairings';
  }
}

async function copyFingerprint(fp: string): Promise<void> {
  try {
    await navigator.clipboard.writeText(fp);
    toasts.pushToast('Copied', 'Fingerprint copied to clipboard', 'info');
  } catch {
    toasts.pushToast('Copy failed', 'Clipboard is unavailable', 'error');
  }
}

function openApprove(p: PairingPublicView): void {
  target.value = p;
  pairCode.value = '';
  fpChecked.value = false;
  tagsText.value = '';
  modalError.value = '';
}

function closeModal(): void {
  if (submitting.value) return;
  target.value = null;
  pairCode.value = '';
}

function parseTags(): string[] {
  return tagsText.value
    .split(/[\s,]+/)
    .map((t) => t.trim())
    .filter(Boolean);
}

async function submitApprove(): Promise<void> {
  const p = target.value;
  const code = pairCode.value.trim();
  if (!p || !code || !fpChecked.value || submitting.value) return;
  submitting.value = true;
  modalError.value = '';
  try {
    const tags = parseTags();
    // Server field is `fingerprint` (PairApproveBody); it binds approval to the compared value.
    await apiPost<unknown>(`/api/pairings/${encodeURIComponent(p.id)}/approve`, {
      pair_code: code,
      fingerprint: p.fingerprint,
      ...(tags.length ? { approved_tags: tags } : {}),
    });
    toasts.pushToast('Pairing approved', p.worker_name ?? p.hostname, 'success');
    target.value = null;
    pairCode.value = '';
    await load();
  } catch (err) {
    modalError.value = err instanceof Error ? err.message : 'Approval failed';
  } finally {
    submitting.value = false;
  }
}

async function deny(p: PairingPublicView): Promise<void> {
  if (denying.value) return;
  denying.value = p.id;
  try {
    await denyPairing(p.id);
    toasts.pushToast('Pairing denied', p.worker_name ?? p.hostname, 'info');
    await load();
  } catch (err) {
    toasts.pushToast('Deny failed', err instanceof Error ? err.message : 'Deny failed', 'error');
  } finally {
    denying.value = '';
  }
}

onMounted(() => {
  void load();
  tick = window.setInterval(() => {
    now.value = Date.now();
  }, 1000);
});

onBeforeUnmount(() => {
  if (tick !== null) window.clearInterval(tick);
  pairCode.value = '';
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <h1 class="page-title">Worker Pairing</h1>
      <button type="button" class="btn btn-secondary btn-sm" @click="load">Refresh</button>
    </header>

    <div v-if="loadError" class="alert-error" role="alert">{{ loadError }}</div>

    <section class="card">
      <p class="text-sm text-muted">
        Type the pair code shown on the worker's own screen. It is never filled in for you.
        Compare the fingerprint with the one the worker displays before approving.
      </p>
      <div v-if="pairings.length === 0" class="empty-state">No pending pairings.</div>

      <div v-for="p in pairings" :key="p.id" class="decision-card">
        <div class="decision-options">
          <strong>{{ p.worker_name || p.hostname }}</strong>
          <span class="nav-badge mono">{{ p.hostname }}</span>
          <span class="nav-badge mono">{{ p.os }}/{{ p.arch }}</span>
          <span class="nav-badge mono">{{ p.peer }}</span>
          <span class="text-xs text-muted">expires in {{ remaining(p) }}</span>
        </div>
        <div class="decision-options">
          <span class="text-xs text-muted">Fingerprint</span>
          <code class="mono text-xs" style="word-break: break-all">{{ p.fingerprint }}</code>
          <button type="button" class="btn btn-ghost btn-xs" @click="copyFingerprint(p.fingerprint)">
            Copy
          </button>
        </div>
        <div class="decision-options">
          <span class="text-xs text-muted">Code hint</span>
          <code class="mono text-xs">{{ p.pair_code_hint }}</code>
          <span v-for="t in p.tags" :key="t" class="nav-badge mono">{{ t }}</span>
        </div>
        <div v-if="session.canOperate" class="decision-options">
          <button type="button" class="btn btn-primary btn-sm" @click="openApprove(p)">Approve…</button>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            :disabled="denying === p.id"
            @click="deny(p)"
          >
            Deny
          </button>
        </div>
      </div>
    </section>

    <div v-if="target" class="modal-backdrop" @click.self="closeModal">
      <div class="modal-card" role="dialog" aria-modal="true" aria-label="Approve pairing">
        <div class="modal-head">
          <h2 class="modal-title">Approve {{ target.worker_name || target.hostname }}</h2>
        </div>
        <form class="modal-body" autocomplete="off" @submit.prevent="submitApprove">
          <label class="text-sm" for="pair-code">Pair code (from the worker screen)</label>
          <input
            id="pair-code"
            v-model="pairCode"
            type="text"
            class="input mono"
            autocomplete="off"
            autocapitalize="off"
            spellcheck="false"
            required
          />
          <div class="text-xs text-muted">Fingerprint</div>
          <code class="mono text-xs" style="word-break: break-all">{{ target.fingerprint }}</code>
          <label class="text-sm">
            <input v-model="fpChecked" type="checkbox" />
            I compared this fingerprint with the one shown on the worker.
          </label>
          <label class="text-sm" for="pair-tags">Approved tags (optional, comma separated)</label>
          <input id="pair-tags" v-model="tagsText" type="text" class="input" autocomplete="off" />
          <div v-if="modalError" class="alert-error" role="alert">{{ modalError }}</div>
          <div class="decision-options">
            <button type="button" class="btn btn-secondary" :disabled="submitting" @click="closeModal">
              Cancel
            </button>
            <button
              type="submit"
              class="btn btn-primary"
              :disabled="submitting || !pairCode.trim() || !fpChecked"
            >
              {{ submitting ? 'Approving...' : 'Approve' }}
            </button>
          </div>
        </form>
      </div>
    </div>
  </div>
</template>
