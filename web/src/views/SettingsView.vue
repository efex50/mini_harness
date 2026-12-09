<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import { fetchServerSettings, patchServerSettings } from '@/api/http';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type {
  ServerSettings,
  ServerSettingsPatch,
  ServerSettingsView,
  ShellRecordingPolicy,
} from '@/types/api';

/** Editable subset of `ServerSettings`. `telegram` is managed on its own page. */
interface SettingsDraft {
  profile: string;
  require_worker_approval: boolean;
  disable_legacy_worker_token: boolean;
  admin_agent_autoapprove: boolean;
  max_acp: number;
  step_up_ttl_secs: number;
  shell_recording: ShellRecordingPolicy;
  audit_retention_days: number;
  default_token_ttl_secs: number;
}

const FIELD_KEYS: (keyof SettingsDraft)[] = [
  'profile',
  'require_worker_approval',
  'disable_legacy_worker_token',
  'admin_agent_autoapprove',
  'max_acp',
  'step_up_ttl_secs',
  'shell_recording',
  'audit_retention_days',
  'default_token_ttl_secs',
];

const NUMERIC_KEYS: (keyof SettingsDraft)[] = [
  'max_acp',
  'step_up_ttl_secs',
  'audit_retention_days',
  'default_token_ttl_secs',
];

const session = useSessionStore();
const toasts = useToastsStore();
// GET /api/settings is viewer-readable; PATCH is admin-only (rbac.rs).
const canEdit = computed(() => session.isAdmin);

const view = ref<ServerSettingsView | null>(null);
const baseline = ref<SettingsDraft>(emptyDraft());
const draft = ref<SettingsDraft>(emptyDraft());
const loading = ref(false);
const saving = ref(false);
const error = ref('');
const formError = ref('');

function emptyDraft(): SettingsDraft {
  return {
    profile: '',
    require_worker_approval: false,
    disable_legacy_worker_token: false,
    admin_agent_autoapprove: false,
    max_acp: 0,
    step_up_ttl_secs: 0,
    shell_recording: 'optional',
    audit_retention_days: 0,
    default_token_ttl_secs: 0,
  };
}

function toDraft(s: ServerSettings): SettingsDraft {
  return {
    profile: s.profile ?? '',
    require_worker_approval: s.require_worker_approval,
    disable_legacy_worker_token: s.disable_legacy_worker_token,
    admin_agent_autoapprove: s.admin_agent_autoapprove,
    max_acp: s.max_acp,
    step_up_ttl_secs: s.step_up_ttl_secs,
    shell_recording: s.shell_recording,
    audit_retention_days: s.audit_retention_days,
    default_token_ttl_secs: s.default_token_ttl_secs,
  };
}

function message(err: unknown, fallback: string): string {
  return err instanceof Error ? err.message : fallback;
}

/** The profile is trimmed before comparison, so whitespace alone is not a change. */
const normalizedDraft = computed<SettingsDraft>(() => ({
  ...draft.value,
  profile: draft.value.profile.trim(),
}));

const changedKeys = computed<(keyof SettingsDraft)[]>(() =>
  FIELD_KEYS.filter((key) => normalizedDraft.value[key] !== baseline.value[key])
);

function isChanged(key: keyof SettingsDraft): boolean {
  return changedKeys.value.includes(key);
}

/** The server marks restart-only fields in `fields` and lists the pending ones in `restart_required`. */
function needsRestart(key: keyof SettingsDraft): boolean {
  return (
    view.value?.fields[key]?.restart_required === true ||
    (view.value?.restart_required ?? []).includes(key)
  );
}

function pendingText(key: keyof SettingsDraft): string | null {
  const value = view.value?.pending[key];
  if (value === undefined) return null;
  return typeof value === 'object' && value !== null ? JSON.stringify(value) : String(value);
}

function buildPatch(): ServerSettingsPatch {
  const next = normalizedDraft.value;
  const patch: Record<string, unknown> = {};
  for (const key of changedKeys.value) {
    // An empty profile means "clear it", which the API expresses as null.
    patch[key] = key === 'profile' && next.profile === '' ? null : next[key];
  }
  return patch as ServerSettingsPatch;
}

async function load(): Promise<void> {
  if (loading.value) return;
  loading.value = true;
  error.value = '';
  try {
    const res = await fetchServerSettings();
    view.value = res;
    baseline.value = toDraft(res.settings);
    draft.value = { ...baseline.value };
  } catch (err) {
    error.value = message(err, 'Failed to load settings');
  } finally {
    loading.value = false;
  }
}

function revert(): void {
  draft.value = { ...baseline.value };
  formError.value = '';
}

