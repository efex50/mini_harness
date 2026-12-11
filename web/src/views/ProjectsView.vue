<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import {
  apiCreateProject,
  apiDeleteProject,
  apiListProjects,
  apiUpdateProject,
  setProjectNetPolicy,
  setProjectPodmanPolicy,
} from '@/api/http';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { NetPolicy, PodmanPolicy, Project, ProjectSpec } from '@/types/api';

const session = useSessionStore();
const fleet = useFleetStore();
const toasts = useToastsStore();

const projects = ref<Project[]>([]);
const loading = ref(false);
const saving = ref(false);
const error = ref('');
const formError = ref('');

const form = ref<ProjectSpec | null>(null);
const editingId = ref<string | null>(null);
const untilText = ref('');
const dangerAck = ref(false);
const deleteArmed = ref('');
const policyBusy = ref<Record<string, boolean>>({});

const POLICY_OPTIONS: readonly NetPolicy[] = ['off', 'ask', 'on'];

const isAutoAll = computed(() => form.value?.permission.mode === 'auto-all');

function message(err: unknown, fallback: string): string {
  return err instanceof Error ? err.message : fallback;
}

async function load(): Promise<void> {
  if (!session.canOperate || loading.value) return;
  loading.value = true;
  error.value = '';
  try {
    projects.value = (await apiListProjects()).projects;
  } catch (err) {
    error.value = message(err, 'Failed to load projects');
  } finally {
    loading.value = false;
  }
}

function expired(p: Project): boolean {
  const until = p.permission.unattended_until;
  return until !== null && until * 1000 <= Date.now();
}

function escapeSummary(p: Project): string {
  const { mode, grants } = p.escape;
  if (mode !== 'preapproved') return mode;
  const list = grants.map((g) => `${g.access} ${g.path} (${g.ttl_secs}s)`).join(', ');
  return `preapproved: ${list || 'no grants'}`;
}

function netPolicy(p: Project): NetPolicy {
  return p.escape.net_policy ?? 'off';
}

function podmanPolicy(p: Project): PodmanPolicy {
  return p.escape.podman_policy ?? 'off';
}

function policyBadgeClass(value: NetPolicy | PodmanPolicy): string {
  if (value === 'on') return 'badge-emerald';
  if (value === 'ask') return 'badge-amber';
  return '';
}

function isPolicyBusy(id: string, kind: 'net' | 'podman'): boolean {
  return Boolean(policyBusy.value[`${id}:${kind}`]);
}

async function onPolicyChange(
  p: Project,
  kind: 'net' | 'podman',
  event: Event
): Promise<void> {
  const select = event.target as HTMLSelectElement;
  const next = select.value as NetPolicy | PodmanPolicy;
  const current = kind === 'net' ? netPolicy(p) : podmanPolicy(p);
  if (next === current) return;

  const key = `${p.id}:${kind}`;
  if (policyBusy.value[key]) {
    select.value = current;
    return;
  }

  policyBusy.value[key] = true;
  try {
    const res =
      kind === 'net'
        ? await setProjectNetPolicy(p.id, next)
        : await setProjectPodmanPolicy(p.id, next);
    const idx = projects.value.findIndex((item) => item.id === p.id);
    if (idx >= 0) projects.value[idx] = res.project;
    if (form.value && editingId.value === p.id) {
      form.value.escape.net_policy = res.project.escape.net_policy;
      form.value.escape.podman_policy = res.project.escape.podman_policy;
    }
    const label = kind === 'net' ? 'net_policy' : 'podman_policy';
    toasts.pushToast('Policy updated', `${p.id} ${label}: ${res.previous} → ${next}`, 'success');
  } catch (err) {
    select.value = current;
    toasts.pushToast('Policy update failed', message(err, 'Failed to update policy'), 'error');
  } finally {
    delete policyBusy.value[key];
  }
}

/** Unix seconds to the local-time value of a `datetime-local` input. */
function toLocalInput(secs: number | null): string {
  if (secs === null) return '';
  const d = new Date(secs * 1000);
  return new Date(d.getTime() - d.getTimezoneOffset() * 60_000).toISOString().slice(0, 19);
}

