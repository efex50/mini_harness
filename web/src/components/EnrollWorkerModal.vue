<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from 'vue';
import SecretCard from '@/components/SecretCard.vue';
import { formatTimestamp } from '@/lib/format';
import { useFleetStore } from '@/stores/fleet';
import type { EnrollWorkerRequest, EnrollWorkerResponse } from '@/types/api';

const emit = defineEmits<{
  close: [];
}>();

const fleet = useFleetStore();

const name = ref('');
const ttlValue = ref(15);
const ttlUnit = ref<'minutes' | 'hours' | 'days' | 'unlimited'>('minutes');
const usesPreset = ref<'1' | '2' | '5' | 'custom' | 'unlimited'>('1');
const customMaxUses = ref(3);
const tagsRaw = ref('');
const requireApproval = ref(false);
const debugConfirm = ref(false);
const submitting = ref(false);
const error = ref('');
const result = ref<EnrollWorkerResponse | null>(null);

const isUnlimitedRequest = computed(
  () => ttlUnit.value === 'unlimited' || usesPreset.value === 'unlimited'
);

watch(isUnlimitedRequest, () => {
  debugConfirm.value = false;
});

const resultIsDebugUnlimited = computed(() =>
  Boolean(result.value?.debug_unlimited || result.value?.token?.debug_unlimited)
);

const resultUsesSummary = computed(() => {
  const res = result.value;
  if (!res) return '';
  const max = res.max_uses !== undefined ? res.max_uses : res.token.max_uses;
  const used = res.token.uses_count ?? 0;
  if (max == null) {
    return `${used} / ∞ uses (DEBUG unlimited)`;
  }
  const left = res.token.remaining_uses ?? Math.max(0, max - used);
  return `${used} / ${max} uses (${left} left)`;
});

const resultHint = computed(() => {
  const res = result.value;
  if (!res) return '';
  const expiryText =
    res.expires_at == null
      ? 'Never expires (DEBUG unlimited)'
      : `Expires at ${formatTimestamp(res.expires_at)}`;
  return `Shown only once. ${expiryText}. ${resultUsesSummary.value}.`;
});

function clearSensitive(): void {
  result.value = null;
  name.value = '';
  ttlValue.value = 15;
  ttlUnit.value = 'minutes';
  usesPreset.value = '1';
  customMaxUses.value = 3;
  tagsRaw.value = '';
  requireApproval.value = false;
  debugConfirm.value = false;
  error.value = '';
}

onBeforeUnmount(() => {
  clearSensitive();
});

function closeModal(): void {
  if (submitting.value) return;
  clearSensitive();
  emit('close');
}

function resolveTtlSecs(): number | null {
  if (ttlUnit.value === 'unlimited') return null;
  const val = Math.round(Number(ttlValue.value));
  const multiplier =
    ttlUnit.value === 'minutes' ? 60 : ttlUnit.value === 'hours' ? 3600 : 86400;
  return val * multiplier;
}

function resolveMaxUses(): number | null {
  if (usesPreset.value === 'unlimited') return null;
  if (usesPreset.value === 'custom') return Math.floor(Number(customMaxUses.value));
  return Number(usesPreset.value);
}

async function handleSubmit(): Promise<void> {
  if (submitting.value) return;
  if (isUnlimitedRequest.value && !debugConfirm.value) return;
  error.value = '';

  if (ttlUnit.value !== 'unlimited') {
    const val = Number(ttlValue.value);
    if (!Number.isFinite(val) || Math.round(val) < 1) {
      error.value = 'Duration must be at least 1.';
      return;
    }
  }

  if (usesPreset.value === 'custom') {
    const uses = Number(customMaxUses.value);
    if (!Number.isFinite(uses) || Math.floor(uses) < 1) {
      error.value = 'Custom max uses must be an integer >= 1.';
      return;
    }
  }

  const payload: EnrollWorkerRequest = {
    ttl_secs: resolveTtlSecs(),
    max_uses: resolveMaxUses(),
  };
  if (isUnlimitedRequest.value) {
    payload.debug_unlimited = true;
  }
  if (requireApproval.value) {
    payload.require_approval = true;
  }
  const trimmedName = name.value.trim();
  if (trimmedName) {
    payload.name = trimmedName;
  }
  const tags = tagsRaw.value
    .split(',')
    .map((t) => t.trim())
    .filter((t) => t.length > 0);
  if (tags.length > 0) {
    payload.tags = tags;
  }

  submitting.value = true;
  try {
    result.value = await fleet.enrollWorker(payload);
    debugConfirm.value = false;
  } catch (err) {
    error.value = err instanceof Error ? err.message : 'Failed to create activation token.';
  } finally {
    submitting.value = false;
  }
}
</script>