async function save(): Promise<void> {
  if (!canEdit.value || saving.value) return;
  formError.value = '';

  for (const key of NUMERIC_KEYS) {
    const v = draft.value[key];
    if (!Number.isInteger(v) || (v as number) < 0) {
      formError.value = `${key} must be a whole number, 0 or greater.`;
      return;
    }
  }

  const keys = changedKeys.value.slice();
  if (keys.length === 0) return;

  saving.value = true;
  try {
    // Lowering a security setting triggers step-up in the shared http layer; the retry is automatic.
    await patchServerSettings(buildPatch());
    toasts.pushToast('Settings saved', keys.join(', '), 'success');
    await load();
  } catch (err) {
    formError.value = message(err, 'Failed to save settings');
  } finally {
    saving.value = false;
  }
}

onMounted(() => {
  void load();
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Server Settings</h1>
        <p class="page-subtitle">
          Runtime server settings. Lowering a security setting asks for step-up re-authentication.
        </p>
        <p v-if="!canEdit" class="perm-note">
          Read-only: your {{ session.level ?? 'current' }} role cannot change settings (requires admin).
        </p>
      </div>
      <div class="page-actions">
        <button type="button" class="btn btn-secondary btn-sm" :disabled="loading" @click="load">
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <div v-if="error" class="alert-error" role="alert">{{ error }}</div>

    <div v-if="view && view.restart_required.length > 0" class="settings-restart-alert" role="status">
      <strong>Restart required.</strong>
      Saved changes to these settings take effect after the server restarts:
      <ul class="settings-restart-list">
        <li v-for="k in view.restart_required" :key="k">{{ k }}</li>
      </ul>
    </div>

    <section v-if="view" class="card">
      <form class="settings-form" @submit.prevent="save">
        <div class="card-head">
          <h2 class="card-title">Configuration</h2>
          <span class="nav-badge">persisted: {{ view.persisted ? 'yes' : 'no' }}</span>
        </div>

        <div class="settings-grid">
          <label class="settings-field" :class="{ 'settings-field-changed': isChanged('profile') }">
            <span class="settings-field-head">
              <span class="field-label">Profile</span>
              <span v-if="needsRestart('profile')" class="badge-amber settings-restart-badge">restart</span>
            </span>
            <input
              v-model="draft.profile"
              class="input mono"
              maxlength="128"
              placeholder="(none)"
              :disabled="!canEdit"
            />
            <span class="settings-hint">Server profile name. Leave empty to clear it.</span>
            <span v-if="pendingText('profile') !== null" class="settings-pending">
              pending: <code>{{ pendingText('profile') }}</code>
            </span>
          </label>

          <label class="settings-field settings-check-field" :class="{ 'settings-field-changed': isChanged('require_worker_approval') }">
            <span class="settings-field-head">
              <span class="field-label">Worker approval</span>
              <span v-if="needsRestart('require_worker_approval')" class="badge-amber settings-restart-badge">restart</span>
            </span>
            <span class="settings-check">
              <input v-model="draft.require_worker_approval" type="checkbox" :disabled="!canEdit" />
              <span>Require admin approval for new workers</span>
            </span>
            <span v-if="pendingText('require_worker_approval') !== null" class="settings-pending">
              pending: <code>{{ pendingText('require_worker_approval') }}</code>
            </span>
          </label>

          <label class="settings-field settings-check-field" :class="{ 'settings-field-changed': isChanged('disable_legacy_worker_token') }">
            <span class="settings-field-head">
              <span class="field-label">Legacy worker tokens</span>
              <span v-if="needsRestart('disable_legacy_worker_token')" class="badge-amber settings-restart-badge">restart</span>
            </span>
            <span class="settings-check">
              <input v-model="draft.disable_legacy_worker_token" type="checkbox" :disabled="!canEdit" />
              <span>Disable legacy worker token</span>
            </span>
            <span v-if="pendingText('disable_legacy_worker_token') !== null" class="settings-pending">
              pending: <code>{{ pendingText('disable_legacy_worker_token') }}</code>
            </span>
          </label>

          <label class="settings-field settings-check-field" :class="{ 'settings-field-changed': isChanged('admin_agent_autoapprove') }">
            <span class="settings-field-head">
              <span class="field-label">Admin agent auto-approve</span>
              <span v-if="needsRestart('admin_agent_autoapprove')" class="badge-amber settings-restart-badge">restart</span>
            </span>
            <span class="settings-check">
              <input v-model="draft.admin_agent_autoapprove" type="checkbox" :disabled="!canEdit" />
              <span>Automatically approve admin agent requests</span>
            </span>
            <span v-if="pendingText('admin_agent_autoapprove') !== null" class="settings-pending">
              pending: <code>{{ pendingText('admin_agent_autoapprove') }}</code>
            </span>
          </label>

          <label class="settings-field" :class="{ 'settings-field-changed': isChanged('max_acp') }">
            <span class="settings-field-head">
              <span class="field-label">Max ACP processes</span>
              <span v-if="needsRestart('max_acp')" class="badge-amber settings-restart-badge">restart</span>
            </span>
            <input v-model.number="draft.max_acp" type="number" min="0" step="1" class="input" :disabled="!canEdit" />
            <span class="settings-hint">Upper bound on concurrent agent (ACP) processes.</span>
            <span v-if="pendingText('max_acp') !== null" class="settings-pending">
              pending: <code>{{ pendingText('max_acp') }}</code>
            </span>
          </label>

          <label class="settings-field" :class="{ 'settings-field-changed': isChanged('step_up_ttl_secs') }">
            <span class="settings-field-head">
              <span class="field-label">Step-up TTL (seconds)</span>
              <span v-if="needsRestart('step_up_ttl_secs')" class="badge-amber settings-restart-badge">restart</span>
            </span>
            <input v-model.number="draft.step_up_ttl_secs" type="number" min="0" step="1" class="input" :disabled="!canEdit" />
            <span class="settings-hint">How long a re-authentication stays fresh. 0 disables step-up.</span>
            <span v-if="pendingText('step_up_ttl_secs') !== null" class="settings-pending">
              pending: <code>{{ pendingText('step_up_ttl_secs') }}</code>
            </span>
          </label>

          <label class="settings-field" :class="{ 'settings-field-changed': isChanged('shell_recording') }">
            <span class="settings-field-head">
              <span class="field-label">Shell recording</span>
              <span v-if="needsRestart('shell_recording')" class="badge-amber settings-restart-badge">restart</span>
            </span>
            <select v-model="draft.shell_recording" class="select" :disabled="!canEdit">
              <option value="off">off</option>
              <option value="optional">optional</option>
              <option value="required">required</option>
            </select>
            <span class="settings-hint">Whether interactive shell sessions are recorded.</span>
            <span v-if="pendingText('shell_recording') !== null" class="settings-pending">
              pending: <code>{{ pendingText('shell_recording') }}</code>
            </span>
          </label>

          <label class="settings-field" :class="{ 'settings-field-changed': isChanged('audit_retention_days') }">
            <span class="settings-field-head">
              <span class="field-label">Audit retention (days)</span>
              <span v-if="needsRestart('audit_retention_days')" class="badge-amber settings-restart-badge">restart</span>
            </span>
            <input v-model.number="draft.audit_retention_days" type="number" min="0" step="1" class="input" :disabled="!canEdit" />
            <span class="settings-hint">How long audit records are kept.</span>
            <span v-if="pendingText('audit_retention_days') !== null" class="settings-pending">
              pending: <code>{{ pendingText('audit_retention_days') }}</code>
            </span>
          </label>

          <label class="settings-field" :class="{ 'settings-field-changed': isChanged('default_token_ttl_secs') }">
            <span class="settings-field-head">
              <span class="field-label">Default token TTL (seconds)</span>
              <span v-if="needsRestart('default_token_ttl_secs')" class="badge-amber settings-restart-badge">restart</span>
            </span>
            <input v-model.number="draft.default_token_ttl_secs" type="number" min="0" step="1" class="input" :disabled="!canEdit" />
            <span class="settings-hint">Lifetime given to newly issued tokens when none is specified.</span>
            <span v-if="pendingText('default_token_ttl_secs') !== null" class="settings-pending">
              pending: <code>{{ pendingText('default_token_ttl_secs') }}</code>
            </span>
          </label>
        </div>

        <p class="settings-hint">
          Lowering a security setting asks for step-up re-authentication; you will be prompted automatically.
        </p>

        <div v-if="formError" class="alert-error" role="alert">{{ formError }}</div>

        <div class="settings-actions">
          <span v-if="changedKeys.length > 0" class="settings-dirty">
            Unsaved: {{ changedKeys.join(', ') }}
          </span>
          <button
            type="button"
            class="btn btn-ghost btn-sm"
            :disabled="saving || changedKeys.length === 0"
            @click="revert"
          >
            Revert
          </button>
          <button
            type="submit"
            class="btn btn-primary btn-sm"
            :disabled="!canEdit || saving || changedKeys.length === 0"
          >
            {{ saving ? 'Saving...' : 'Save settings' }}
          </button>
        </div>
      </form>
    </section>
  </div>
</template>