function openForm(project?: Project): void {
  formError.value = '';
  dangerAck.value = false;
  editingId.value = project?.id ?? null;
  // PUT replaces every field, so the form carries the whole spec, including unedited ones.
  form.value = {
    id: project?.id ?? '',
    name: project?.name ?? '',
    worker_id: project?.worker_id ?? '',
    subdir: project?.subdir ?? '',
    manager: {
      backend: project?.manager.backend ?? null,
      model: project?.manager.model ?? null,
      reasoning: project?.manager.reasoning ?? null,
      role: project?.manager.role ?? null,
      max_subagents: project?.manager.max_subagents ?? null,
    },
    permission: {
      mode: project?.permission.mode ?? 'ask',
      unattended_until: project?.permission.unattended_until ?? null,
    },
    escape: {
      mode: project?.escape.mode ?? 'ask',
      grants: (project?.escape.grants ?? []).map((g) => ({ ...g })),
      ...(project?.escape.net_policy !== undefined ? { net_policy: project.escape.net_policy } : {}),
      ...(project?.escape.podman_policy !== undefined
        ? { podman_policy: project.escape.podman_policy }
        : {}),
    },
    workflow_default: project?.workflow_default ?? null,
    status: project?.status ?? 'active',
  };
  untilText.value = toLocalInput(form.value.permission.unattended_until);
}

function addGrant(): void {
  form.value?.escape.grants.push({ path: '', access: 'read', ttl_secs: 600 });
}

function removeGrant(index: number): void {
  form.value?.escape.grants.splice(index, 1);
}

async function save(): Promise<void> {
  const draft = form.value;
  if (!draft || saving.value) return;
  formError.value = '';

  let until: number | null = null;
  if (draft.permission.mode === 'auto-all') {
    if (!dangerAck.value) {
      formError.value = 'Confirm the AUTO-ALL danger notice before saving.';
      return;
    }
    if (untilText.value) {
      until = Math.floor(new Date(untilText.value).getTime() / 1000);
      if (!Number.isFinite(until) || until * 1000 <= Date.now()) {
        formError.value = 'Unattended expiry must be in the future.';
        return;
      }
    }
  }

  const text = (v: string | null): string | null => v?.trim() || null;
  const subagents: unknown = draft.manager.max_subagents;
  const spec: ProjectSpec = {
    ...draft,
    id: draft.id.trim(),
    name: draft.name.trim(),
    worker_id: draft.worker_id.trim(),
    subdir: draft.subdir.trim(),
    manager: {
      backend: text(draft.manager.backend),
      model: text(draft.manager.model),
      reasoning: text(draft.manager.reasoning),
      role: text(draft.manager.role),
      // A cleared number input yields '', which the backend rejects.
      max_subagents: typeof subagents === 'number' ? subagents : null,
    },
    permission: { mode: draft.permission.mode, unattended_until: until },
  };

  saving.value = true;
  try {
    if (editingId.value) await apiUpdateProject(editingId.value, spec);
    else await apiCreateProject(spec);
    toasts.pushToast('Project saved', spec.id, 'success');
    form.value = null;
    await load();
  } catch (err) {
    formError.value = message(err, 'Failed to save project');
  } finally {
    saving.value = false;
  }
}

async function remove(id: string): Promise<void> {
  if (deleteArmed.value !== id) {
    deleteArmed.value = id;
    return;
  }
  deleteArmed.value = '';
  try {
    await apiDeleteProject(id);
    toasts.pushToast('Project deleted', id, 'info');
    if (editingId.value === id) form.value = null;
    await load();
  } catch (err) {
    toasts.pushToast('Delete failed', message(err, 'Failed to delete project'), 'error');
  }
}