<template>
  <div
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    aria-labelledby="enroll-modal-title"
    @click.self="closeModal"
    @keydown.esc="closeModal"
  >
    <div class="modal-card modal-card-wide">
      <div class="modal-head">
        <div>
          <h2 id="enroll-modal-title" class="modal-title">Add worker</h2>
          <p class="modal-subtitle">
            Generate a worker activation command (Ed25519 identity enrollment).
          </p>
        </div>
        <button
          type="button"
          class="btn btn-ghost btn-xs"
          aria-label="Close modal"
          :disabled="submitting"
          @click="closeModal"
        >
          &times;
        </button>
      </div>

      <div v-if="result" class="modal-body">
        <div v-if="resultIsDebugUnlimited" class="action-row">
          <span class="badge-debug" data-testid="debug-unlimited-badge">DEBUG / unlimited</span>
          <span class="text-xs text-muted">{{ resultUsesSummary }}</span>
        </div>
        <SecretCard
          :id="result.token.id"
          :name="result.token.name"
          :role="String(result.token.role)"
          :secret="result.command"
          title="Worker Activation Command"
          copy-label="Copy Command"
          :hint="resultHint"
        />
        <p class="text-xs text-amber enroll-warning">
          Run this command on the target machine(s). The activation secret cannot be retrieved after closing this dialog.
        </p>
        <div class="modal-footer">
          <button type="button" class="btn btn-primary btn-sm" @click="closeModal">
            Done
          </button>
        </div>
      </div>

      <form v-else class="modal-body" @submit.prevent="handleSubmit">
        <div class="field-group">
          <label class="field-label" for="enroll-worker-name">Worker / token name (optional)</label>
          <input
            id="enroll-worker-name"
            v-model="name"
            type="text"
            class="input"
            placeholder="e.g. gpu-node-04"
            :disabled="submitting"
            autofocus
          />
        </div>

        <div class="field-group">
          <label class="field-label" for="enroll-worker-ttl">Expires in</label>
          <div class="action-row" style="width: 100%">
            <input
              v-if="ttlUnit !== 'unlimited'"
              id="enroll-worker-ttl"
              v-model.number="ttlValue"
              type="number"
              class="input"
              min="1"
              step="1"
              style="width: 110px"
              :disabled="submitting"
              required
            />
            <select
              id="enroll-worker-ttl-unit"
              v-model="ttlUnit"
              class="select"
              style="flex: 1"
              :disabled="submitting"
            >
              <option value="minutes">minutes</option>
              <option value="hours">hours</option>
              <option value="days">days</option>
              <option value="unlimited">Unlimited (DEBUG)</option>
            </select>
          </div>
        </div>

        <div class="field-group">
          <label class="field-label" for="enroll-worker-uses">Max uses</label>
          <div class="action-row" style="width: 100%">
            <select
              id="enroll-worker-uses"
              v-model="usesPreset"
              class="select"
              style="flex: 1"
              :disabled="submitting"
            >
              <option value="1">1 use (single worker)</option>
              <option value="2">2 uses</option>
              <option value="5">5 uses</option>
              <option value="custom">Custom N</option>
              <option value="unlimited">Unlimited (DEBUG, bulk install)</option>
            </select>
            <input
              v-if="usesPreset === 'custom'"
              id="enroll-worker-custom-uses"
              v-model.number="customMaxUses"
              type="number"
              class="input"
              min="1"
              step="1"
              style="width: 110px"
              :disabled="submitting"
              required
            />
          </div>
        </div>

        <div class="field-group">
          <label class="field-label" for="enroll-worker-tags">Allowed tags (optional, comma-separated)</label>
          <input
            id="enroll-worker-tags"
            v-model="tagsRaw"
            type="text"
            class="input"
            placeholder="e.g. prod, linux, gpu"
            :disabled="submitting"
          />
        </div>

        <div class="field-group">
          <label class="files-checkbox-label text-xs">
            <input v-model="requireApproval" type="checkbox" :disabled="submitting" />
            <span>Require admin approval for each activated worker</span>
          </label>
        </div>

        <div
          v-if="isUnlimitedRequest"
          class="debug-confirm-box"
          data-testid="debug-unlimited-warning"
        >
          <div class="debug-confirm-title">DEBUG / Unlimited Activation Warning</div>
          <p style="margin: 0">
            Unlimited duration or unlimited uses weakens activation blast-radius controls and should only be used manually for DEBUG/bulk setups.
          </p>
          <label class="debug-confirm-label">
            <input v-model="debugConfirm" type="checkbox" :disabled="submitting" />
            <span>DEBUG / unlimited: I accept responsibility (sorumluluk bende)</span>
          </label>
        </div>

        <div v-if="error" class="alert-error" role="alert">
          {{ error }}
        </div>

        <div class="modal-footer">
          <button type="button" class="btn btn-ghost btn-sm" :disabled="submitting" @click="closeModal">
            Cancel
          </button>
          <button
            type="submit"
            class="btn btn-primary btn-sm"
            :disabled="submitting || (isUnlimitedRequest && !debugConfirm)"
          >
            {{ submitting ? 'Generating...' : 'Generate command' }}
          </button>
        </div>
      </form>
    </div>
  </div>
</template>