onMounted(() => void load());
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Projects</h1>
        <p class="page-subtitle">Which directory of which worker each manager owns, and what it may do.</p>
      </div>
      <div class="page-actions">
        <button v-if="session.canOperate" type="button" class="btn btn-secondary btn-sm" :disabled="loading" @click="load">
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
        <button v-if="session.isAdmin" type="button" class="btn btn-primary btn-sm" @click="openForm()">
          New project
        </button>
      </div>
    </header>

    <section v-if="!session.canOperate" class="card">
      <div class="empty-state">The operator role is required to view projects.</div>
    </section>

    <template v-else>
      <div v-if="error" class="alert-error" role="alert">{{ error }}</div>

      <section v-if="form && session.isAdmin" class="card">
        <form class="project-form" @submit.prevent="save">
          <div class="card-head">
            <h2 class="card-title">{{ editingId ? `Edit ${editingId}` : 'New project' }}</h2>
          </div>

          <div class="tg-chat-grid">
            <label class="field-group">
              <span class="field-label">ID (a-z, 0-9, -)</span>
              <input v-model="form.id" class="input mono" pattern="[a-z0-9\-]{1,48}" required :disabled="editingId !== null" />
            </label>
            <label class="field-group">
              <span class="field-label">Name</span>
              <input v-model="form.name" class="input" maxlength="128" required />
            </label>
            <label class="field-group">
              <span class="field-label">Worker ID</span>
              <input v-model="form.worker_id" class="input mono" list="project-workers" required />
              <datalist id="project-workers">
                <option v-for="w in fleet.workers" :key="w.id" :value="w.id">{{ w.hostname }}</option>
              </datalist>
            </label>
            <label class="field-group">
              <span class="field-label">Subdirectory (relative)</span>
              <input v-model="form.subdir" class="input mono" maxlength="512" required />
            </label>
            <label class="field-group">
              <span class="field-label">Status</span>
              <select v-model="form.status" class="select">
                <option value="active">active</option>
                <option value="paused">paused</option>
                <option value="archived">archived</option>
              </select>
            </label>
            <label class="field-group">
              <span class="field-label">Default workflow</span>
              <select v-model="form.workflow_default" class="select">
                <option :value="null">server default</option>
                <option value="direct">direct</option>
                <option value="design_loop">design_loop</option>
              </select>
            </label>
          </div>

          <h3 class="tg-section-title">Manager</h3>
          <div class="tg-chat-grid">
            <label class="field-group">
              <span class="field-label">Backend</span>
              <input v-model="form.manager.backend" class="input mono" />
            </label>
            <label class="field-group">
              <span class="field-label">Model</span>
              <input v-model="form.manager.model" class="input mono" />
            </label>
            <label class="field-group">
              <span class="field-label">Reasoning</span>
              <input v-model="form.manager.reasoning" class="input mono" />
            </label>
            <label class="field-group">
              <span class="field-label">Role</span>
              <input v-model="form.manager.role" class="input mono" />
            </label>
            <label class="field-group">
              <span class="field-label">Max subagents</span>
              <input v-model.number="form.manager.max_subagents" type="number" min="0" step="1" class="input" />
            </label>
          </div>

          <h3 class="tg-section-title">Permission</h3>
          <div class="tg-chat-grid">
            <label class="field-group">
              <span class="field-label">Mode</span>
              <select v-model="form.permission.mode" class="select" @change="dangerAck = false">
                <option value="ask">ask</option>
                <option value="auto-read">auto-read</option>
                <option value="auto-all">auto-all (unattended)</option>
                <option v-if="form.permission.mode === 'plan'" value="plan">plan</option>
              </select>
            </label>
            <label v-if="isAutoAll" class="field-group">
              <span class="field-label">Unattended until (optional)</span>
              <input v-model="untilText" type="datetime-local" step="1" class="input" @input="dangerAck = false" />
            </label>
          </div>
          <div v-if="isAutoAll" class="alert-error" role="alert">
            <p>
              <strong>Danger:</strong> auto-all lets this project's agents run every tool, including shell
              commands and file writes, with no human approval.
              <span v-if="!untilText"><strong>With no expiry it stays on until someone changes it.</strong></span>
            </p>
            <label class="files-checkbox-label text-sm">
              <input v-model="dangerAck" type="checkbox" />
              <span>I understand and want unattended execution for this project.</span>
            </label>
          </div>

          <h3 class="tg-section-title">Escape policy</h3>
          <label class="field-group">
            <span class="field-label">Access outside the project directory</span>
            <select v-model="form.escape.mode" class="select">
              <option value="deny">deny</option>
              <option value="ask">ask</option>
              <option value="preapproved">preapproved</option>
            </select>
          </label>
          <p class="text-xs text-muted">
            L2 grants apply only in preapproved mode. Paths are relative to the worker root; TTL is 1–3600 seconds.
          </p>
          <div v-for="(grant, i) in form.escape.grants" :key="i" class="grant-row">
            <input v-model="grant.path" class="input mono" placeholder="shared/assets" aria-label="Grant path" required />
            <select v-model="grant.access" class="select" aria-label="Grant access">
              <option value="read">read</option>
              <option value="write">write</option>
            </select>
            <input
              v-model.number="grant.ttl_secs"
              type="number"
              min="1"
              max="3600"
              class="input"
              aria-label="Grant TTL seconds"
              required
            />
            <button type="button" class="btn btn-rose btn-xs" @click="removeGrant(i)">Remove</button>
          </div>
          <div>
            <button type="button" class="btn btn-secondary btn-xs" :disabled="form.escape.grants.length >= 32" @click="addGrant">
              + Add grant
            </button>
          </div>

          <div v-if="formError" class="alert-error" role="alert">{{ formError }}</div>
          <div class="modal-footer">
            <button type="button" class="btn btn-ghost btn-sm" :disabled="saving" @click="form = null">Cancel</button>
            <button type="submit" class="btn btn-primary btn-sm" :disabled="saving || (isAutoAll && !dangerAck)">
              {{ saving ? 'Saving...' : 'Save project' }}
            </button>
          </div>
        </form>
      </section>

      <div class="project-list">
        <section v-if="projects.length === 0 && !loading" class="card">
          <div class="empty-state">No projects registered.</div>
        </section>
        <section v-for="p in projects" :key="p.id" class="card">
          <div class="card-head">
            <div class="decision-options">
              <h2 class="card-title">{{ p.name }}</h2>
              <span class="nav-badge mono">{{ p.id }}</span>
              <span class="nav-badge" :class="p.status === 'active' ? 'badge-emerald' : 'badge-amber'">
                {{ p.status }}
              </span>
              <span v-if="p.permission.mode === 'auto-all'" class="nav-badge badge-danger-loud">
                AUTO-ALL / UNATTENDED
              </span>
              <span class="nav-badge mono" :class="policyBadgeClass(netPolicy(p))" title="Network escape policy">
                net: {{ netPolicy(p) }}
              </span>
              <span class="nav-badge mono" :class="policyBadgeClass(podmanPolicy(p))" title="Podman escape policy">
                podman: {{ podmanPolicy(p) }}
              </span>
            </div>
            <div v-if="session.isAdmin" class="rmm-action-row">
              <button type="button" class="btn btn-secondary btn-xs" @click="openForm(p)">Edit</button>
              <button type="button" class="btn btn-rose btn-xs" @click="remove(p.id)" @blur="deleteArmed = ''">
                {{ deleteArmed === p.id ? 'Confirm delete' : 'Delete' }}
              </button>
            </div>
          </div>
          <div class="text-xs">
            Worker <code>{{ p.worker_id }}</code> · subdir <code>{{ p.subdir }}</code>
          </div>
          <div class="text-xs">
            Manager: backend <code>{{ p.manager.backend ?? 'default' }}</code> · model
            <code>{{ p.manager.model ?? 'default' }}</code> · role <code>{{ p.manager.role ?? 'none' }}</code>
          </div>
          <div class="text-xs">
            Permission: <code>{{ p.permission.mode }}</code>
            <span v-if="p.permission.mode === 'auto-all'">
              {{
                p.permission.unattended_until === null
                  ? ' with no expiry'
                  : expired(p)
                    ? ' (expired, now behaves as ask)'
                    : ` until ${new Date(p.permission.unattended_until * 1000).toLocaleString()}`
              }}
            </span>
          </div>
          <div class="text-xs">Escape: {{ escapeSummary(p) }}</div>
          <div v-if="session.isAdmin" class="decision-options text-xs">
            <label class="decision-options">
              <span class="text-muted">net_policy</span>
              <select
                class="select select-sm mono"
                :value="netPolicy(p)"
                :disabled="isPolicyBusy(p.id, 'net')"
                :aria-label="`Network policy for ${p.id}`"
                @change="onPolicyChange(p, 'net', $event)"
              >
                <option v-for="opt in POLICY_OPTIONS" :key="opt" :value="opt">{{ opt }}</option>
              </select>
            </label>
            <label class="decision-options">
              <span class="text-muted">podman_policy</span>
              <select
                class="select select-sm mono"
                :value="podmanPolicy(p)"
                :disabled="isPolicyBusy(p.id, 'podman')"
                :aria-label="`Podman policy for ${p.id}`"
                @change="onPolicyChange(p, 'podman', $event)"
              >
                <option v-for="opt in POLICY_OPTIONS" :key="opt" :value="opt">{{ opt }}</option>
              </select>
            </label>
          </div>
        </section>
      </div>
    </template>
  </div>
</template>
